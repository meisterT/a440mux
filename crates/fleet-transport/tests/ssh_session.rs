//! What happens on an established SSH session, against the in-process mock server.

use std::sync::Arc;
use std::time::Duration;

use fleet_transport::mock_server::{EphemeralSshServer, MockOptions};
use fleet_transport::{
    AuthConfig, ConnectionSpec, KnownHosts, PtySize, SshConfig, SshTransport, Transport,
    TransportEvent, TrustOnFirstUse,
};

fn spec(server: &EphemeralSshServer) -> ConnectionSpec {
    let mut spec = ConnectionSpec::from(SshConfig::default().resolve("mock"));
    spec.hostname = server.addr.ip().to_string();
    spec.port = server.addr.port();
    spec.user_known_hosts_file = Some("/dev/null".into());
    spec
}

fn transport() -> SshTransport {
    let auth = AuthConfig {
        use_agent: false,
        allow_none_auth: true,
        ..Default::default()
    };
    SshTransport::new(
        KnownHosts::open("/dev/null".into()),
        Arc::new(TrustOnFirstUse),
        auth,
    )
    .with_ssh_config(SshConfig::default())
}

/// A paste much larger than the receive window, into a program that echoes it: the client has to
/// keep reading while it waits for the server to make room.
#[tokio::test]
async fn large_paste_does_not_stall() {
    const LEN: usize = 3 * 1024 * 1024;
    let options = MockOptions {
        window_size: 64 * 1024,
    };
    let server = EphemeralSshServer::spawn_with("mock", options)
        .await
        .unwrap();
    let mut session = transport()
        .connect(&spec(&server), PtySize::default())
        .await
        .unwrap();
    session.handle.write(&vec![b'x'; LEN]).unwrap();

    let mut echoed = 0;
    let all = async {
        while echoed < LEN {
            match session.events.recv().await {
                Some(TransportEvent::Data(d)) => echoed += d.iter().filter(|&&b| b == b'x').count(),
                other => panic!("session ended early: {other:?}"),
            }
        }
    };
    let res = tokio::time::timeout(Duration::from_secs(20), all).await;
    assert!(res.is_ok(), "stalled after {echoed} of {LEN} bytes");
}
