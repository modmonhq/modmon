//! Dynamic DAG scheduler for cluster rollouts (`ClusterRollout::concurrent_stages`).
//!
//! Each stage runs as soon as every stack in its `after:` dependency set has
//! completed and resolved across all nodes. Independent stages — including
//! stacks with `before-deploy` jobs, `ahead` services, `start-first` updates,
//! or multi-batch rollouts — execute simultaneously across the cluster, while
//! each node's `mmd` bounds per-node concurrency (`STACKS_AT_ONCE`) and
//! serializes steps for the same stack.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::sync::Mutex;

use futures_util::future::join_all;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use tokio::sync::OnceCell;

use super::*;

/// Tracks per-node `RolloutStep::Begin` across concurrent stages so every
/// node begins at most once, in parallel across nodes, and nodes never
/// reached by any launched stage remain untouched.
pub(super) struct BeginTracker {
    cells: Vec<OnceCell<Result<(), String>>>,
    begun: Mutex<Vec<usize>>,
}

type StageFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = (usize, Option<Fault>)> + Send + 'a>>;

impl BeginTracker {
    pub(super) fn new(nodes: usize, already_begun: &[usize]) -> Self {
        let cells = (0..nodes)
            .map(|index| {
                let cell = OnceCell::new();
                if already_begun.contains(&index) {
                    let _premarked = cell.set(Ok(()));
                }
                cell
            })
            .collect();
        Self {
            cells,
            begun: Mutex::new(already_begun.to_vec()),
        }
    }

    pub(super) fn into_begun(self) -> Vec<usize> {
        self.begun
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Ensures node `index` has run `RolloutStep::Begin`. Concurrent callers
    /// for the same node coalesce onto one RPC.
    pub(super) async fn ensure_begun(
        &self,
        walk: &Walk<'_>,
        index: usize,
        stack: Option<&str>,
    ) -> Result<(), Box<Fault>> {
        let Some(cell) = self.cells.get(index) else {
            return Err(Box::new(make_fault(
                index,
                stack,
                None,
                "the rollout names a node the plan does not cover".to_owned(),
            )));
        };
        let mut first_error: Option<(String, String)> = None;
        let outcome = cell
            .get_or_init(|| async {
                walk.say(index, ProgressStep::Preparing);
                self.record_begun(index);
                match walk.step(index, RolloutStep::Begin, SETUP_PATIENCE).await {
                    Ok(_) => Ok(()),
                    Err(error) => {
                        let text = format!("while preparing: {error}");
                        first_error = Some((text.clone(), error.code().to_owned()));
                        Err(text)
                    }
                }
            })
            .await;
        match outcome {
            Ok(()) => Ok(()),
            Err(text) => {
                let mut fault = make_fault(index, stack, None, text.clone());
                fault.preparing = true;
                fault.code = first_error.map(|(_, code)| code);
                Err(Box::new(fault))
            }
        }
    }

    fn record_begun(&self, index: usize) {
        let mut guard = self
            .begun
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.contains(&index) {
            guard.push(index);
        }
    }

    pub(super) fn has_begun(&self, index: usize) -> bool {
        self.begun
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&index)
    }
}

fn make_fault(index: usize, stack: Option<&str>, service: Option<String>, text: String) -> Fault {
    Fault {
        index,
        stack: stack.map(str::to_owned),
        service,
        text,
        log: Vec::new(),
        undone: false,
        preparing: false,
        code: None,
    }
}

