//! Logging in to an SSH server: agent and file keys, keyboard-interactive, passwords.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse, Prompt};
#[cfg(unix)]
use russh::keys::agent::client::AgentClient;
use russh::keys::signature::Signer as _;
use russh::keys::ssh_encoding::Encode;
use russh::keys::ssh_key::private::KeypairData;
use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey};
use russh::{AgentAuthError, CryptoVec, MethodKind, MethodSet};
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, watch};
use zeroize::Zeroizing;

use crate::credentials::{
    CredentialField, CredentialPrompt, CredentialPurpose, CredentialReply, CredentialRequest,
};
use crate::{AuthConfig, ConnectionSpec, TransportError};

/// How often the user is asked for a password (or a passphrase) before giving up.
const MAX_ASKS: usize = 3;

/// What the user entered so far, shared by all connections until the app exits.
#[derive(Default)]
pub(crate) struct LoginMemory {
    /// Held while asking, so that only one host asks at a time and the others can use its answer.
    asking: Arc<tokio::sync::Mutex<()>>,
    answers: Mutex<Answers>,
}

#[derive(Default)]
struct Answers {
    /// Accepted passwords that the user wants to use for other hosts, by user name.
    passwords: HashMap<String, Zeroizing<String>>,
    unlocked_keys: HashMap<PathBuf, Arc<PrivateKey>>,
    skipped_keys: HashMap<PathBuf, Instant>,
    skipped_all: Option<Instant>,
}

/// One attempt to connect, including its jump hosts.
pub(crate) struct Attempt {
    slots: Arc<Semaphore>,
    slot: Mutex<Option<OwnedSemaphorePermit>>,
    waiting: AtomicUsize,
    /// The server hung up before the user had answered, so it is worth connecting again.
    expired: AtomicBool,
    /// Answers that came too late for the connection they were meant for.
    late_passwords: Mutex<HashMap<(String, String, u16), Zeroizing<String>>>,
}

impl Attempt {
    pub(crate) fn new(slots: Arc<Semaphore>) -> Self {
        Self {
            slots,
            slot: Mutex::new(None),
            waiting: AtomicUsize::new(0),
            expired: AtomicBool::new(false),
            late_passwords: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn take_slot(&self) {
        let slot = Arc::clone(&self.slots).acquire_owned().await.ok();
        *self.slot.lock().unwrap() = slot;
    }

    pub(crate) fn release_slot(&self) {
        self.slot.lock().unwrap().take();
    }

    pub(crate) fn is_waiting_for_user(&self) -> bool {
        self.waiting.load(Ordering::Acquire) > 0
    }

    pub(crate) fn take_expired(&self) -> bool {
        self.expired.swap(false, Ordering::AcqRel)
    }

    /// Run `fut`, which waits for the user: timeouts stand still, and other hosts may connect.
    pub(crate) async fn wait_for_user<F: Future>(&self, fut: F) -> F::Output {
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.waiting.fetch_add(1, Ordering::AcqRel);
        let _waiting = Waiting(&self.waiting);
        self.release_slot();
        let out = fut.await;
        self.take_slot().await;
        out
    }
}

/// Everything a login needs besides the session itself.
#[derive(Clone, Copy)]
pub(crate) struct LoginContext<'a> {
    pub spec: &'a ConnectionSpec,
    pub auth: &'a AuthConfig,
    pub prompt: &'a dyn CredentialPrompt,
    pub memory: &'a LoginMemory,
    pub attempt: &'a Attempt,
}

enum Step {
    LoggedIn,
    /// The server accepted this method but wants another one too.
    Partial,
    Rejected,
}

pub(crate) struct Login<'a, H: client::Handler> {
    ctx: LoginContext<'a>,
    session: &'a mut client::Handle<H>,
    /// Its sender is dropped when the connection ends.
    alive: watch::Receiver<()>,
    methods: MethodSet,
    offered_keys: HashSet<String>,
    tried_passwords: Vec<Zeroizing<String>>,
    asks: usize,
    asking: Option<OwnedMutexGuard<()>>,
}

impl<'a, H: client::Handler> Login<'a, H> {
    pub(crate) fn new(
        ctx: LoginContext<'a>,
        session: &'a mut client::Handle<H>,
        alive: watch::Receiver<()>,
    ) -> Self {
        Self {
            ctx,
            session,
            alive,
            methods: MethodSet::empty(),
            offered_keys: HashSet::new(),
            tried_passwords: Vec::new(),
            asks: 0,
            asking: None,
        }
    }

