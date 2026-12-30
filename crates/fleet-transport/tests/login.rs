//! Logging in to the in-process mock server in every supported way.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use fleet_transport::mock_server::{EphemeralSshServer, MockOptions, MockPrompt};
use fleet_transport::{
    AuthConfig, ConnectionSpec, CredentialPrompt, CredentialPurpose, CredentialReply,
    CredentialRequest, KnownHosts, PtySize, SshConfig, SshTransport, Transport, TransportError,
    TransportSession, TrustOnFirstUse,
};
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use zeroize::Zeroizing;

/// Gives prepared answers and records what it was asked.
#[derive(Default)]
struct Script {
    replies: Mutex<VecDeque<CredentialReply>>,
    asked: Mutex<Vec<CredentialRequest>>,
    delay: Duration,
}

impl Script {
    fn new(replies: impl IntoIterator<Item = CredentialReply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            ..Default::default()
        })
    }

    fn asked(&self) -> Vec<CredentialRequest> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl CredentialPrompt for Script {
    async fn ask(&self, request: CredentialRequest) -> CredentialReply {
        self.asked.lock().unwrap().push(request);
        tokio::time::sleep(self.delay).await;
        let reply = self.replies.lock().unwrap().pop_front();
        reply.expect("asked more often than expected")
    }
}

fn answer(values: &[&str], reuse: bool) -> CredentialReply {
    CredentialReply::Answer {
        values: values
            .iter()
            .map(|v| Zeroizing::new(v.to_string()))
            .collect(),
        reuse,
    }
}

/// A directory for key files that is removed again.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("a440mux_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn add_key(&self, name: &str, key: &PrivateKey) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, key.to_openssh(LineEnding::LF).unwrap()).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_key() -> PrivateKey {
    PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519).unwrap()
}

fn encrypt(key: &PrivateKey, passphrase: &str) -> PrivateKey {
    key.encrypt(&mut russh::keys::key::safe_rng(), passphrase)
        .unwrap()
}

fn seen_as(key: &PublicKey) -> String {
    format!("key {}", key.fingerprint(Default::default()))
}

fn spec(server: &EphemeralSshServer, identity_files: Vec<PathBuf>) -> ConnectionSpec {
    let mut spec = ConnectionSpec::from(SshConfig::default().resolve("mock"));
    spec.user = "tester".into();
    spec.hostname = server.addr.ip().to_string();
    spec.port = server.addr.port();
    spec.user_known_hosts_file = Some("/dev/null".into());
    // Never look at the keys of whoever runs the tests.
    spec.identity_files = if identity_files.is_empty() {
        vec!["/nonexistent".into()]
    } else {
        identity_files
    };
    spec
}

fn transport(agent: Option<&Path>, prompt: Arc<Script>) -> Arc<SshTransport> {
    let auth = AuthConfig {
        use_agent: agent.is_some(),
        agent_socket: agent.map(Path::to_path_buf),
        ..Default::default()
    };
    let known_hosts = KnownHosts::open("/dev/null".into());
    Arc::new(
        SshTransport::new(known_hosts, Arc::new(TrustOnFirstUse), auth)
            .with_ssh_config(SshConfig::default())
            .with_credential_prompt(prompt),
    )
}

async fn connect(
    transport: &SshTransport,
    spec: &ConnectionSpec,
) -> Result<TransportSession, TransportError> {
    let connecting = transport.connect(spec, PtySize::default());
    tokio::time::timeout(Duration::from_secs(20), connecting)
        .await
        .expect("login hangs")
}

async fn server(options: MockOptions) -> EphemeralSshServer {
    EphemeralSshServer::spawn_with("mock", options)
        .await
        .unwrap()
}

fn with_password(password: &'static str) -> MockOptions {
    MockOptions {
        password: Some(password),
        ..MockOptions::with_login()
    }
}

fn with_key(key: &PrivateKey) -> MockOptions {
    MockOptions {
        authorized_keys: vec![key.public_key().clone()],
        ..MockOptions::with_login()
    }
}

#[tokio::test]
async fn asks_for_the_password_until_it_is_right() {
    let server = server(with_password("right")).await;
    let script = Script::new([answer(&["wrong"], false), answer(&["right"], false)]);
    let transport = transport(None, script.clone());
    connect(&transport, &spec(&server, vec![])).await.unwrap();

    let asked = script.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].purpose, CredentialPurpose::Password);
    assert_eq!(asked[0].user, "tester");
    assert!(asked[0].reusable && !asked[0].fields[0].echo);
    assert_eq!((asked[0].retry, asked[1].retry), (false, true));
}

