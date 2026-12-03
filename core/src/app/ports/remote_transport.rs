use async_trait::async_trait;

use super::remote::{no_recreate, no_store, no_values};
use crate::app::ports::{ExecStream, LogStream};
use crate::domain::build::BuildReceipt;
use crate::domain::deployment::DeploymentResult;
use crate::domain::error::MmError;
use crate::domain::observability::{
    ExecRequest, LogRequest, OperationCancellation, RestartOutcome, RestartRequest,
};
use crate::domain::remote::{
    ClusterPlanSeal, NodeFacts, RemoteAccessPlan, RemoteDeploymentPlan, RemoteIdentity, RemoteScope,
};
use crate::domain::scheduler::{JobRun, JobRunRequest, JobRunsRequest};
use crate::domain::users::AccessChange;
use crate::domain::workspace::WorkspaceSnapshot;

#[async_trait]
pub trait RemoteTransport: Send + Sync {
    async fn status(&self, scope: RemoteScope) -> Result<WorkspaceSnapshot, MmError>;

    /// Offers a commit's bundle to a host the project is pushed to, and
    /// sends the file at `bundle` when the host does not hold the commit.
    async fn deliver(
        &self,
        _scope: RemoteScope,
        _offer: crate::domain::delivery::BundleOffer,
        _bundle: Option<std::path::PathBuf>,
    ) -> Result<crate::domain::delivery::Delivered, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot deliver a commit's files".to_owned(),
        })
    }

    async fn logs(
        &self,
        scope: RemoteScope,
        request: LogRequest,
        cancellation: OperationCancellation,
    ) -> Result<LogStream, MmError>;

    async fn exec(
        &self,
        scope: RemoteScope,
        request: ExecRequest,
        cancellation: OperationCancellation,
    ) -> Result<ExecStream, MmError>;

    async fn plan_deployment(
        &self,
        scope: RemoteScope,
        commit: String,
        receipt: Option<BuildReceipt>,
        release: crate::domain::release_facts::ReleaseRequest,
    ) -> Result<RemoteDeploymentPlan, MmError>;

    /// Applies a reviewed plan. `None` when the host is a cluster node the
    /// plan places no service on.
    async fn apply_deployment(
        &self,
        scope: RemoteScope,
        remote_plan_hash: String,
    ) -> Result<Option<DeploymentResult>, MmError>;

    /// After every node of cluster plan `cluster_plan_hash` has applied:
    /// has this node stop the services its section moved to other nodes.
    /// Returns what it stopped.
    async fn finish_moves(
        &self,
        _scope: RemoteScope,
        _cluster_plan_hash: String,
    ) -> Result<Vec<crate::domain::placement::PlacedService>, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot finish the moves of a cluster plan".to_owned(),
        })
    }

    /// One step of rolling out the reviewed plan `plan_hash` on this host.
    /// `patience` is how long the step may take.
    async fn rollout(
        &self,
        _scope: RemoteScope,
        _plan_hash: String,
        _step: crate::domain::rollout::RolloutStep,
        _patience: std::time::Duration,
    ) -> Result<crate::domain::rollout::RolloutAnswer, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot roll a deployment out in steps".to_owned(),
        })
    }

    /// What the host's resolver answers for the environment's names.
    async fn names(
        &self,
        _scope: RemoteScope,
    ) -> Result<crate::domain::discovery::NameReport, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot read a node's names".to_owned(),
        })
    }

    /// The deployments the host remembers.
    async fn deployment_status(
        &self,
        _scope: RemoteScope,
    ) -> Result<crate::domain::rollout::NodeDeploymentStatus, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot read a host's deployments".to_owned(),
        })
    }

    /// Stops what runs for the environment on the host (`operation`, by
    /// its ID or the start of it, or whatever runs), and undoes a
    /// deployment that changed the host.
    async fn cancel(
        &self,
        _scope: RemoteScope,
        _operation: Option<String>,
    ) -> Result<crate::domain::rollout::CancelOutcome, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot cancel an operation on a host".to_owned(),
        })
    }

    /// Has a cluster node keep the seal that binds its plan into a cluster
    /// plan; the node refuses a seal that does not cover its plan.
    async fn seal_plan(
        &self,
        scope: RemoteScope,
        seal: ClusterPlanSeal,
    ) -> Result<ClusterPlanSeal, MmError>;

    /// The seal a cluster node keeps for a cluster plan it can still apply.
    async fn sealed_plan(
        &self,
        scope: RemoteScope,
        cluster_plan_hash: String,
    ) -> Result<ClusterPlanSeal, MmError>;

    /// The host's node name, `mmd` version, and last applied deployment.
    async fn node(&self, scope: RemoteScope) -> Result<NodeFacts, MmError>;

    /// The host's WireGuard interface: each peer's endpoint, last
    /// handshake, and traffic.
    async fn mesh_status(
        &self,
        _scope: RemoteScope,
    ) -> Result<crate::domain::mesh::MeshNodeStatus, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot read a node's mesh".to_owned(),
        })
    }

    /// The cluster networks the host stored, and what differs on it.
    async fn networks(
        &self,
        _scope: RemoteScope,
    ) -> Result<crate::domain::cluster_network::NodeNetworkStatus, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot read a node's networks".to_owned(),
        })
    }

    /// Each OCI runtime the host's policy offers, tried on its engine.
    async fn runtimes(
        &self,
        _scope: RemoteScope,
    ) -> Result<crate::domain::hardening::HostRuntimeStatus, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot ask a host about its runtimes".to_owned(),
        })
    }

    /// What the host says about the cluster's shared volumes, which
    /// `storage_node` keeps.
    async fn storage_status(
        &self,
        _scope: RemoteScope,
        _storage_node: String,
        _sizes: bool,
    ) -> Result<crate::domain::shared_storage::StorageNodeStatus, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot read a node's shared storage".to_owned(),
        })
    }

    /// What deleting a shared volume would remove on the storage node.
    async fn plan_volume_delete(
        &self,
        _scope: RemoteScope,
        _volume: crate::domain::shared_storage::VolumeName,
    ) -> Result<crate::domain::shared_storage::VolumeDeletePlan, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot delete a shared volume".to_owned(),
        })
    }

    /// Deletes a shared volume on the storage node, once its plan was
    /// reviewed.
    async fn delete_volume(
        &self,
        _scope: RemoteScope,
        _volume: crate::domain::shared_storage::VolumeName,
        _plan_hash: String,
    ) -> Result<crate::domain::shared_storage::VolumeDeleted, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot delete a shared volume".to_owned(),
        })
    }

    async fn plan_team_sync(
        &self,
        scope: RemoteScope,
        commit: String,
    ) -> Result<RemoteAccessPlan, MmError>;

    async fn apply_team_sync(
        &self,
        scope: RemoteScope,
        remote_plan_hash: String,
    ) -> Result<AccessChange, MmError>;

    async fn whoami(&self, scope: RemoteScope) -> Result<RemoteIdentity, MmError>;

    /// Restarts a service's containers on the host and waits until they
    /// are healthy again.
    async fn restart(
        &self,
        _scope: RemoteScope,
        _request: RestartRequest,
    ) -> Result<RestartOutcome, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot restart a service".to_owned(),
        })
    }

    /// `restart`, with new containers from the deployed configuration.
    async fn recreate(
        &self,
        _scope: RemoteScope,
        _request: RestartRequest,
    ) -> Result<RestartOutcome, MmError> {
        Err(no_recreate())
    }

    /// Runs a declared job on the host.
    async fn run_job(
        &self,
        _scope: RemoteScope,
        _request: JobRunRequest,
        _patience: std::time::Duration,
    ) -> Result<JobRun, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot run a job".to_owned(),
        })
    }

    /// The job runs the host recorded, newest first.
    async fn job_runs(
        &self,
        _scope: RemoteScope,
        _request: JobRunsRequest,
    ) -> Result<Vec<JobRun>, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot read a host's job runs".to_owned(),
        })
    }

    /// The schedules the host keeps.
    async fn schedules(
        &self,
        _scope: RemoteScope,
    ) -> Result<Vec<crate::domain::scheduler::ScheduleRecord>, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot read a host's schedules".to_owned(),
        })
    }

    /// Pauses or resumes one schedule the host keeps.
    async fn set_schedule(
        &self,
        _scope: RemoteScope,
        _toggle: crate::domain::scheduler::ScheduleToggle,
    ) -> Result<crate::domain::scheduler::ScheduleRecord, MmError> {
        Err(MmError::Environment {
            message: "this connection cannot pause a schedule".to_owned(),
        })
    }

    /// The age recipient of the host's store.
    async fn secret_recipient(&self, _scope: RemoteScope) -> Result<String, MmError> {
        Err(no_values())
    }

    /// One step of staging secrets and variables on the host.
    async fn stage_values(
        &self,
        _scope: RemoteScope,
        _stage: crate::domain::staged::ValueStage,
    ) -> Result<crate::domain::staged::StageAnswer, MmError> {
        Err(no_values())
    }

    /// What the host holds and has staged for each declared key.
    async fn host_values(
        &self,
        _scope: RemoteScope,
    ) -> Result<crate::domain::staged::NodeValues, MmError> {
        Err(no_values())
    }

    /// A snapshot of the host's member, with its keys, sealed to `recipient`.
    async fn store_snapshot(&self, _scope: RemoteScope, _to: String) -> Result<String, MmError> {
        Err(no_store())
    }

    /// One step of putting a snapshot of the managed store back on the host.
    async fn store_restore(
        &self,
        _scope: RemoteScope,
        _step: crate::domain::secret_store::StoreRestoreStep,
    ) -> Result<crate::domain::secret_store::StoreRestored, MmError> {
        Err(no_store())
    }

    /// The host's age secrets, moved into the managed store `provider`.
    async fn store_migrate(
        &self,
        _scope: RemoteScope,
        _provider: String,
    ) -> Result<crate::domain::secret_store::StoreMigrated, MmError> {
        Err(no_store())
    }

    /// Ends the connection this transport keeps open between requests, if
    /// it keeps one. Called after access on the host changed, so nothing
    /// authenticated before the change is used after it.
    fn close_kept_connection(&self) {}

    /// Carries one accepted local TCP connection to `service`'s `port` until
    /// either side closes it.
    async fn forward(
        &self,
        scope: RemoteScope,
        service: String,
        port: u16,
        local: tokio::net::TcpStream,
    ) -> Result<crate::domain::forward::ForwardTotals, MmError>;
}