    pub(crate) async fn run(mut self) -> Result<(), TransportError> {
        // Like OpenSSH, first ask for no authentication: the refusal lists the usable methods.
        let user = self.ctx.spec.user.as_str();
        let res = self.session.authenticate_none(user).await;
        if let Step::LoggedIn = self.note_result(res)? {
            return Ok(());
        }
        loop {
            let mut partial = false;
            for method in [
                MethodKind::PublicKey,
                MethodKind::KeyboardInteractive,
                MethodKind::Password,
            ] {
                if !self.methods.contains(&method) {
                    continue;
                }
                let step = match method {
                    MethodKind::PublicKey => self.try_keys().await?,
                    MethodKind::KeyboardInteractive => self.try_interactive().await?,
                    _ => self.try_password().await?,
                };
                self.asking = None;
                match step {
                    Step::LoggedIn => return Ok(()),
                    Step::Partial => {
                        partial = true;
                        break;
                    }
                    Step::Rejected => {}
                }
            }
            if !partial {
                return Err(self.failed("all authentication methods failed"));
            }
        }
    }

    fn failed(&self, what: &str) -> TransportError {
        let spec = self.ctx.spec;
        TransportError::AuthFailed(format!("{what} for {}@{}", spec.user, spec.hostname))
    }

    fn is_closed(&self) -> bool {
        self.alive.has_changed().is_err()
    }

    fn note_result(
        &mut self,
        res: Result<AuthResult, impl std::fmt::Display>,
    ) -> Result<Step, TransportError> {
        match res {
            Ok(AuthResult::Success) => Ok(Step::LoggedIn),
            Ok(AuthResult::Failure {
                remaining_methods,
                partial_success,
            }) => self.note_failure(remaining_methods, partial_success),
            Err(e) => Err(TransportError::AuthFailed(e.to_string())),
        }
    }

    fn note_failure(&mut self, methods: MethodSet, partial: bool) -> Result<Step, TransportError> {
        if methods.is_empty() && self.is_closed() {
            return Err(self.failed("the server closed the connection during login"));
        }
        self.methods = methods;
        Ok(if partial {
            Step::Partial
        } else {
            Step::Rejected
        })
    }

    // --- Keys ---

    async fn try_keys(&mut self) -> Result<Step, TransportError> {
        let files = key_files(self.ctx.spec);

        #[cfg(unix)]
        if let Some(sock) = self.ctx.auth.agent_socket()
            && let Ok(mut agent) = AgentClient::connect_uds(&sock).await
            && let Ok(identities) = agent_identities(&sock).await
        {
            // Keys named in the config go first: servers only allow a few tries.
            let is_configured = |key: &PublicKey| {
                files.iter().any(|f| {
                    f.public
                        .as_ref()
                        .is_some_and(|p| p.key_data() == key.key_data())
                })
            };
            let (first, others): (Vec<_>, Vec<_>) = identities.into_iter().partition(is_configured);
            let others = others
                .into_iter()
                .filter(|_| !self.ctx.spec.identities_only)
                .collect::<Vec<_>>();
            for key in first.into_iter().chain(others) {
                let mut signer = AgentSigner { agent: &mut agent };
                match self.offer_key(key, &mut signer).await? {
                    Step::Rejected if self.methods.contains(&MethodKind::PublicKey) => {}
                    step => return Ok(step),
                }
            }
        }

        for file in files {
            let mut signer = FileSigner {
                ctx: self.ctx,
                path: file.path,
                key: file.private,
                asked: false,
            };
            let public = match file.public {
                Some(key) => key,
                // An old PEM file only tells which key it holds once it is unlocked.
                None => match signer.unlock().await {
                    Some(key) => key.public_key().clone(),
                    None => continue,
                },
            };
            let res = self.offer_key(public, &mut signer).await;
            if signer.asked && self.is_closed() {
                self.ctx.attempt.expired.store(true, Ordering::Release);
            }
            match res? {
                Step::Rejected if self.methods.contains(&MethodKind::PublicKey) => {}
                step => return Ok(step),
            }
        }
        Ok(Step::Rejected)
    }

