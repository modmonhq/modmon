use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine;
use tokio::net::TcpListener;
use zeroize::Zeroizing;

use super::*;
use crate::app::ports::{CommandOutput, CommandSpec, ProcessRunner};
use crate::domain::mesh::{MeshPeer, MeshState};
use crate::domain::repo_target::Ipv4Cidr;

#[derive(Default)]
struct MockWg {
    commands: Mutex<Vec<Vec<String>>>,
    preshared_keys: Mutex<BTreeMap<String, String>>,
    handshake_ts: Mutex<u64>,
}

#[async_trait]
impl ProcessRunner for MockWg {
    async fn run(&self, mut spec: CommandSpec) -> Result<CommandOutput, MmError> {
        let args = spec.arguments().map(str::to_owned).collect::<Vec<_>>();
        let stdin = spec.take_sensitive_stdin();
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(args.clone());
        let ok = |out: String| {
            Ok(CommandOutput {
                code: Some(0),
                stdout: Zeroizing::new(out),
                stderr: Zeroizing::new(String::new()),
                truncated: false,
            })
        };
        if spec.program() == "ip" && args.first().map(String::as_str) == Some("-j") {
            return ok(r#"[{"ifname":"mm0","mtu":1420,"flags":["UP"]}]"#.to_owned());
        }
        if spec.program() == "wg" {
            if args.first().map(String::as_str) == Some("set")
                && let Some(pos) = args.iter().position(|a| a == "preshared-key")
                && let (Some(peer_pub), Some(path)) = (args.get(3), args.get(pos + 1))
            {
                let content = if path == "/dev/stdin" {
                    stdin
                        .as_deref()
                        .map(String::as_str)
                        .unwrap_or_default()
                        .to_owned()
                } else {
                    std::fs::read_to_string(path).unwrap_or_default()
                };
                self.preshared_keys
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(peer_pub.clone(), content.trim().to_owned());
                return ok(String::new());
            }
            if args.first().map(String::as_str) == Some("show") {
                let field = args.get(2).map(String::as_str).unwrap_or_default();
                let ts = *self
                    .handshake_ts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let psks = self
                    .preshared_keys
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if field == "latest-handshakes" {
                    let lines = psks
                        .keys()
                        .map(|k| format!("{k}\t{ts}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    return ok(lines);
                }
                if field == "preshared-keys" {
                    let lines = psks
                        .iter()
                        .map(|(k, v)| format!("{k}\t{v}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    return ok(lines);
                }
                return ok(String::new());
            }
        }
        ok(String::new())
    }
}

fn fake_key(byte: u8) -> String {
    base64::engine::general_purpose::STANDARD.encode([byte; 32])
}

fn setup_node(
    dir: &Path,
    own_ip: Ipv4Addr,
    own_pub: &str,
    peer_name: &str,
    peer_ip: Ipv4Addr,
    peer_pub: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = MeshStore::new(dir.join("mesh"));
    store.write_key_pair(&Zeroizing::new(fake_key(0xAA)), own_pub, false)?;
    store.write_state(&MeshState {
        interface: "mm0".to_owned(),
        address: own_ip,
        prefix: 24,
        port: 51820,
        mtu: 1420,
        peers: vec![MeshPeer {
            name: peer_name.to_owned(),
            public_key: peer_pub.to_owned(),
            endpoint: format!("{peer_ip}:51820"),
            allowed_ips: vec![Ipv4Cidr {
                address: peer_ip,
                prefix: 32,
            }],
            psk_id: None,
            psk_rotated_at_unix_ms: None,
        }],
        psk_enabled: None,
        psk_required: false,
        psk_rotate_every_seconds: Some(3600),
    })?;
    Ok(())
}

struct TestPair {
    _tmp_a: tempfile::TempDir,
    _tmp_b: tempfile::TempDir,
    mock_a: Arc<MockWg>,
    mock_b: Arc<MockWg>,
    keeper_a: Arc<PskKeeper>,
    keeper_b: Arc<PskKeeper>,
    server_b: tokio::task::JoinHandle<()>,
}

async fn start_test_pair() -> Result<TestPair, Box<dyn std::error::Error>> {
    let tmp_a = crate::test_support::tempdir()?;
    let tmp_b = crate::test_support::tempdir()?;
    let (pub_a, pub_b) = (fake_key(1), fake_key(2));
    setup_node(
        tmp_a.path(),
        Ipv4Addr::new(10, 90, 0, 1),
        &pub_a,
        "node-b",
        Ipv4Addr::new(10, 90, 0, 2),
        &pub_b,
    )?;
    setup_node(
        tmp_b.path(),
        Ipv4Addr::new(10, 90, 0, 2),
        &pub_b,
        "node-a",
        Ipv4Addr::new(10, 90, 0, 1),
        &pub_a,
    )?;

    let listener_b = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
    let addr_b = listener_b.local_addr()?;
    let mock_a = Arc::new(MockWg::default());
    let mock_b = Arc::new(MockWg::default());
    let now_secs = u64::try_from(now_unix_ms() / 1_000).unwrap_or(0);
    *mock_a
        .handshake_ts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = now_secs;
    *mock_b
        .handshake_ts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = now_secs;

    let keeper_a = PskKeeper::for_test(
        tmp_a.path(),
        "node-a".to_owned(),
        mock_a.clone(),
        0,
        BTreeMap::from([("node-b".to_owned(), addr_b)]),
    );
    let keeper_b = PskKeeper::for_test(
        tmp_b.path(),
        "node-b".to_owned(),
        mock_b.clone(),
        addr_b.port(),
        BTreeMap::from([(
            "node-a".to_owned(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )]),
    );
    let server_b = tokio::spawn({
        let keeper_b = Arc::clone(&keeper_b);
        async move {
            while let Ok((stream, remote)) = listener_b.accept().await {
                let _handled = keeper_b.handle_connection(stream, remote).await;
            }
        }
    });
    Ok(TestPair {
        _tmp_a: tmp_a,
        _tmp_b: tmp_b,
        mock_a,
        mock_b,
        keeper_a,
        keeper_b,
        server_b,
    })
}

#[tokio::test]
async fn auto_onboards_rotates_recovers_crash_and_never_puts_psk_on_argv()
-> Result<(), Box<dyn std::error::Error>> {
    let pair = start_test_pair().await?;

    // 1. Full-auto onboarding: node-a (< node-b) initiates and both sides match.
    let first = pair.keeper_a.reconcile_once(None, false).await?;
    assert_eq!(first.len(), 1);
    let psk_a = pair
        .keeper_a
        .store
        .read_psk("node-b")?
        .ok_or("node-a psk")?;
    let psk_b = pair
        .keeper_b
        .store
        .read_psk("node-a")?
        .ok_or("node-b psk")?;
    assert_eq!(*psk_a, *psk_b);
    assert_eq!(first[0].psk_id, psk_id(&psk_a).ok_or("id")?);

    // Raw PSK must NEVER appear on any wg command line!
    for mock in [&pair.mock_a, &pair.mock_b] {
        let cmds = mock
            .commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            cmds.iter()
                .all(|argv| argv.iter().all(|arg| !arg.contains(psk_a.as_str()))),
            "raw PSK leaked onto argv!"
        );
    }

    // 2. Forced rotation produces a fresh ratcheted PSK on both nodes.
    let second = pair.keeper_a.rotate_now(Some("node-b")).await?;
    assert_eq!(second.len(), 1);
    assert_ne!(second[0].psk_id, first[0].psk_id);
    let psk_a2 = pair
        .keeper_a
        .store
        .read_psk("node-b")?
        .ok_or("node-a psk2")?;
    let psk_b2 = pair
        .keeper_b
        .store
        .read_psk("node-a")?
        .ok_or("node-b psk2")?;
    assert_eq!(*psk_a2, *psk_b2);
    assert_ne!(*psk_a, *psk_a2);

    // 3. Stale `.next` not committed on responder is discarded safely.
    pair.keeper_a
        .store
        .write_pending_psk("node-b", &Zeroizing::new(fake_key(0x77)))?;
    let _recovered = pair.keeper_a.reconcile_once(None, false).await?;
    assert!(pair.keeper_a.store.read_pending_psk("node-b")?.is_none());
    assert_eq!(
        pair.keeper_a
            .store
            .read_psk("node-b")?
            .as_deref()
            .map(String::as_str),
        Some(psk_a2.as_str())
    );

    // 4. Crash after responder commit promotes `.next -> .key` automatically.
    pair.keeper_a.store.write_pending_psk("node-b", &psk_a)?;
    pair.keeper_a.store.activate_pending_psk("node-b")?;
    pair.keeper_a.store.write_pending_psk("node-b", &psk_b2)?;
    let _recovered = pair.keeper_a.reconcile_once(None, false).await?;
    assert!(pair.keeper_a.store.read_pending_psk("node-b")?.is_none());
    assert_eq!(
        pair.keeper_a
            .store
            .read_psk("node-b")?
            .as_deref()
            .map(String::as_str),
        Some(psk_b2.as_str())
    );

    pair.server_b.abort();
    Ok(())
}
