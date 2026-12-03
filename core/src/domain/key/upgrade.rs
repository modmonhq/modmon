//! `mm key upgrade`: one review that brings this device's keys to the
//! newest type every host of the project takes, and rotates keys past
//! their age, through the staged rotation, so the device never loses a
//! key that works.

use serde::Serialize;

use super::{
    KeyAlgorithm, KeyChange, KeyChangePlan, KeyChangeStep, KeyProtection, KeyStanding, KeyStatus,
    KeyVaultKind, ManagedKeyKind,
};

/// One host of one of the project's remote environments, as it answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct KeyHost {
    pub environment: String,
    pub target: String,
    /// The node's name on a cluster target; the target's name otherwise.
    pub node: String,
    pub cluster: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmd_version: Option<String>,
    /// `major.minor` of the host's OpenSSH, from an `mmd` that reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openssh: Option<String>,
    /// The fingerprint of the device key the host saw this device sign in
    /// with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_in_with: Option<String>,
    /// Why the host did not answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// The command that upgrades the host, when it cannot take the newest
    /// key type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl KeyHost {
    fn label(&self) -> String {
        if self.cluster {
            format!("node '{}' of environment '{}'", self.node, self.environment)
        } else {
            format!("the host of environment '{}'", self.environment)
        }
    }

    /// Why the host cannot take keys of `algorithm` yet, when it cannot.
    #[must_use]
    pub fn gap(&self, algorithm: KeyAlgorithm) -> Option<String> {
        if !algorithm.needs_version_check() {
            return None;
        }
        let label = self.label();
        if let Some(problem) = &self.problem {
            return Some(format!("{label} did not answer: {problem}"));
        }
        let since = algorithm.mmd_since();
        match self.mmd_version.as_deref() {
            Some(version) if crate::domain::update_steps::host_is_older(version, since) => {
                return Some(format!(
                    "{label} runs mmd {version}, which refuses {algorithm} keys in the users file; it needs mmd {since} or newer"
                ));
            }
            None => {
                return Some(format!(
                    "{label} did not say which mmd it runs; {algorithm} keys need mmd {since} or newer"
                ));
            }
            Some(_) => {}
        }
        let openssh = self.openssh.as_deref().and_then(|version| {
            let (major, minor) = version.split_once('.')?;
            Some((major.parse().ok()?, minor.parse().ok()?))
        });
        algorithm.openssh_gap(&label, openssh)
    }
}

/// The hosts of the project `mm key upgrade` runs in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub struct KeyReach {
    /// Whether it runs in a project at all.
    pub in_project: bool,
    pub hosts: Vec<KeyHost>,
    /// The fingerprints the project's users file lists.
    #[serde(skip)]
    pub listed: Vec<String>,
    /// Environments whose hosts could not be listed, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

impl KeyReach {
    /// Why the project's hosts cannot all take `algorithm` yet.
    #[must_use]
    pub fn gaps(&self, algorithm: KeyAlgorithm) -> Vec<String> {
        if !algorithm.needs_version_check() {
            return Vec::new();
        }
        let mut gaps = self.problems.clone();
        gaps.extend(self.hosts.iter().filter_map(|host| {
            host.gap(algorithm).map(|gap| match &host.fix {
                Some(fix) => format!("{gap}. Upgrade it with `{fix}`"),
                None => gap,
            })
        }));
        gaps
    }
}

/// What the upgrade does with one key, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct KeyUpgradeItem {
    pub kind: ManagedKeyKind,
    pub fingerprint: String,
    pub algorithm: KeyAlgorithm,
    pub generation: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_days: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<KeyChange>,
    pub says: String,
}

/// The review `mm key upgrade` prints. Applying it needs `plan_hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct KeyUpgradePlan {
    pub newest: KeyAlgorithm,
    /// The type keys move to now: the newest, or the fallback while this
    /// device or a host cannot take the newest.
    pub target: KeyAlgorithm,
    /// Why the target is not the newest type.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_back: Vec<String>,
    pub hosts: Vec<KeyHost>,
    pub keys: Vec<KeyUpgradeItem>,
    #[serde(flatten)]
    pub change: KeyChangePlan,
    /// What to run once the plan is applied.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<String>,
}

/// What the plan is made from.
pub struct KeyUpgradeInputs<'a> {
    pub keys: &'a [KeyStatus],
    /// Why this device cannot make keys of the newest type.
    pub local_gap: Option<String>,
    pub reach: &'a KeyReach,
    /// The vault a new key's passphrase goes to; none where mm cannot
    /// protect a key.
    pub vault: Option<KeyVaultKind>,
}

pub const NOT_IN_PROJECT: &str = "mm checks the hosts of the project it runs in before it moves a key to a new type; run `mm key upgrade` in a project";

#[must_use]
pub fn plan_upgrade(inputs: &KeyUpgradeInputs<'_>) -> KeyUpgradePlan {
    let newest = KeyAlgorithm::NEWEST;
    let mut held_back = Vec::new();
    if let Some(gap) = &inputs.local_gap {
        held_back.push(gap.clone());
    } else if !inputs.reach.in_project {
        held_back.push(NOT_IN_PROJECT.to_owned());
    } else {
        held_back.extend(inputs.reach.gaps(newest));
    }
    let target = if held_back.is_empty() {
        newest
    } else {
        KeyAlgorithm::FALLBACK
    };
    let mut steps = Vec::new();
    let mut items = Vec::new();
    for status in inputs.keys {
        let (step, says) = key_decision(status, target, inputs);
        items.push(KeyUpgradeItem {
            kind: status.key.kind,
            fingerprint: status.key.fingerprint.clone(),
            algorithm: status.key.algorithm,
            generation: status.key.generation,
            age_days: status.age_days,
            change: step.as_ref().map(|step| step.change),
            says,
        });
        steps.extend(step);
    }
    let next = next_commands(&steps);
    KeyUpgradePlan {
        newest,
        target,
        held_back,
        hosts: inputs.reach.hosts.clone(),
        keys: items,
        change: KeyChangePlan::new(steps),
        next,
    }
}