    async fn offer_key<S>(&mut self, key: PublicKey, signer: &mut S) -> Result<Step, TransportError>
    where
        S: russh::Signer<Error = AgentAuthError>,
    {
        if !self
            .offered_keys
            .insert(key.fingerprint(HashAlg::Sha256).to_string())
        {
            return Ok(Step::Rejected);
        }
        let hash_alg = if matches!(key.algorithm(), Algorithm::Rsa { .. }) {
            let best = self.session.best_supported_rsa_hash().await;
            best.ok().flatten().flatten()
        } else {
            None
        };
        let user = self.ctx.spec.user.as_str();
        let res = self
            .session
            .authenticate_publickey_with(user, key, hash_alg, signer)
            .await;
        self.note_result(res)
    }

    // --- Passwords and server questions ---

    async fn try_password(&mut self) -> Result<Step, TransportError> {
        while let Some((password, reuse)) = self.next_password().await? {
            let res = self
                .session
                .authenticate_password(&self.ctx.spec.user, password.as_str())
                .await;
            let step = self.note_result(res)?;
            if !matches!(step, Step::Rejected) {
                self.remember_password(&password, reuse);
                return Ok(step);
            }
            if !self.methods.contains(&MethodKind::Password) {
                break;
            }
        }
        Ok(Step::Rejected)
    }

    async fn try_interactive(&mut self) -> Result<Step, TransportError> {
        while self.asks < MAX_ASKS {
            let mut used_password = None;
            let mut answered = false;
            let mut response = self.interactive_exchange(None).await?;
            let step = loop {
                match response {
                    KeyboardInteractiveAuthResponse::Success => break Step::LoggedIn,
                    KeyboardInteractiveAuthResponse::Failure {
                        remaining_methods,
                        partial_success,
                    } => break self.note_failure(remaining_methods, partial_success)?,
                    KeyboardInteractiveAuthResponse::InfoRequest {
                        name,
                        instructions,
                        prompts,
                    } => {
                        let answers = if prompts.is_empty() {
                            Vec::new()
                        } else if is_password_question(&prompts) {
                            answered = true;
                            let Some((password, reuse)) = self.next_password().await? else {
                                return Ok(Step::Rejected);
                            };
                            let answer = password.to_string();
                            used_password = Some((password, reuse));
                            vec![answer]
                        } else {
                            answered = true;
                            let text = format!("{name} {instructions}");
                            self.ask_questions(&text, &prompts).await?
                        };
                        response = self.interactive_exchange(Some(answers)).await?;
                    }
                }
            };
            if !matches!(step, Step::Rejected) {
                if let Some((password, reuse)) = used_password {
                    self.remember_password(&password, reuse);
                }
                return Ok(step);
            }
            // Without a question there is nothing to do better next time.
            if !answered || !self.methods.contains(&MethodKind::KeyboardInteractive) {
                break;
            }
        }
        Ok(Step::Rejected)
    }

    /// Start keyboard-interactive login (`None`), or answer the server's questions.
    async fn interactive_exchange(
        &mut self,
        answers: Option<Vec<String>>,
    ) -> Result<KeyboardInteractiveAuthResponse, TransportError> {
        let mut alive = self.alive.clone();
        let exchange = async {
            match answers {
                None => {
                    let user = self.ctx.spec.user.as_str();
                    self.session
                        .authenticate_keyboard_interactive_start(user, None)
                        .await
                }
                Some(answers) => {
                    self.session
                        .authenticate_keyboard_interactive_respond(answers)
                        .await
                }
            }
        };
        // russh waits forever for an answer from a connection that is gone.
        let res = tokio::select! {
            biased;
            _ = alive.changed() => None,
            res = exchange => Some(res),
        };
        match res {
            Some(res) => res.map_err(|e| TransportError::AuthFailed(e.to_string())),
            None => Err(self.failed("the server closed the connection during login")),
        }
    }

