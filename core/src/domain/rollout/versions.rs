//! Which rollout steps a node's `mmd` knows. A step a node does not know
//! would be refused whole, so the client only plans the newer steps when
//! every node of the plan says it knows them (`NodeFacts::rollout_steps`).

/// The rollout steps introduced for pre-pulling and single-batch shared
/// waves, as a node lists them (`0.1.3` and later).
pub const NEWER_ROLLOUT_STEPS: [&str; 2] = ["pull", "stacks"];

/// The capability a node lists when its `check_waves` also accepts
/// multi-batch shared waves (`0.1.7` and later).
pub const BATCHED_WAVES_STEP: &str = "batched_waves";

/// The capability a node lists when it accepts `RolloutStep::PullStacks`
/// and per-layer `ClusterRollout::pull_layers` (`0.1.8` and later).
pub const PULL_STACKS_STEP: &str = "pull_stacks";

/// The capability a node lists when its gate allows independent stack steps
/// of the same running rollout to execute concurrently (`0.2.0` and later).
pub const CONCURRENT_STACKS_STEP: &str = "concurrent_stacks";

/// Every rollout capability this `mmd` release lists in
/// `NodeFacts::rollout_steps`.
pub const DAEMON_ROLLOUT_STEPS: [&str; 5] = [
    "pull",
    "stacks",
    BATCHED_WAVES_STEP,
    PULL_STACKS_STEP,
    CONCURRENT_STACKS_STEP,
];

/// Whether a node that lists `steps` knows every newer step (`pull` and
/// `stacks`).
#[must_use]
pub fn knows_newer_steps(steps: &[String]) -> bool {
    NEWER_ROLLOUT_STEPS
        .iter()
        .all(|wanted| steps.iter().any(|step| step == wanted))
}

/// Whether a node that lists `steps` also accepts multi-batch shared waves.
#[must_use]
pub fn knows_batched_waves(steps: &[String]) -> bool {
    knows_newer_steps(steps) && steps.iter().any(|step| step == BATCHED_WAVES_STEP)
}

/// Whether a node that lists `steps` also accepts pulling a subset of its
/// stacks per `after:` dependency layer (`RolloutStep::PullStacks`).
#[must_use]
pub fn knows_pull_stacks(steps: &[String]) -> bool {
    knows_newer_steps(steps) && steps.iter().any(|step| step == PULL_STACKS_STEP)
}

/// Whether a node that lists `steps` also accepts concurrent independent
/// stack steps within the same running rollout (`0.2.0` and later).
#[must_use]
pub fn knows_concurrent_stacks(steps: &[String]) -> bool {
    knows_pull_stacks(steps) && steps.iter().any(|step| step == CONCURRENT_STACKS_STEP)
}

/// What a node says about its rollout steps, as the client plans with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSteps {
    pub node: String,
    /// Its `mmd`'s release, for the plan to name; empty when unknown.
    pub daemon_version: String,
    /// The steps beyond the first ones it lists; empty for an `mmd` that
    /// lists none or did not answer.
    pub steps: Vec<String>,
}
