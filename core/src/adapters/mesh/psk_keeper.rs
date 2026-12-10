//! Autonomous post-quantum WireGuard pre-shared key (PSK) keeper for `mmd`.
//!
//! Runs a peer listener on `<own_mesh_ip>:7954` and a background onboarding,
//! `.next` crash-recovery, and scheduled rotation loop using ML-KEM-768 +
//! BLAKE3 KDF. Raw PSKs are stored `0600` under `<state>/mesh/psk/<peer>.key`
//! and passed to `wg set ... preshared-key /dev/stdin`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use ml_kem::kem::Decapsulate as _;
use ml_kem::{
    EncapsulateDeterministic as _, Encoded, EncodedSizeUser as _, KemCore as _, MlKem768,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use zeroize::Zeroizing;

use super::kernel::Kernel;
use super::store::MeshStore;
use crate::app::ports::ProcessRunner;
use crate::domain::error::MmError;
use crate::domain::mesh::{
    MESH_HANDSHAKE_STALE_SECONDS, MeshPeer, MeshState, PSK_EXCHANGE_PORT, PskDerivation,
    derive_pair_psk, is_psk_initiator, psk_due_for_rotation, psk_id, validate_preshared_key,
};

const MAX_PSK_FRAME_BYTES: usize = 16 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const STARTUP_DELAY: Duration = Duration::from_secs(10);
const CRON_INTERVAL: Duration = Duration::from_secs(5 * 60);
const LISTEN_RETRY: Duration = Duration::from_secs(15);

/// Summary of one pair rotated by `PskKeeper::rotate_now`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PskRotatedPair {
    pub peer: String,
    pub psk_id: String,
    pub rotated_at_unix_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum PskWire {
    Query {
        from_node: String,
    },
    Status {
        active_psk_id: Option<String>,
    },
    Propose {
        from_node: String,
        from_pubkey: String,
        current_psk_id: Option<String>,
        nonce_a: String,
        mlkem_ek: String,
    },
    Staged {
        ct: String,
        nonce_b: String,
        new_psk_id: String,
    },
    Commit {
        from_node: String,
        new_psk_id: String,
    },
    Committed {
        new_psk_id: String,
    },
    Reject {
        reason: String,
    },
}

/// Manages automatic WireGuard PSK onboarding, crash recovery, and scheduled
/// post-quantum rotation on one cluster node.
pub struct PskKeeper {
    own_node: String,
    store: MeshStore,
    kernel: Kernel,
    port: u16,
    /// Optional peer address overrides for loopback unit tests.
    peer_ports: std::collections::BTreeMap<String, SocketAddr>,
    /// Serializes local state/file mutations across listener and cron tasks.
    mutate: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for PskKeeper {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PskKeeper")
            .field("own_node", &self.own_node)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl PskKeeper {
    #[must_use]
    pub fn new(state_root: &Path, own_node: String, process: Arc<dyn ProcessRunner>) -> Arc<Self> {
        Arc::new(Self {
            own_node,
            store: MeshStore::new(state_root.join("mesh")),
            kernel: Kernel::new(process),
            port: PSK_EXCHANGE_PORT,
            peer_ports: std::collections::BTreeMap::new(),
            mutate: tokio::sync::Mutex::new(()),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        state_root: &Path,
        own_node: String,
        process: Arc<dyn ProcessRunner>,
        port: u16,
        peer_ports: std::collections::BTreeMap<String, SocketAddr>,
    ) -> Arc<Self> {
        Arc::new(Self {
            own_node,
            store: MeshStore::new(state_root.join("mesh")),
            kernel: Kernel::new(process),
            port,
            peer_ports,
            mutate: tokio::sync::Mutex::new(()),
        })
    }

    /// Runs the peer listener and automatic onboarding/rotation cron loop until
    /// `mmd` exits.
    pub async fn run(self: Arc<Self>) {
        let listener = Arc::clone(&self);
        let cron = self;
        tokio::join!(listener.serve_loop(), cron.cron_loop());
    }

    async fn serve_loop(self: Arc<Self>) {
        loop {
            let bind_ip = match self.store.state() {
                Ok(Some(state)) => state.address,
                _ => {
                    tokio::time::sleep(LISTEN_RETRY).await;
                    continue;
                }
            };
            let address = SocketAddr::new(IpAddr::V4(bind_ip), self.port);
            let listener = match TcpListener::bind(address).await {
                Ok(listener) => listener,
                Err(error) => {
                    tracing::debug!(%address, %error, "mesh PSK listener waiting for mesh address");
                    tokio::time::sleep(LISTEN_RETRY).await;
                    continue;
                }
            };
            self.accept_until_address_changes(listener, bind_ip).await;
        }
    }

    async fn accept_until_address_changes(&self, listener: TcpListener, bound_ip: Ipv4Addr) {
        let mut check = tokio::time::interval(Duration::from_secs(30));
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, remote)) => {
                            if let Err(error) = self.handle_connection(stream, remote).await {
                                tracing::debug!(%remote, %error, "mesh PSK peer session ended");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "mesh PSK listener accept failed");
                            return;
                        }
                    }
                }
                _ = check.tick() => {
                    let current = self.store.state().ok().flatten().map(|s| s.address);
                    if current != Some(bound_ip) {
                        return;
                    }
                }
            }
        }
    }

    async fn cron_loop(self: Arc<Self>) {
        tokio::time::sleep(STARTUP_DELAY).await;
        loop {
            if let Err(error) = self.reconcile_once(None, false).await {
                tracing::debug!(%error, "mesh PSK reconciliation pass reported a problem");
            }
            tokio::time::sleep(CRON_INTERVAL).await;
        }
    }

    /// Triggers an immediate crash-safe PSK rotation for `peer_filter` (or all
    /// peers when `None`), returning every pair rotated.
    pub async fn rotate_now(
        &self,
        peer_filter: Option<&str>,
    ) -> Result<Vec<PskRotatedPair>, MmError> {
        self.reconcile_once(peer_filter, true).await
    }

    /// Runs one pass of crash recovery, full-auto onboarding, and scheduled
    /// (or forced) rotation.
    pub async fn reconcile_once(
        &self,
        peer_filter: Option<&str>,
        force: bool,
    ) -> Result<Vec<PskRotatedPair>, MmError> {
        let Some(state) = self.store.state()? else {
            return Ok(Vec::new());
        };
        if !force && !state.psk_auto_enabled() {
            return Ok(Vec::new());
        }
        self.recover_pending_psks(&state).await;
        let now_ms = now_unix_ms();
        let now_secs = u64::try_from(now_ms / 1_000).unwrap_or(0);
        let kernel_peers = self
            .kernel
            .peers(&state.interface)
            .await
            .unwrap_or_default();
        let mut rotated = Vec::new();
        for peer in &state.peers {
            if let Some(wanted) = peer_filter
                && peer.name != wanted
            {
                continue;
            }
            if !force && !is_psk_initiator(&self.own_node, &peer.name) {
                continue;
            }
            let has_local = self.store.read_psk(&peer.name)?.is_some();
            let needs_onboard = !has_local || peer.psk_id.is_none();
            let needs_rotate = force
                || psk_due_for_rotation(
                    peer.psk_rotated_at_unix_ms,
                    now_ms,
                    state.psk_rotation_seconds(),
                );
            if !needs_onboard && !needs_rotate {
                continue;
            }
            // Safety gate: never run a scheduled rotation against a peer whose
            // WireGuard handshake is stale/offline; retry once it is healthy.
            if !force
                && !needs_onboard
                && !peer_handshake_healthy(&kernel_peers, &peer.public_key, now_secs)
            {
                tracing::debug!(peer = %peer.name, "skipping scheduled PSK rotation while peer handshake is stale");
                continue;
            }
            match self.exchange_with_peer(&state, peer).await {
                Ok(done) => rotated.push(done),
                Err(error) => {
                    if force {
                        return Err(error);
                    }
                    tracing::debug!(peer = %peer.name, %error, "mesh PSK onboarding/rotation deferred");
                }
            }
        }
        Ok(rotated)
    }

    /// Recovers any `.next` file left on disk by an interrupted commit by
    /// asking the peer whether it committed that exact `psk_id`.
    async fn recover_pending_psks(&self, state: &MeshState) {
        let Ok(pending) = self.store.pending_psk_peers() else {
            return;
        };
        for peer_name in pending {
            let Some(peer) = state.peers.iter().find(|p| p.name == peer_name) else {
                let _discarded = self.store.discard_pending_psk(&peer_name);
                continue;
            };
            let Ok(Some(staged)) = self.store.read_pending_psk(&peer_name) else {
                continue;
            };
            let Some(staged_id) = psk_id(&staged) else {
                let _discarded = self.store.discard_pending_psk(&peer_name);
                continue;
            };
            let Ok(Some(addr)) = self.peer_socket(peer) else {
                continue;
            };
            let Ok(active_on_peer) = self.query_peer_psk_id(addr).await else {
                continue;
            };
            let _guard = self.mutate.lock().await;
            if active_on_peer.as_deref() == Some(staged_id.as_str()) {
                if let Err(error) = self.activate_local_psk(state, peer, &staged_id).await {
                    tracing::warn!(peer = %peer.name, %error, "failed recovering committed PSK");
                }
            } else {
                let _discarded = self.store.discard_pending_psk(&peer.name);
            }
        }
    }

    async fn query_peer_psk_id(&self, addr: SocketAddr) -> Result<Option<String>, MmError> {
        let mut stream = connect_timed(addr).await?;
        write_wire(
            &mut stream,
            &PskWire::Query {
                from_node: self.own_node.clone(),
            },
        )
        .await?;
        match read_wire(&mut stream).await? {
            PskWire::Status { active_psk_id } => Ok(active_psk_id),
            PskWire::Reject { reason } => Err(MmError::Security { message: reason }),
            _ => Err(MmError::RuntimeResponse {
                message: "unexpected PSK status response".to_owned(),
            }),
        }
    }

    /// Runs the 3-phase crash-safe ML-KEM-768 PSK exchange as initiator.
    async fn exchange_with_peer(
        &self,
        state: &MeshState,
        peer: &MeshPeer,
    ) -> Result<PskRotatedPair, MmError> {
        let own_pub = self.store.public_key()?.ok_or_else(|| MmError::State {
            message: "this node has no mesh public key".to_owned(),
        })?;
        let addr = self.peer_socket(peer)?.ok_or_else(|| MmError::Target {
            message: format!("peer '{}' has no mesh /32 address", peer.name),
        })?;
        let current_raw = self.store.read_psk(&peer.name)?;
        let current_bytes = current_raw
            .as_deref()
            .and_then(|raw| validate_preshared_key(raw).ok());
        let current_id = current_raw.as_deref().and_then(|raw| psk_id(raw));

        let d = random_32()?;
        let z = random_32()?;
        let nonce_a = random_32()?;
        let (dk, ek) = MlKem768::generate_deterministic(&(*d).into(), &(*z).into());
        let ek_b64 = base64::engine::general_purpose::STANDARD.encode(ek.as_bytes());
        let nonce_a_b64 = base64::engine::general_purpose::STANDARD.encode(*nonce_a);

        let mut stream = connect_timed(addr).await?;
        write_wire(
            &mut stream,
            &PskWire::Propose {
                from_node: self.own_node.clone(),
                from_pubkey: own_pub.clone(),
                current_psk_id: current_id,
                nonce_a: nonce_a_b64,
                mlkem_ek: ek_b64,
            },
        )
        .await?;

        let (ct_b64, nonce_b_b64, expected_id) = match read_wire(&mut stream).await? {
            PskWire::Staged {
                ct,
                nonce_b,
                new_psk_id,
            } => (ct, nonce_b, new_psk_id),
            PskWire::Reject { reason } => return Err(MmError::Security { message: reason }),
            _ => {
                return Err(MmError::RuntimeResponse {
                    message: "unexpected PSK stage response".to_owned(),
                });
            }
        };

        let ct_bytes = decode_fixed::<1088>(&ct_b64, "ML-KEM ciphertext")?;
        let nonce_b = Zeroizing::new(decode_fixed::<32>(&nonce_b_b64, "responder nonce")?);
        let shared = dk
            .decapsulate(&ct_bytes.into())
            .map_err(|_| MmError::Security {
                message: "ML-KEM decapsulation failed".to_owned(),
            })?;
        let shared_arr: Zeroizing<[u8; 32]> = Zeroizing::new(shared.into());
        let new_psk = derive_pair_psk(&PskDerivation {
            pubkey_a: &own_pub,
            pubkey_b: &peer.public_key,
            current_psk: current_bytes.as_deref(),
            pq_shared_secret: &shared_arr,
            initiator_nonce: &nonce_a,
            responder_nonce: &nonce_b,
        });
        let derived_id = psk_id(&new_psk).ok_or_else(|| MmError::Security {
            message: "derived PSK failed validation".to_owned(),
        })?;
        if derived_id != expected_id {
            return Err(MmError::Security {
                message: format!(
                    "peer '{}' derived a different PSK fingerprint ({expected_id} != {derived_id})",
                    peer.name
                ),
            });
        }

        self.commit_staged_psk(&mut stream, state, peer, &new_psk, &derived_id)
            .await
    }

    async fn commit_staged_psk(
        &self,
        stream: &mut TcpStream,
        state: &MeshState,
        peer: &MeshPeer,
        new_psk: &Zeroizing<String>,
        derived_id: &str,
    ) -> Result<PskRotatedPair, MmError> {
        {
            let _guard = self.mutate.lock().await;
            self.store.write_pending_psk(&peer.name, new_psk)?;
        }
        write_wire(
            stream,
            &PskWire::Commit {
                from_node: self.own_node.clone(),
                new_psk_id: derived_id.to_owned(),
            },
        )
        .await?;
        match read_wire(stream).await? {
            PskWire::Committed { new_psk_id } if new_psk_id == derived_id => {}
            PskWire::Reject { reason } => {
                let _guard = self.mutate.lock().await;
                let _discarded = self.store.discard_pending_psk(&peer.name);
                return Err(MmError::Security { message: reason });
            }
            _ => {
                return Err(MmError::RuntimeResponse {
                    message: "unexpected PSK commit response".to_owned(),
                });
            }
        }
        let _guard = self.mutate.lock().await;
        let rotated_at = self.activate_local_psk(state, peer, derived_id).await?;
        tracing::info!(peer = %peer.name, psk_id = %derived_id, "activated new WireGuard pre-shared key");
        Ok(PskRotatedPair {
            peer: peer.name.clone(),
            psk_id: derived_id.to_owned(),
            rotated_at_unix_ms: rotated_at,
        })
    }

    /// Handles one incoming peer connection on port 7954.
    pub(crate) async fn handle_connection(
        &self,
        mut stream: TcpStream,
        remote: SocketAddr,
    ) -> Result<(), MmError> {
        let Some(state) = self.store.state()? else {
            let _rejected = write_wire(
                &mut stream,
                &PskWire::Reject {
                    reason: "this node has no mesh state".to_owned(),
                },
            )
            .await;
            return Ok(());
        };
        let first = read_wire(&mut stream).await?;
        match first {
            PskWire::Query { from_node } => {
                self.handle_query(&mut stream, &state, remote, &from_node)
                    .await
            }
            PskWire::Propose {
                from_node,
                from_pubkey,
                current_psk_id,
                nonce_a,
                mlkem_ek,
            } => {
                self.handle_propose(
                    &mut stream,
                    &state,
                    remote,
                    (&from_node, &from_pubkey, current_psk_id.as_deref()),
                    (&nonce_a, &mlkem_ek),
                )
                .await
            }
            _ => {
                let _rejected = write_wire(
                    &mut stream,
                    &PskWire::Reject {
                        reason: "unexpected PSK protocol message".to_owned(),
                    },
                )
                .await;
                Ok(())
            }
        }
    }

    async fn handle_query(
        &self,
        stream: &mut TcpStream,
        state: &MeshState,
        remote: SocketAddr,
        from_node: &str,
    ) -> Result<(), MmError> {
        let Some(peer) = self.authorize_peer(state, remote, from_node, None) else {
            let _rejected = write_wire(
                stream,
                &PskWire::Reject {
                    reason: "unrecognized mesh peer".to_owned(),
                },
            )
            .await;
            return Ok(());
        };
        let active_psk_id = self
            .store
            .read_psk(&peer.name)?
            .as_deref()
            .and_then(|raw| psk_id(raw));
        write_wire(stream, &PskWire::Status { active_psk_id }).await
    }

    async fn handle_propose(
        &self,
        stream: &mut TcpStream,
        state: &MeshState,
        remote: SocketAddr,
        (from_node, from_pubkey, current_psk_id): (&str, &str, Option<&str>),
        (nonce_a_b64, mlkem_ek_b64): (&str, &str),
    ) -> Result<(), MmError> {
        let Some(peer) = self.authorize_peer(state, remote, from_node, Some(from_pubkey)) else {
            let _rejected = write_wire(
                stream,
                &PskWire::Reject {
                    reason: "peer identity or mesh address does not match".to_owned(),
                },
            )
            .await;
            return Ok(());
        };
        let own_pub = self.store.public_key()?.ok_or_else(|| MmError::State {
            message: "this node has no mesh public key".to_owned(),
        })?;
        let current_raw = self.store.read_psk(&peer.name)?;
        let current_bytes = match (current_raw.as_deref(), current_psk_id) {
            (Some(raw), Some(claimed)) if psk_id(raw).as_deref() == Some(claimed) => {
                validate_preshared_key(raw).ok()
            }
            _ => None,
        };
        let ek_bytes = decode_fixed::<1184>(mlkem_ek_b64, "ML-KEM encapsulation key")?;
        let ek = <MlKem768 as ml_kem::KemCore>::EncapsulationKey::from_bytes(&Encoded::<
            <MlKem768 as ml_kem::KemCore>::EncapsulationKey,
        >::from(
            ek_bytes
        ));
        let seed_m = random_32()?;
        let nonce_b = random_32()?;
        let nonce_a = Zeroizing::new(decode_fixed::<32>(nonce_a_b64, "initiator nonce")?);
        let (ct, shared) = ek
            .encapsulate_deterministic(&(*seed_m).into())
            .map_err(|_| MmError::Security {
                message: "ML-KEM encapsulation failed".to_owned(),
            })?;
        let shared_arr: Zeroizing<[u8; 32]> = Zeroizing::new(shared.into());
        let new_psk = derive_pair_psk(&PskDerivation {
            pubkey_a: &peer.public_key,
            pubkey_b: &own_pub,
            current_psk: current_bytes.as_deref(),
            pq_shared_secret: &shared_arr,
            initiator_nonce: &nonce_a,
            responder_nonce: &nonce_b,
        });
        let new_id = psk_id(&new_psk).ok_or_else(|| MmError::Security {
            message: "derived PSK failed validation".to_owned(),
        })?;
        {
            let _guard = self.mutate.lock().await;
            self.store.write_pending_psk(&peer.name, &new_psk)?;
        }
        write_wire(
            stream,
            &PskWire::Staged {
                ct: base64::engine::general_purpose::STANDARD.encode(ct.as_slice()),
                nonce_b: base64::engine::general_purpose::STANDARD.encode(*nonce_b),
                new_psk_id: new_id.clone(),
            },
        )
        .await?;

        match read_wire(stream).await? {
            PskWire::Commit {
                from_node: commit_node,
                new_psk_id,
            } if commit_node == from_node && new_psk_id == new_id => {
                let _guard = self.mutate.lock().await;
                self.activate_local_psk(state, peer, &new_id).await?;
                tracing::info!(peer = %peer.name, psk_id = %new_id, "committed new WireGuard pre-shared key from peer");
                write_wire(stream, &PskWire::Committed { new_psk_id: new_id }).await
            }
            _ => {
                let _guard = self.mutate.lock().await;
                let _discarded = self.store.discard_pending_psk(&peer.name);
                let _rejected = write_wire(
                    stream,
                    &PskWire::Reject {
                        reason: "commit did not match staged PSK".to_owned(),
                    },
                )
                .await;
                Ok(())
            }
        }
    }

    fn authorize_peer<'a>(
        &self,
        state: &'a MeshState,
        remote: SocketAddr,
        from_node: &str,
        from_pubkey: Option<&str>,
    ) -> Option<&'a MeshPeer> {
        let peer = state.peers.iter().find(|p| p.name == from_node)?;
        if let Some(pubkey) = from_pubkey
            && peer.public_key != pubkey
        {
            return None;
        }
        if let Some(expected) = self.peer_ports.get(from_node) {
            if remote.ip() != expected.ip() {
                return None;
            }
        } else {
            let expected_ip = peer_mesh_ip(peer)?;
            if remote.ip() != IpAddr::V4(expected_ip) {
                return None;
            }
        }
        Some(peer)
    }

    fn peer_socket(&self, peer: &MeshPeer) -> Result<Option<SocketAddr>, MmError> {
        if let Some(override_addr) = self.peer_ports.get(&peer.name) {
            return Ok(Some(*override_addr));
        }
        Ok(peer_mesh_ip(peer).map(|ip| SocketAddr::new(IpAddr::V4(ip), self.port)))
    }

    async fn activate_local_psk(
        &self,
        state: &MeshState,
        peer: &MeshPeer,
        new_id: &str,
    ) -> Result<i64, MmError> {
        let _active_path = self.store.activate_pending_psk(&peer.name)?;
        let now_ms = now_unix_ms();
        if let Some(mut stored) = self.store.state()? {
            if let Some(entry) = stored.peers.iter_mut().find(|p| p.name == peer.name) {
                entry.psk_id = Some(new_id.to_owned());
                entry.psk_rotated_at_unix_ms = Some(now_ms);
            }
            self.store.write_state(&stored)?;
        }
        if self.kernel.link(&state.interface).await?.is_some()
            && let Some(psk) = self.store.read_psk(&peer.name)?
        {
            self.kernel
                .set_peer_preshared_key(&state.interface, &peer.public_key, &psk)
                .await?;
        }
        Ok(now_ms)
    }
}