    /// The next password worth trying, and whether to use it for other hosts. Asks the user if
    /// there is no known one. `None` once the user has been asked often enough.
    async fn next_password(&mut self) -> Result<Option<(Zeroizing<String>, bool)>, TransportError> {
        let spec = self.ctx.spec;
        if let Some(known) = self.known_password() {
            return Ok(Some((known, false)));
        }
        if self.asks >= MAX_ASKS {
            return Ok(None);
        }
        let request = CredentialRequest {
            purpose: CredentialPurpose::Password,
            fields: vec![CredentialField {
                label: "Password".to_string(),
                echo: false,
            }],
            retry: !self.tried_passwords.is_empty(),
            reusable: true,
            ..blank_request(spec)
        };
        match self.ask(request).await {
            Asked::MeanwhileKnown(password) => Ok(Some((password, false))),
            Asked::Answered { mut values, reuse } => {
                let password = values.pop().unwrap_or_default();
                if self.is_closed() {
                    let key = (spec.user.clone(), spec.hostname.clone(), spec.port);
                    let mut late = self.ctx.attempt.late_passwords.lock().unwrap();
                    late.insert(key, password);
                    drop(late);
                    return Err(self.expired());
                }
                self.tried_passwords.push(password.clone());
                Ok(Some((password, reuse)))
            }
            Asked::Skipped => Err(self.failed("no password entered")),
        }
    }

    /// A password that did not have to be asked for and was not tried on this server yet.
    fn known_password(&mut self) -> Option<Zeroizing<String>> {
        let spec = self.ctx.spec;
        let key = (spec.user.clone(), spec.hostname.clone(), spec.port);
        let late = self.ctx.attempt.late_passwords.lock().unwrap().remove(&key);
        let shared = {
            let answers = self.ctx.memory.answers.lock().unwrap();
            answers.passwords.get(&spec.user).cloned()
        };
        let known = [late, self.ctx.auth.password.clone(), shared]
            .into_iter()
            .flatten()
            .find(|p| !self.tried_passwords.contains(p))?;
        self.tried_passwords.push(known.clone());
        Some(known)
    }

    fn remember_password(&self, password: &Zeroizing<String>, reuse: bool) {
        if reuse {
            let mut answers = self.ctx.memory.answers.lock().unwrap();
            let user = self.ctx.spec.user.clone();
            answers.passwords.insert(user, password.clone());
        }
    }

    async fn ask_questions(
        &mut self,
        text: &str,
        prompts: &[Prompt],
    ) -> Result<Vec<String>, TransportError> {
        let request = CredentialRequest {
            purpose: CredentialPurpose::ServerQuestions,
            instructions: clean_server_text(text),
            fields: prompts
                .iter()
                .map(|p| CredentialField {
                    label: clean_server_text(&p.prompt),
                    echo: p.echo,
                })
                .collect(),
            retry: self.asks > 0,
            ..blank_request(self.ctx.spec)
        };
        match self.ask(request).await {
            Asked::Answered { values, .. } if self.is_closed() => {
                drop(values);
                Err(self.expired())
            }
            Asked::Answered { mut values, .. } => {
                values.resize(prompts.len(), Zeroizing::default());
                Ok(values.iter().map(|v| v.to_string()).collect())
            }
            _ => Err(self.failed("no answer entered")),
        }
    }

    fn expired(&self) -> TransportError {
        self.ctx.attempt.expired.store(true, Ordering::Release);
        self.failed("the server did not wait for the login")
    }

    async fn ask(&mut self, request: CredentialRequest) -> Asked {
        let ctx = self.ctx;
        let since = Instant::now();
        let reusable = request.reusable;
        let reply = ctx
            .attempt
            .wait_for_user(async {
                // Kept until the server has judged the answer, so that the next host in line
                // knows whether it can use it, and a retry is asked for right away.
                if self.asking.is_none() {
                    self.asking = Some(Arc::clone(&ctx.memory.asking).lock_owned().await);
                }
                if reusable && let Some(password) = self.known_password() {
                    return Asked::MeanwhileKnown(password);
                }
                ask_unless_skipped(ctx, request, since).await
            })
            .await;
        if let Asked::Answered { .. } = reply {
            self.asks += 1;
        }
        reply
    }
}

enum Asked {
    /// Another host got a password that is also meant for this one.
    MeanwhileKnown(Zeroizing<String>),
    Answered {
        values: Vec<Zeroizing<String>>,
        reuse: bool,
    },
    Skipped,
}

/// Ask the user, unless they chose to skip all hosts since this one started waiting.
async fn ask_unless_skipped(
    ctx: LoginContext<'_>,
    request: CredentialRequest,
    since: Instant,
) -> Asked {
    let skipped_all = ctx.memory.answers.lock().unwrap().skipped_all;
    if skipped_all.is_some_and(|t| t > since) {
        return Asked::Skipped;
    }
    match ctx.prompt.ask(request).await {
        CredentialReply::Answer { values, reuse } => Asked::Answered { values, reuse },
        CredentialReply::Skip { all } => {
            if all {
                ctx.memory.answers.lock().unwrap().skipped_all = Some(Instant::now());
            }
            Asked::Skipped
        }
    }
}