impl Walk<'_> {
    /// Schedules stages dynamically by `after:` dependencies so unrelated
    /// stacks run simultaneously across all nodes.
    pub(super) async fn walk_dag(&mut self) -> Option<Fault> {
        let tracker = BeginTracker::new(self.nodes.len(), &self.begun);
        let already_pulled = self.initially_pulled_stages();
        let fault = self.drive_dag(&tracker, &already_pulled).await;
        self.begun = tracker.into_begun();
        fault
    }

    fn initially_pulled_stages(&self) -> BTreeSet<usize> {
        if self.rollout.pull_first {
            (0..self.rollout.stages.len()).collect()
        } else {
            self.rollout
                .pull_layers
                .first()
                .map(|layer| layer.iter().copied().collect())
                .unwrap_or_default()
        }
    }

    async fn drive_dag(
        &self,
        tracker: &BeginTracker,
        already_pulled: &BTreeSet<usize>,
    ) -> Option<Fault> {
        let total = self.rollout.stages.len();
        let mut completed = BTreeSet::<String>::new();
        let mut launched = BTreeSet::<usize>::new();
        let mut in_flight = FuturesUnordered::new();

        self.launch_ready_stages(
            tracker,
            already_pulled,
            &completed,
            &mut launched,
            &mut in_flight,
        );
        while let Some((stage_index, outcome)) = in_flight.next().await {
            if let Some(fault) = outcome {
                drop(in_flight);
                return Some(fault);
            }
            if let Some(stage) = self.rollout.stages.get(stage_index) {
                completed.insert(stage.stack.clone());
            }
            if launched.len() < total {
                self.launch_ready_stages(
                    tracker,
                    already_pulled,
                    &completed,
                    &mut launched,
                    &mut in_flight,
                );
            }
        }
        None
    }

    fn launch_ready_stages<'a>(
        &'a self,
        tracker: &'a BeginTracker,
        already_pulled: &'a BTreeSet<usize>,
        completed: &BTreeSet<String>,
        launched: &mut BTreeSet<usize>,
        in_flight: &mut FuturesUnordered<StageFuture<'a>>,
    ) {
        for (index, stage) in self.rollout.stages.iter().enumerate() {
            if launched.contains(&index) {
                continue;
            }
            let ready = self
                .rollout
                .after
                .get(&stage.stack)
                .into_iter()
                .flatten()
                .all(|dep| completed.contains(dep));
            if ready {
                launched.insert(index);
                let needs_pull = !already_pulled.contains(&index);
                in_flight.push(Box::pin(async move {
                    let fault = self.run_dag_stage(tracker, stage, needs_pull).await;
                    (index, fault)
                }));
            }
        }
    }

    async fn run_dag_stage(
        &self,
        tracker: &BeginTracker,
        stage: &RolloutStage,
        needs_pull: bool,
    ) -> Option<Fault> {
        let _phase = crate::app::timing::phase_of("rollout.stage", &stage.stack);
        if needs_pull && let Some(fault) = self.pull_stage(tracker, stage).await {
            return Some(fault);
        }
        if !stage.jobs.is_empty() {
            if let Some(fault) = self.run_stage_ahead(tracker, stage).await {
                return Some(fault);
            }
            if let Some(fault) = self.run_stage_jobs(tracker, stage).await {
                return Some(fault);
            }
        }
        for batch in &stage.batches {
            if let Some(fault) = self.run_stage_batch(tracker, stage, batch).await {
                return Some(fault);
            }
        }
        None
    }

    async fn pull_stage(&self, tracker: &BeginTracker, stage: &RolloutStage) -> Option<Fault> {
        let indices = self.stage_node_indices(stage);
        if indices.is_empty() {
            return None;
        }
        let patience = self.rollout.pull_timeout().saturating_add(SETUP_PATIENCE);
        let results = join_all(indices.iter().map(|&index| {
            let step = RolloutStep::PullStacks {
                stacks: vec![stage.stack.clone()],
            };
            self.step(index, step, patience)
        }))
        .await;
        for (index, result) in indices.into_iter().zip(results) {
            match result {
                Ok(RolloutAnswer::Pulled) => {}
                Ok(_) => {
                    let mut fault = make_fault(
                        index,
                        Some(&stage.stack),
                        None,
                        "the node gave another answer than a pull step's".to_owned(),
                    );
                    fault.preparing = !tracker.has_begun(index);
                    return Some(fault);
                }
                Err(error) => {
                    let mut fault = make_fault(
                        index,
                        Some(&stage.stack),
                        None,
                        format!("while pulling images for '{}': {error}", stage.stack),
                    );
                    fault.preparing = !tracker.has_begun(index);
                    fault.code = Some(error.code().to_owned());
                    return Some(fault);
                }
            }
        }
        None
    }

    fn stage_node_indices(&self, stage: &RolloutStage) -> Vec<usize> {
        let mut indices = Vec::new();
        for name in stage.batches.iter().flatten() {
            if let Some(index) = self
                .nodes
                .iter()
                .position(|node| node.name.as_deref() == Some(name.as_str()))
                && !indices.contains(&index)
            {
                indices.push(index);
            }
        }
        indices
    }

    /// Runs `Ahead` across every node in `stage.ahead` concurrently and waits
    /// once for all returned addresses to resolve everywhere.
    pub(super) async fn run_stage_ahead(
        &self,
        tracker: &BeginTracker,
        stage: &RolloutStage,
    ) -> Option<Fault> {
        if stage.ahead.is_empty() {
            return None;
        }
        let patience = self.stack_patience();
        let indices = stage
            .ahead
            .iter()
            .filter_map(|name| {
                self.nodes
                    .iter()
                    .position(|node| node.name.as_deref() == Some(name.as_str()))
            })
            .collect::<Vec<_>>();
        let results = join_all(indices.iter().map(|&index| async move {
            tracker
                .ensure_begun(self, index, Some(&stage.stack))
                .await?;
            self.say(
                index,
                ProgressStep::Note(format!("{}: what its jobs need", stage.stack)),
            );
            let step = RolloutStep::Ahead {
                stack: stage.stack.clone(),
            };
            self.expect_addresses(index, &stage.stack, step, patience)
                .await
        }))
        .await;
        let mut addresses = Vec::new();
        for result in results {
            match result {
                Ok(found) => addresses.extend(found),
                Err(fault) => return Some(*fault),
            }
        }
        if let Err(problem) = self.resolved_everywhere(&addresses).await {
            let first = indices.first().copied().unwrap_or_default();
            return Some(make_fault(
                first,
                Some(&stage.stack),
                None,
                format!("stack '{}': {problem}", stage.stack),
            ));
        }
        None
    }

    async fn run_stage_jobs(&self, tracker: &BeginTracker, stage: &RolloutStage) -> Option<Fault> {
        for planned in &stage.jobs {
            let Some(index) = self
                .nodes
                .iter()
                .position(|node| node.name.as_deref() == Some(planned.node.as_str()))
            else {
                return Some(make_fault(
                    0,
                    Some(&stage.stack),
                    None,
                    format!(
                        "the rollout runs job '{}' on node '{}', which the plan does not cover",
                        planned.job, planned.node
                    ),
                ));
            };
            if let Err(fault) = tracker.ensure_begun(self, index, Some(&stage.stack)).await {
                return Some(*fault);
            }
            self.say(
                index,
                ProgressStep::Note(format!("{}: job {}", stage.stack, planned.job)),
            );
            let step = RolloutStep::Job {
                stack: stage.stack.clone(),
                job: planned.job.clone(),
            };
            let patience = Duration::from_secs(planned.timeout_seconds)
                + self.rollout.pull_timeout()
                + STACK_OVERHEAD;
            match self.step(index, step, patience).await {
                Ok(RolloutAnswer::JobRan(run)) => {
                    self.say(
                        index,
                        ProgressStep::Note(format!("job {} succeeded (run {})", run.job, run.id)),
                    );
                }
                Ok(RolloutAnswer::JobSkipped) => {
                    self.say(
                        index,
                        ProgressStep::Note(format!("job {} skipped (unchanged)", planned.job)),
                    );
                }
                Ok(RolloutAnswer::Failed(failure)) => {
                    let mut fault =
                        make_fault(index, Some(&stage.stack), None, failure.to_string());
                    fault.log = failure.log;
                    fault.code = failure.code;
                    return Some(fault);
                }
                Ok(_) => {
                    return Some(make_fault(
                        index,
                        Some(&stage.stack),
                        None,
                        "the node gave another answer than a job's".to_owned(),
                    ));
                }
                Err(error) => {
                    let mut fault = make_fault(index, Some(&stage.stack), None, error.to_string());
                    fault.code = Some(error.code().to_owned());
                    return Some(fault);
                }
            }
        }
        None
    }

    /// Rolls one batch of nodes for `stage` in parallel, coalescing
    /// `resolved_everywhere` once after `Start` and once after `Apply`.
    pub(super) async fn run_stage_batch(
        &self,
        tracker: &BeginTracker,
        stage: &RolloutStage,
        batch: &[String],
    ) -> Option<Fault> {
        let indices = batch
            .iter()
            .filter_map(|name| {
                self.nodes
                    .iter()
                    .position(|node| node.name.as_deref() == Some(name.as_str()))
            })
            .collect::<Vec<_>>();
        if indices.is_empty() {
            return None;
        }
        let begun = join_all(
            indices
                .iter()
                .map(|&index| tracker.ensure_begun(self, index, Some(&stage.stack))),
        )
        .await;
        if let Some(fault) = begun.into_iter().find_map(Result::err) {
            return Some(*fault);
        }
        let patience = self.stack_patience();
        if !stage.start_first.is_empty()
            && let Some(fault) = self.run_batch_turn(stage, &indices, true, patience).await
        {
            return Some(fault);
        }
        self.run_batch_turn(stage, &indices, false, patience).await
    }

    async fn run_batch_turn(
        &self,
        stage: &RolloutStage,
        indices: &[usize],
        start_only: bool,
        patience: Duration,
    ) -> Option<Fault> {
        let results = join_all(indices.iter().map(|&index| async move {
            let turn = if start_only {
                RolloutStep::Start {
                    stack: stage.stack.clone(),
                }
            } else {
                self.say(index, ProgressStep::Stack(stage.stack.clone()));
                RolloutStep::Apply {
                    stack: stage.stack.clone(),
                }
            };
            self.expect_addresses(index, &stage.stack, turn, patience)
                .await
        }))
        .await;
        let mut addresses = Vec::new();
        for result in results {
            match result {
                Ok(found) => addresses.extend(found),
                Err(fault) => return Some(*fault),
            }
        }
        if let Err(problem) = self.resolved_everywhere(&addresses).await {
            let first = indices.first().copied().unwrap_or_default();
            return Some(make_fault(
                first,
                Some(&stage.stack),
                None,
                format!("stack '{}': {problem}", stage.stack),
            ));
        }
        if !start_only {
            for &index in indices {
                self.say(index, ProgressStep::Healthy(stage.stack.clone()));
            }
        }
        None
    }

    async fn expect_addresses(
        &self,
        index: usize,
        stack: &str,
        turn: RolloutStep,
        patience: Duration,
    ) -> Result<Vec<Ipv4Addr>, Box<Fault>> {
        let label = match &turn {
            RolloutStep::Start { .. } => ProgressStep::Note(format!("{stack}: start-first")),
            RolloutStep::Ahead { .. } => ProgressStep::Note(format!("{stack}: what its jobs need")),
            _ => ProgressStep::Stack(stack.to_owned()),
        };
        match self.step(index, turn, patience).await {
            Ok(next @ RolloutAnswer::Started { .. }) => {
                Ok(self.started_next(index, stack.to_owned(), next))
            }
            Ok(RolloutAnswer::Applied { addresses }) => Ok(addresses),
            Ok(RolloutAnswer::Failed(failure)) => {
                let mut fault = make_fault(
                    index,
                    Some(stack),
                    failure.service.clone(),
                    failure.to_string(),
                );
                fault.log = failure.log;
                fault.code = failure.code;
                Err(Box::new(fault))
            }
            Ok(_) => Err(Box::new(make_fault(
                index,
                Some(stack),
                None,
                "the node gave another answer than a stack step's".to_owned(),
            ))),
            Err(error) => {
                let text = if matches!(error, MmError::Timeout { .. }) {
                    error.to_string()
                } else {
                    format!("during {label}: {error}")
                };
                let mut fault = make_fault(index, Some(stack), None, text);
                fault.code = Some(error.code().to_owned());
                Err(Box::new(fault))
            }
        }
    }
}