fn peer_mesh_ip(peer: &MeshPeer) -> Option<Ipv4Addr> {
    peer.allowed_ips
        .iter()
        .find(|cidr| cidr.prefix == 32)
        .map(|cidr| cidr.address)
}

fn peer_handshake_healthy(
    kernel_peers: &[super::kernel::KernelPeer],
    pubkey: &str,
    now_secs: u64,
) -> bool {
    kernel_peers
        .iter()
        .find(|p| p.public_key == pubkey)
        .is_some_and(|p| {
            p.latest_handshake != 0
                && now_secs.saturating_sub(p.latest_handshake) <= MESH_HANDSHAKE_STALE_SECONDS
        })
}

fn random_32() -> Result<Zeroizing<[u8; 32]>, MmError> {
    let mut bytes = Zeroizing::new([0_u8; 32]);
    getrandom::fill(&mut *bytes).map_err(|error| MmError::Security {
        message: format!("OS random generator failed: {error}"),
    })?;
    Ok(bytes)
}

fn decode_fixed<const N: usize>(text: &str, what: &str) -> Result<[u8; N], MmError> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|_| MmError::Security {
            message: format!("invalid base64 for {what}"),
        })?;
    decoded.try_into().map_err(|_| MmError::Security {
        message: format!("{what} had unexpected byte length"),
    })
}