fn blank_request(spec: &ConnectionSpec) -> CredentialRequest {
    CredentialRequest {
        alias: spec.alias.clone(),
        user: spec.user.clone(),
        hostname: spec.hostname.clone(),
        port: spec.port,
        purpose: CredentialPurpose::Password,
        instructions: String::new(),
        fields: Vec::new(),
        retry: false,
        reusable: false,
    }
}

/// Whether the server just asks for the account's password, as PAM does, and not for something
/// that must not be reused, like a one-time code or a new password.
fn is_password_question(prompts: &[Prompt]) -> bool {
    let [only] = prompts else {
        return false;
    };
    let text = only.prompt.to_lowercase();
    let other = [
        "one-time", "one time", "otp", "token", "code", "new", "current", "retype", "again",
    ];
    !only.echo && text.contains("passwor") && !other.iter().any(|w| text.contains(w))
}

/// Make text from the server safe to show on one line.
fn clean_server_text(text: &str) -> String {
    const MAX_CHARS: usize = 300;
    let is_direction_override = |c: char| matches!(c, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let printable: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|&c| !is_direction_override(c))
        .collect();
    let words: Vec<&str> = printable.split_whitespace().collect();
    words.join(" ").chars().take(MAX_CHARS).collect()
}

// --- Key files ---

struct KeyFile {
    path: PathBuf,
    public: Option<PublicKey>,
    /// Set if the file is not encrypted.
    private: Option<Arc<PrivateKey>>,
}

impl KeyFile {
    fn load(path: PathBuf) -> Option<Self> {
        let text = Zeroizing::new(std::fs::read_to_string(&path).ok()?);
        let private = russh::keys::decode_secret_key(&text, None)
            .ok()
            .map(Arc::new);
        // `IdentityFile` may also name a public key whose private half is in the agent.
        let public = private
            .as_ref()
            .map(|k| k.public_key().clone())
            .or_else(|| {
                let key = PrivateKey::from_openssh(text.as_str()).ok()?;
                Some(key.public_key().clone())
            })
            .or_else(|| PublicKey::from_openssh(&text).ok())
            .or_else(|| {
                let mut pub_path = path.clone().into_os_string();
                pub_path.push(".pub");
                russh::keys::load_public_key(PathBuf::from(pub_path)).ok()
            });
        Some(Self {
            path,
            public,
            private,
        })
    }
}

/// The keys to try for a host: those from its config, or else the usual ones.
fn key_files(spec: &ConnectionSpec) -> Vec<KeyFile> {
    let mut paths = spec.identity_files.clone();
    if paths.is_empty()
        && let Some(home) = dirs::home_dir()
    {
        paths = ["id_ed25519", "id_ecdsa", "id_rsa"]
            .iter()
            .map(|name| home.join(".ssh").join(name))
            .collect();
    }
    paths.into_iter().filter_map(KeyFile::load).collect()
}

/// Signs with a key file. The passphrase is only asked for once a server accepts the key.
struct FileSigner<'a> {
    ctx: LoginContext<'a>,
    path: PathBuf,
    key: Option<Arc<PrivateKey>>,
    asked: bool,
}

