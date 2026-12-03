//! Who asks a host's daemon for what, as the daemon resolved it.

#[derive(Debug, Clone)]
pub struct RemoteRequestContext {
    pub request_id: uuid::Uuid,
    pub operation_nonce: uuid::Uuid,
    pub principal_id: crate::domain::access::PrincipalId,
    pub principal: String,
    pub key_fingerprint: String,
    pub session_id: uuid::Uuid,
    pub source: String,
    pub request_plan_hash: Option<String>,
    pub authorization: crate::domain::access::Authorization,
    pub deadline_unix_ms: i64,
    pub scope: crate::domain::remote::RemoteScope,
    /// Derived by the daemon: the checkout of the deployed (or planned)
    /// commit. Clients never send a path.
    pub project_root: std::path::PathBuf,
    /// Set by the daemon for a plan and its apply: the release it deploys.
    pub release: Option<crate::domain::release_facts::ReleaseFacts>,
    /// The protocol the client and the daemon agreed on: every frame of
    /// the session has it, and an answer holds nothing newer.
    pub protocol: u16,
}