#[tokio::test]
async fn gives_up_after_three_wrong_passwords_or_when_skipped() {
    let server = server(with_password("right")).await;
    let script = Script::new([
        answer(&["a"], false),
        answer(&["b"], false),
        answer(&["c"], false),
        CredentialReply::Skip { all: false },
    ]);
    let transport = transport(None, script.clone());
    for asked in [3, 4] {
        let res = connect(&transport, &spec(&server, vec![])).await;
        assert!(matches!(res, Err(TransportError::AuthFailed(_))));
        assert_eq!(script.asked().len(), asked);
    }
}

#[tokio::test]
async fn one_password_can_serve_all_hosts() {
    let mut servers = Vec::new();
    for _ in 0..10 {
        servers.push(server(with_password("shared")).await);
    }
    // The typo must stay with the host that asked.
    let script = Script::new([answer(&["typo"], true), answer(&["shared"], true)]);
    let transport = transport(None, script.clone());
    let logins = servers.iter().map(|s| {
        let (transport, spec) = (transport.clone(), spec(s, vec![]));
        tokio::spawn(async move { connect(&transport, &spec).await.map(drop) })
    });
    for login in logins.collect::<Vec<_>>() {
        login.await.unwrap().unwrap();
    }
    assert_eq!(script.asked().len(), 2);
    let tries: usize = servers.iter().map(|s| s.log().len()).sum();
    assert_eq!(tries, 11, "ten logins and one typo");
}

#[tokio::test]
async fn skipping_all_ends_every_waiting_login() {
    let mut servers = Vec::new();
    for _ in 0..8 {
        servers.push(server(with_password("x")).await);
    }
    let script = Arc::new(Script {
        delay: Duration::from_millis(500),
        ..Default::default()
    });
    script
        .replies
        .lock()
        .unwrap()
        .push_back(CredentialReply::Skip { all: true });
    let transport = transport(None, script.clone());
    let logins = servers.iter().map(|s| {
        let (transport, spec) = (transport.clone(), spec(s, vec![]));
        tokio::spawn(async move { connect(&transport, &spec).await.map(drop) })
    });
    for login in logins.collect::<Vec<_>>() {
        assert!(login.await.unwrap().is_err());
    }
    assert_eq!(script.asked().len(), 1);
}