impl FileSigner<'_> {
    async fn unlock(&mut self) -> Option<Arc<PrivateKey>> {
        if self.key.is_none() {
            self.key = self.unlock_file().await;
        }
        self.key.clone()
    }

    async fn unlock_file(&mut self) -> Option<Arc<PrivateKey>> {
        let ctx = self.ctx;
        let known = || {
            let answers = ctx.memory.answers.lock().unwrap();
            answers.unlocked_keys.get(&self.path).cloned()
        };
        if let Some(key) = known() {
            return Some(key);
        }
        if !holds_private_key(&self.path) {
            return None;
        }
        if let Some(passphrase) = &ctx.auth.passphrase
            && let Some(key) = decrypt(&self.path, passphrase.clone()).await
        {
            return Some(self.keep(key));
        }
        let since = Instant::now();
        let mut asked = false;
        let key = ctx
            .attempt
            .wait_for_user(async {
                let _asking = ctx.memory.asking.lock().await;
                if let Some(key) = known() {
                    return Some(key);
                }
                let skipped_at = {
                    let answers = ctx.memory.answers.lock().unwrap();
                    answers.skipped_keys.get(&self.path).copied()
                };
                if skipped_at.is_some_and(|t| t > since) {
                    return None;
                }
                for tries in 0..MAX_ASKS {
                    let request = CredentialRequest {
                        purpose: CredentialPurpose::KeyPassphrase(self.path.clone()),
                        fields: vec![CredentialField {
                            label: "Passphrase".to_string(),
                            echo: false,
                        }],
                        retry: tries > 0,
                        ..blank_request(ctx.spec)
                    };
                    asked = true;
                    let Asked::Answered { mut values, .. } =
                        ask_unless_skipped(ctx, request, since).await
                    else {
                        break;
                    };
                    let passphrase = values.pop().unwrap_or_default();
                    if let Some(key) = decrypt(&self.path, passphrase).await {
                        return Some(self.keep(key));
                    }
                }
                let mut answers = ctx.memory.answers.lock().unwrap();
                answers
                    .skipped_keys
                    .insert(self.path.clone(), Instant::now());
                None
            })
            .await;
        self.asked |= asked;
        key
    }

    fn keep(&self, key: PrivateKey) -> Arc<PrivateKey> {
        let key = Arc::new(key);
        let mut answers = self.ctx.memory.answers.lock().unwrap();
        answers
            .unlocked_keys
            .insert(self.path.clone(), Arc::clone(&key));
        key
    }
}

fn holds_private_key(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| Zeroizing::new(t).contains("PRIVATE KEY"))
}

/// Decrypting is slow on purpose, so it must not hold up the other connections.
async fn decrypt(path: &Path, passphrase: Zeroizing<String>) -> Option<PrivateKey> {
    let path = path.to_path_buf();
    let work = move || russh::keys::load_secret_key(path, Some(passphrase.as_str())).ok();
    tokio::task::spawn_blocking(work).await.ok().flatten()
}

fn sign(key: &PrivateKey, hash_alg: Option<HashAlg>, data: &[u8]) -> Option<Vec<u8>> {
    let signature = match key.key_data() {
        KeypairData::Rsa(rsa) => (rsa, hash_alg).try_sign(data),
        other => other.try_sign(data),
    };
    let mut encoded = Vec::new();
    signature.ok()?.encode(&mut encoded).ok()?;
    Some(encoded)
}

/// Append a signature to the login request that russh prepared. If there is none, append one that
/// the server has to refuse: russh would wait forever otherwise, instead of trying the next key.
fn append_signature(
    key: &PublicKey,
    hash_alg: Option<HashAlg>,
    mut request: CryptoVec,
    signature: Option<Vec<u8>>,
) -> CryptoVec {
    let signature = signature.unwrap_or_else(|| {
        let algorithm = match key.algorithm() {
            Algorithm::Rsa { .. } => Algorithm::Rsa { hash: hash_alg },
            other => other,
        };
        let mut invalid = Vec::new();
        let _ = algorithm.as_str().encode(&mut invalid);
        let _ = [0u8; 64].as_slice().encode(&mut invalid);
        invalid
    });
    let _ = signature.as_slice().encode(&mut request);
    request
}

impl russh::Signer for FileSigner<'_> {
    type Error = AgentAuthError;

    async fn auth_publickey_sign(
        &mut self,
        public: &PublicKey,
        hash_alg: Option<HashAlg>,
        to_sign: CryptoVec,
    ) -> Result<CryptoVec, Self::Error> {
        let key = self.unlock().await;
        let signature = key.and_then(|k| sign(&k, hash_alg, &to_sign));
        Ok(append_signature(public, hash_alg, to_sign, signature))
    }
}

/// List the agent's keys, skipping ones russh can't parse.
/// russh's own `request_identities` fails the whole list on a single unknown key
/// type (e.g. ssh-mldsa44-ed25519), which disabled agent auth entirely.
#[cfg(unix)]
async fn agent_identities(sock: &Path) -> std::io::Result<Vec<PublicKey>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const REQUEST_IDENTITIES: u8 = 11;
    const IDENTITIES_ANSWER: u8 = 12;
    // The same limit as OpenSSH.
    const MAX_ANSWER: usize = 256 * 1024;
    let mut stream = tokio::net::UnixStream::connect(sock).await?;
    stream.write_all(&[0, 0, 0, 1, REQUEST_IDENTITIES]).await?;
    let len = stream.read_u32().await? as usize;
    if len > MAX_ANSWER {
        return Err(std::io::Error::other("agent answer too long"));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(parse_identities_answer(&buf, IDENTITIES_ANSWER))
}

