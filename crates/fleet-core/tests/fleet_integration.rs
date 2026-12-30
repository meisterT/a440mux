//! End-to-end integration test: spins up 10 ephemeral in-process `russh` SSH servers,
//! connects concurrently via `SshTransport`, broadcasts commands into 10 independent
//! `libghostty-vt` terminals, and verifies screen output, OSC 133 exit codes,
//! scrollback search, and outlier clustering.

use std::sync::Arc;
use std::time::Duration;

use fleet_core::{BroadcastScope, FleetManager, SessionId, TargetFilter};
use fleet_inventory::HostEntry;
use fleet_transport::mock_server::EphemeralSshServer;
use fleet_transport::{AuthConfig, KnownHosts, PtySize, SshTransport, TrustOnFirstUse};

#[tokio::test]
async fn connects_10_ephemeral_ssh_hosts_and_broadcasts() {
    let host_count = 10usize;
    let mut servers = Vec::with_capacity(host_count);
    let mut hosts = Vec::with_capacity(host_count);

    for i in 0..host_count {
        let alias = format!("node-{i:02}");
        let srv = EphemeralSshServer::spawn(&alias).await.unwrap();
        hosts.push(HostEntry {
            alias,
            hostname: srv.addr.ip().to_string(),
            port: srv.addr.port(),
            user: "tester".to_string(),
            tags: vec!["test".to_string()],
            identity_files: Vec::new(),
            identities_only: false,
            identity_agent: None,
            forward_agent: Default::default(),
            proxy_jump: Vec::new(),
            proxy_command: None,
            user_known_hosts_file: None,
            keepalive_interval_secs: 30,
        });
        servers.push(srv);
    }

    let tmp_kh =
        std::env::temp_dir().join(format!("a440mux_test_known_hosts_{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_kh);

    let auth = AuthConfig {
        use_agent: false,
        ..Default::default()
    };

    let transport = Arc::new(SshTransport::new(
        KnownHosts::open(tmp_kh.clone()),
        Arc::new(TrustOnFirstUse),
        auth,
    ));

    let mut fleet = FleetManager::new(transport, hosts, PtySize::default(), 1000).unwrap();
    fleet.connect_all().await;

    // Wait briefly for initial OSC 133 prompts
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Broadcast a command to all 10 hosts
    fleet.scope = BroadcastScope::All;
    fleet.send_raw_bytes(b"hostname\r");

    // Poll until all 10 terminals have received their expected output & exit code 0
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let all_ready = fleet.sessions.iter().enumerate().all(|(i, s)| {
            let expected = format!("node-{i:02}");
            s.plain_text(false).contains(&expected) && s.last_exit_code() == Some(0)
        });
        if all_ready {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for all 10 libghostty-vt terminals to render broadcast output"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Verify fleet-wide scrollback search
    let matches = fleet.search_scrollback("node-07");
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].host_alias, "node-07");

    // Trigger a failure on a single outlier host (node-03) and verify OSC 133 exit code + targeting
    fleet.scope = BroadcastScope::Single;
    fleet.focused = Some(SessionId(3));
    fleet.send_raw_bytes(b"fail 42\r");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if fleet.session(SessionId(3)).unwrap().last_exit_code() == Some(42) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for OSC 133 failure exit code 42"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    fleet.apply_target_filter(TargetFilter::Failed);
    assert_eq!(fleet.target_session_ids(), vec![SessionId(3)]);

    // Verify Outlier target filter isolates node-03 (which has extra error output)
    let outlier_count = fleet.apply_target_filter(TargetFilter::Outliers);
    assert!(outlier_count >= 1);
    assert!(fleet.target_session_ids().contains(&SessionId(3)));

    let _ = std::fs::remove_file(&tmp_kh);
    drop(servers);
}

#[tokio::test]
async fn connects_through_multi_hop_proxy_jump() {
    let jump1 = EphemeralSshServer::spawn("bastion-1").await.unwrap();
    let jump2 = EphemeralSshServer::spawn("bastion-2").await.unwrap();
    let target = EphemeralSshServer::spawn("target-behind-bastion")
        .await
        .unwrap();

    let tmp_kh =
        std::env::temp_dir().join(format!("a440mux_test_proxyjump_kh_{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_kh);

    let auth = AuthConfig {
        use_agent: false,
        ..Default::default()
    };

    let transport = Arc::new(
        SshTransport::new(
            KnownHosts::open(tmp_kh.clone()),
            Arc::new(TrustOnFirstUse),
            auth,
        )
        .with_ssh_config(fleet_transport::SshConfig::default()),
    );

    let host = HostEntry {
        alias: "target-behind-bastion".to_string(),
        hostname: target.addr.ip().to_string(),
        port: target.addr.port(),
        user: "tester".to_string(),
        tags: vec![],
        identity_files: vec![],
        identities_only: false,
        identity_agent: None,
        forward_agent: Default::default(),
        proxy_jump: vec![
            format!("tester@{}:{}", jump1.addr.ip(), jump1.addr.port()),
            format!("tester@{}:{}", jump2.addr.ip(), jump2.addr.port()),
        ],
        proxy_command: None,
        user_known_hosts_file: None,
        keepalive_interval_secs: 30,
    };

    let mut fleet = FleetManager::new(transport, vec![host], PtySize::default(), 500).unwrap();
    fleet.connect_all().await;

    tokio::time::sleep(Duration::from_millis(150)).await;
    fleet.send_raw_bytes(b"hostname\r");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let s = fleet.session(SessionId(0)).unwrap();
        if s.plain_text(false).contains("target-behind-bastion") && s.last_exit_code() == Some(0) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for output through 2-hop ProxyJump chain"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let _ = std::fs::remove_file(&tmp_kh);
    drop((target, jump2, jump1));
}