/// More hosts wait for the user than may connect at once, and one needs no answer at all.
#[tokio::test]
async fn waiting_for_the_user_does_not_hold_up_other_hosts() {
    let mut servers = Vec::new();
    for _ in 0..8 {
        servers.push(server(with_password("x")).await);
    }
    let open = server(MockOptions::default()).await;
    let script = Arc::new(Script {
        delay: Duration::from_secs(600),
        ..Default::default()
    });
    let transport = transport(None, script);
    let waiting: Vec<_> = servers
        .iter()
        .map(|s| {
            let (transport, spec) = (transport.clone(), spec(s, vec![]));
            tokio::spawn(
                async move { transport.connect(&spec, PtySize::default()).await.map(drop) },
            )
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    connect(&transport, &spec(&open, vec![])).await.unwrap();
    waiting.iter().for_each(|w| w.abort());
}

#[tokio::test]
async fn answers_the_questions_of_the_server() {
    let options = MockOptions {
        keyboard_interactive: vec![
            MockPrompt {
                text: "Favourite\x1b[31m colour: ",
                echo: true,
                answer: "blue",
            },
            MockPrompt {
                text: "Verification code: ",
                echo: false,
                answer: "123456",
            },
        ],
        ..MockOptions::with_login()
    };
    let server = server(options).await;
    let script = Script::new([
        answer(&["blue", "000000"], false),
        answer(&["blue", "123456"], false),
    ]);
    let transport = transport(None, script.clone());
    connect(&transport, &spec(&server, vec![])).await.unwrap();

    let asked = &script.asked()[0];
    assert_eq!(asked.purpose, CredentialPurpose::ServerQuestions);
    assert_eq!(asked.instructions, "Mock login");
    assert_eq!(asked.fields[0].label, "Favourite [31m colour:");
    assert!(asked.fields[0].echo && !asked.fields[1].echo);
    assert!(!asked.reusable, "a one-time code is useless elsewhere");
}

#[tokio::test]
async fn interactive_password_question_counts_as_password() {
    let options = || MockOptions {
        keyboard_interactive: vec![MockPrompt {
            text: "Password: ",
            echo: false,
            answer: "shared",
        }],
        ..MockOptions::with_login()
    };
    let (a, b) = (server(options()).await, server(options()).await);
    let script = Script::new([answer(&["shared"], true)]);
    let transport = transport(None, script.clone());
    connect(&transport, &spec(&a, vec![])).await.unwrap();
    connect(&transport, &spec(&b, vec![])).await.unwrap();
    assert_eq!(script.asked().len(), 1);
    assert!(script.asked()[0].reusable);
}

#[tokio::test]
async fn a_server_that_hangs_up_does_not_hang_the_login() {
    let options = MockOptions {
        keyboard_interactive: vec![MockPrompt {
            text: "Code: ",
            echo: false,
            answer: "1",
        }],
        max_auth_attempts: 1,
        ..MockOptions::with_login()
    };
    let server = server(options).await;
    let script = Script::new((0..3).map(|_| answer(&["2"], false)));
    let transport = transport(None, script);
    let res = connect(&transport, &spec(&server, vec![])).await;
    assert!(matches!(res, Err(TransportError::AuthFailed(_))));
}

#[tokio::test]
async fn an_answer_after_the_server_hung_up_is_used_for_a_new_connection() {
    let server = server(MockOptions {
        inactivity_timeout: Some(Duration::from_millis(400)),
        ..with_password("secret")
    })
    .await;
    let prompt = Arc::new(Script {
        replies: Mutex::new([answer(&["secret"], false)].into()),
        delay: Duration::from_millis(1200),
        ..Default::default()
    });
    let transport = transport(None, Arc::clone(&prompt));
    connect(&transport, &spec(&server, vec![])).await.unwrap();
    assert_eq!(prompt.asked().len(), 1);
}

#[tokio::test]
async fn unlocks_an_encrypted_key_once_for_all_hosts() {
    let dir = TempDir::new("unlock");
    let key = new_key();
    let path = dir.add_key("id_locked", &encrypt(&key, "sesame"));
    let (a, b) = (server(with_key(&key)).await, server(with_key(&key)).await);
    let script = Script::new([answer(&["wrong"], false), answer(&["sesame"], false)]);
    let transport = transport(None, script.clone());
    let specs = [spec(&a, vec![path.clone()]), spec(&b, vec![path.clone()])];
    let (a, b) = tokio::join!(
        connect(&transport, &specs[0]),
        connect(&transport, &specs[1])
    );
    a.and(b).unwrap();

    let asked = script.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].purpose, CredentialPurpose::KeyPassphrase(path));
    assert_eq!((asked[0].retry, asked[1].retry), (false, true));
}

/// A skipped passphrase, or a key that the server does not want, must not end the login.
#[tokio::test]
async fn goes_on_to_the_password_without_the_key() {
    let dir = TempDir::new("skip_key");
    let (wanted, unwanted) = (new_key(), new_key());
    let files = vec![
        dir.add_key("id_unwanted", &encrypt(&unwanted, "a")),
        dir.add_key("id_wanted", &encrypt(&wanted, "b")),
    ];
    let mut options = with_key(&wanted);
    options.password = Some("pw");
    let server = server(options).await;
    let script = Script::new([CredentialReply::Skip { all: false }, answer(&["pw"], false)]);
    let transport = transport(None, script.clone());
    connect(&transport, &spec(&server, files.clone()))
        .await
        .unwrap();
    let purposes: Vec<_> = script.asked().into_iter().map(|r| r.purpose).collect();
    assert_eq!(
        purposes,
        [
            CredentialPurpose::KeyPassphrase(files[1].clone()),
            CredentialPurpose::Password
        ]
    );
}

#[cfg(unix)]
mod agent {
    use super::*;
    use russh::keys::agent::client::AgentClient;
    use tokio::net::{UnixListener, UnixStream};

    #[derive(Clone)]
    struct AllowAll;
    impl russh::keys::agent::server::Agent for AllowAll {}