#[cfg(unix)]
fn parse_identities_answer(buf: &[u8], answer: u8) -> Vec<PublicKey> {
    fn take<'a>(r: &mut &'a [u8]) -> Option<&'a [u8]> {
        let n = u32::from_be_bytes(r.get(..4)?.try_into().ok()?) as usize;
        let field = r.get(4..4 + n)?;
        *r = &r[4 + n..];
        Some(field)
    }
    let mut keys = Vec::new();
    let Some((&code, mut r)) = buf.split_first() else {
        return keys;
    };
    if code != answer || r.len() < 4 {
        return keys;
    }
    let count = u32::from_be_bytes([r[0], r[1], r[2], r[3]]);
    r = &r[4..];
    for _ in 0..count {
        let (Some(blob), Some(_comment)) = (take(&mut r), take(&mut r)) else {
            break;
        };
        if let Ok(k) = russh::keys::key::parse_public_key(blob) {
            keys.push(k);
        }
    }
    keys
}

#[cfg(unix)]
struct AgentSigner<'a> {
    agent: &'a mut AgentClient<tokio::net::UnixStream>,
}

#[cfg(unix)]
impl russh::Signer for AgentSigner<'_> {
    type Error = AgentAuthError;

    async fn auth_publickey_sign(
        &mut self,
        public: &PublicKey,
        hash_alg: Option<HashAlg>,
        to_sign: CryptoVec,
    ) -> Result<CryptoVec, Self::Error> {
        // The agent may refuse, for example because the user did not confirm the use of the key.
        let signed = self.agent.sign_request(public, hash_alg, to_sign.clone());
        Ok(match signed.await {
            Ok(request) => request,
            Err(_) => append_signature(public, hash_alg, to_sign, None),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(prompt: &str, echo: bool) -> [Prompt; 1] {
        [Prompt {
            prompt: prompt.to_string(),
            echo,
        }]
    }

    #[test]
    fn only_plain_password_questions_count_as_password() {
        for text in ["Password: ", "(ops@web-01) Password:", "ops's Passwort:"] {
            assert!(is_password_question(&question(text, false)), "{text}");
        }
        for text in [
            "One-time password (OATH) for `ops': ",
            "Verification code: ",
            "New password: ",
            "Current password: ",
            "RSA token password:",
        ] {
            assert!(!is_password_question(&question(text, false)), "{text}");
        }
        assert!(!is_password_question(&question("Password: ", true)));
        assert!(!is_password_question(&[]));
    }

    #[cfg(unix)]
    #[test]
    fn agent_answer_skips_unknown_key_types() {
        fn field(out: &mut Vec<u8>, b: &[u8]) {
            out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            out.extend_from_slice(b);
        }
        // ed25519 public key blob: string "ssh-ed25519" + string 32-byte key
        let mut ed = Vec::new();
        field(&mut ed, b"ssh-ed25519");
        field(&mut ed, &[7u8; 32]);
        let mut unknown = Vec::new();
        field(&mut unknown, b"ssh-mldsa44-ed25519");
        field(&mut unknown, &[1u8; 16]);

        let mut buf = vec![12u8];
        buf.extend_from_slice(&3u32.to_be_bytes());
        for blob in [&unknown, &ed, &unknown] {
            field(&mut buf, blob);
            field(&mut buf, b"comment");
        }
        let keys = parse_identities_answer(&buf, 12);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].algorithm(), russh::keys::Algorithm::Ed25519);
        // truncated / wrong message code must not panic
        assert!(parse_identities_answer(&buf[..10], 12).is_empty());
        assert!(parse_identities_answer(&[5], 12).is_empty());
    }

    #[test]
    fn server_text_is_cleaned() {
        assert_eq!(
            clean_server_text("\x1b[2J Hello\r\n\u{202e}world  \t!"),
            "[2J Hello world !"
        );
        assert_eq!(clean_server_text(&"x".repeat(5000)).len(), 300);
    }
}