async fn connect_timed(addr: SocketAddr) -> Result<TcpStream, MmError> {
    tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| MmError::Timeout {
            message: format!("timed out connecting to mesh peer PSK port {addr}"),
        })?
        .map_err(|source| MmError::Io {
            context: format!("connecting to mesh peer PSK port {addr}"),
            source,
        })
}

async fn write_wire(stream: &mut TcpStream, message: &PskWire) -> Result<(), MmError> {
    let body = serde_json::to_vec(message).map_err(|error| MmError::State {
        message: format!("encoding PSK message: {error}"),
    })?;
    let length = u32::try_from(body.len()).map_err(|_| MmError::Security {
        message: "PSK frame too large".to_owned(),
    })?;
    tokio::time::timeout(IO_TIMEOUT, async {
        stream.write_all(&length.to_be_bytes()).await?;
        stream.write_all(&body).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| MmError::Timeout {
        message: "timed out writing PSK frame".to_owned(),
    })?
    .map_err(|source| MmError::Io {
        context: "writing PSK frame".to_owned(),
        source,
    })
}

async fn read_wire(stream: &mut TcpStream) -> Result<PskWire, MmError> {
    tokio::time::timeout(IO_TIMEOUT, async {
        let mut header = [0_u8; 4];
        stream.read_exact(&mut header).await?;
        let length = usize::try_from(u32::from_be_bytes(header)).unwrap_or(usize::MAX);
        if length == 0 || length > MAX_PSK_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "PSK frame size out of bounds",
            ));
        }
        let mut body = vec![0_u8; length];
        stream.read_exact(&mut body).await?;
        serde_json::from_slice(&body)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    })
    .await
    .map_err(|_| MmError::Timeout {
        message: "timed out reading PSK frame".to_owned(),
    })?
    .map_err(|source| MmError::Io {
        context: "reading PSK frame".to_owned(),
        source,
    })
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
#[path = "psk_keeper_tests.rs"]
mod tests;