fn key_decision(
    status: &KeyStatus,
    target: KeyAlgorithm,
    inputs: &KeyUpgradeInputs<'_>,
) -> (Option<KeyChangeStep>, String) {
    let key = &status.key;
    let flag = key.kind.flag();
    if let Some(next) = &status.next {
        return finish_decision(status, next, inputs);
    }
    if key.algorithm.is_security_key() {
        let rotate = matches!(status.standing, KeyStanding::Expired | KeyStanding::Aging);
        return (
            None,
            format!(
                "a security key stays {}: there is no post-quantum security key type yet{}",
                key.algorithm,
                if rotate {
                    format!(". It is past its age: `mm key rotate{flag}` replaces it")
                } else {
                    String::new()
                }
            ),
        );
    }
    if matches!(key.protection, KeyProtection::PassphraseMissing { .. }) {
        return (
            None,
            format!(
                "its passphrase is missing, so it cannot be offered beside a new key: `mm key rotate{flag}` replaces it at once"
            ),
        );
    }
    let moves = key.algorithm == KeyAlgorithm::FALLBACK && target != key.algorithm;
    let aged = matches!(status.standing, KeyStanding::Expired | KeyStanding::Aging);
    if !moves && !aged {
        let says = if key.algorithm == target || target == KeyAlgorithm::NEWEST {
            "nothing to do: it is current".to_owned()
        } else {
            format!(
                "stays {} until everything listed under held back takes {}",
                key.algorithm,
                KeyAlgorithm::NEWEST
            )
        };
        return (None, says);
    }
    let says = if moves {
        format!(
            "a new {target} key is made beside it, generation {}",
            key.generation + 1
        )
    } else {
        format!(
            "it is {} days old: a new {} key is made beside it, generation {}",
            status.age_days.unwrap_or_default(),
            key.algorithm,
            key.generation + 1
        )
    };
    (
        Some(KeyChangeStep {
            kind: key.kind,
            fingerprint: key.fingerprint.clone(),
            change: KeyChange::Stage,
            algorithm: moves.then_some(target),
            vault: inputs.vault,
            keeps_access: true,
        }),
        says,
    )
}

/// A rotation in progress is finished once the hosts take the new key:
/// the device key when every host saw the device sign in with it, the
/// agent key when the users file lists it and every host takes its type.
fn finish_decision(
    status: &KeyStatus,
    next: &super::ManagedKey,
    inputs: &KeyUpgradeInputs<'_>,
) -> (Option<KeyChangeStep>, String) {
    let reach = inputs.reach;
    let flag = status.key.kind.flag();
    let waiting = |what: String| {
        (
            None,
            format!(
                "the new key {} waits beside it: {what}. Run `mm team join{flag}`, commit and merge the users file, run `mm team sync`, then `mm key upgrade` again",
                next.fingerprint
            ),
        )
    };
    if !reach.in_project {
        return (
            None,
            format!(
                "the new key {} waits beside it. Run `mm key upgrade` in the project whose hosts it reaches: it finishes the rotation once they take the new key",
                next.fingerprint
            ),
        );
    }
    if !reach.listed.contains(&next.fingerprint) {
        return waiting("the users file here does not list it yet".to_owned());
    }
    let gaps = reach.gaps(next.algorithm);
    if !gaps.is_empty() {
        return waiting(gaps.join("; "));
    }
    if status.key.kind == ManagedKeyKind::Device {
        let behind = reach
            .hosts
            .iter()
            .filter(|host| host.signed_in_with.as_deref() != Some(next.fingerprint.as_str()))
            .map(|host| match &host.problem {
                Some(problem) => format!("{} did not answer: {problem}", host.label()),
                None => format!(
                    "{} still signs this device in with the old key",
                    host.label()
                ),
            })
            .collect::<Vec<_>>();
        if !behind.is_empty() {
            return waiting(behind.join("; "));
        }
    }
    (
        Some(KeyChangeStep {
            kind: status.key.kind,
            fingerprint: next.fingerprint.clone(),
            change: KeyChange::Finish,
            algorithm: None,
            vault: None,
            keeps_access: true,
        }),
        format!(
            "every host here takes the new key {}: it replaces the old one, which is deleted with its passphrase",
            next.fingerprint
        ),
    )
}

fn next_commands(steps: &[KeyChangeStep]) -> Vec<String> {
    let staged = steps
        .iter()
        .filter(|step| step.change == KeyChange::Stage)
        .map(|step| format!("mm team join{}", step.kind.flag()))
        .collect::<Vec<_>>();
    if staged.is_empty() {
        return Vec::new();
    }
    let mut next = staged;
    next.push("commit and merge the users file".to_owned());
    next.push("mm team sync".to_owned());
    next.push("mm key upgrade".to_owned());
    next
}