    async fn start_agent(dir: &TempDir, keys: &[&PrivateKey]) -> PathBuf {
        let path = dir.0.join("agent.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let streams = Box::pin(futures::stream::unfold(listener, |l| async {
            Some((l.accept().await.map(|(s, _)| s), l))
        }));
        tokio::spawn(russh::keys::agent::server::serve(streams, AllowAll));
        let stream = UnixStream::connect(&path).await.unwrap();
        let mut client = AgentClient::connect(stream);
        for key in keys {
            client.add_identity(key, &[]).await.unwrap();
        }
        path
    }

    #[tokio::test]
    async fn identities_only_leaves_other_agent_keys_out() {
        let dir = TempDir::new("identities_only");
        let (wanted, other1, other2) = (new_key(), new_key(), new_key());
        let sock = start_agent(&dir, &[&other1, &wanted, &other2]).await;
        // As with OpenSSH, the public key is enough to pick a key from the agent.
        let public = dir.0.join("id_wanted");
        std::fs::write(&public, wanted.public_key().to_openssh().unwrap()).unwrap();

        // Refuse the key to see everything that is offered.
        let mut options = with_key(&new_key());
        options.password = None;
        let server = server(options).await;
        let transport = transport(Some(&sock), Script::new([]));
        let mut spec = spec(&server, vec![public]);
        spec.identities_only = true;
        assert!(connect(&transport, &spec).await.is_err());
        assert_eq!(server.log(), [seen_as(wanted.public_key())]);

        spec.identities_only = false;
        assert!(connect(&transport, &spec).await.is_err());
        let log = server.log()[1..].to_vec();
        assert_eq!(log[0], seen_as(wanted.public_key()), "configured key first");
        assert_eq!(log.len(), 3);
    }

    #[tokio::test]
    async fn logs_in_with_an_agent_key() {
        let dir = TempDir::new("agent_login");
        let key = new_key();
        let sock = start_agent(&dir, &[&key]).await;
        let server = server(with_key(&key)).await;
        let transport = transport(Some(&sock), Script::new([]));
        connect(&transport, &spec(&server, vec![])).await.unwrap();
        assert!(server.log().iter().all(|l| !l.starts_with("agent")));
    }

    #[tokio::test]
    async fn identity_agent_replaces_the_usual_agent() {
        let (dir, usual_dir) = (TempDir::new("identity_agent"), TempDir::new("usual_agent"));
        let (key, usual_key) = (new_key(), new_key());
        let sock = start_agent(&dir, &[&key]).await;
        let usual_sock = start_agent(&usual_dir, &[&usual_key]).await;
        let config = SshConfig::parse(&format!(
            "Host path\n IdentityAgent {}\nHost usual\n IdentityAgent SSH_AUTH_SOCK\nHost none\n IdentityAgent none\n",
            sock.display()
        ));
        let (key, usual_key) = (seen_as(key.public_key()), seen_as(usual_key.public_key()));
        for (alias, offered) in [
            ("path", vec![key]),
            ("usual", vec![usual_key.clone()]),
            ("none", vec![]),
            ("unset", vec![usual_key]),
        ] {
            // Refuse the key to see everything that is offered.
            let mut options = with_key(&new_key());
            options.password = None;
            let server = server(options).await;
            let mut spec = spec(&server, vec![]);
            spec.identity_agent = config.resolve(alias).identity_agent;
            let transport = transport(Some(&usual_sock), Script::new([]));
            assert!(connect(&transport, &spec).await.is_err());
            assert_eq!(server.log(), offered, "IdentityAgent for {alias}");
        }
    }

    #[tokio::test]
    async fn forwards_the_agent_only_where_it_is_turned_on() {
        let dir = TempDir::new("forward");
        let key = new_key();
        let sock = start_agent(&dir, &[&key]).await;
        let config = SshConfig::parse(&format!(
            "Host yes\n ForwardAgent yes\nHost identity\n ForwardAgent yes\n IdentityAgent {0}\nHost path\n ForwardAgent {0}\nHost no\n ForwardAgent no\n",
            sock.display()
        ));
        for (alias, agent, forwarded) in [
            ("yes", Some(sock.as_path()), true),
            ("identity", Some(Path::new("/nonexistent")), true),
            ("path", None, true),
            ("no", Some(sock.as_path()), false),
        ] {
            let server = server(MockOptions::default()).await;
            let mut spec = spec(&server, vec![]);
            let resolved = config.resolve(alias);
            spec.forward_agent = resolved.forward_agent;
            spec.identity_agent = resolved.identity_agent;
            let transport = transport(agent, Script::new([]));
            let _session = connect(&transport, &spec).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let expected: &[&str] = if forwarded { &["agent 1"] } else { &[] };
            assert_eq!(server.log(), expected, "ForwardAgent for {alias}");
        }
    }
}
