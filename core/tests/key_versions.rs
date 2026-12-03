//! Key types, versions and age: the hybrid `ssh-mldsa44-ed25519` type, the
//! host's key policy, and `mm key upgrade` moving a device to the new type
//! through the staged rotation without a moment with no working key.
//!
//! OpenSSH 10.6 is not in the test image, so the hybrid keys here come from
//! a stand-in `ssh-keygen` that writes key files in OpenSSH's format, and a
//! stand-in `ssh` that reports 10.6. Every key is a throwaway in a
//! temporary directory.

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use mm::adapters::keys::{FileKeyVault, NoKeychain, OpenSshKeyFiles};
use mm::app::ports::{KeptConnections, KeyReachSource};
use mm::app::{KeyService, KeyServiceDependencies, KeyUpgradeService, VaultPreference};
use mm::domain::access::AccessPolicy;
use mm::domain::host_policy::{
    ACCESS_RECORD_SCHEMA_VERSION, AccessLevel, BreakGlassKey, EnrolledProject, EnvironmentAccess,
    EnvironmentAccessRecord, HOST_POLICY_SCHEMA_VERSION, HostKeyPolicy, HostPolicy, ReconciledKey,
    ReconciledUser, effective_policy, parse_public_key,
};
use mm::domain::key::{
    DAY_MS, KeyAgePolicy, KeyAlgorithm, KeyChange, KeyHost, KeyReach, KeyStanding, KeyStatus,
    ManagedKey, ManagedKeyKind,
};
use mm::domain::workspace::ProjectId;

mod temp_dirs;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const HYBRID: &str = "ssh-mldsa44-ed25519";
const ALICE: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFkPDuJzgp2r/scZMqe+noBIAdbQcrLlOG3w6WBNqR+w alice@laptop";
const BOB: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJZYcbK/sLQnEppB74bVUmUQnMUahuREnHUmhtFYGcf7 bob@desk";

fn field(bytes: &[u8]) -> Vec<u8> {
    let mut field = u32::try_from(bytes.len())
        .unwrap_or(u32::MAX)
        .to_be_bytes()
        .to_vec();
    field.extend_from_slice(bytes);
    field
}

/// A public key blob of the hybrid type: the type name, then the ML-DSA-44
/// key (1312 bytes) followed by the Ed25519 key (32 bytes).
fn hybrid_blob(seed: u8, length: usize) -> Vec<u8> {
    [field(HYBRID.as_bytes()), field(&vec![seed; length])].concat()
}

fn hybrid_line(seed: u8) -> String {
    format!(
        "{HYBRID} {}",
        base64::engine::general_purpose::STANDARD.encode(hybrid_blob(seed, 1344))
    )
}

/// An encrypted OpenSSH private key file of the hybrid type, as far as mm
/// reads one: its clear header and public half.
fn hybrid_private_key(seed: u8) -> String {
    let body = [
        b"openssh-key-v1\0".to_vec(),
        field(b"aes256-ctr"),
        field(b"bcrypt"),
        field(&[0; 24]),
        1_u32.to_be_bytes().to_vec(),
        field(&hybrid_blob(seed, 1344)),
        field(&[0x5a; 96]),
    ]
    .concat();
    let encoded = base64::engine::general_purpose::STANDARD.encode(body);
    let lines = encoded
        .as_bytes()
        .chunks(70)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{}\n{lines}\n{}\n",
        concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----"),
        concat!("-----END OPENSSH ", "PRIVATE KEY-----")
    )
}

fn script(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

/// A stand-in `ssh-keygen` that hands out the hybrid keys under `keys` one
/// after the other, and an `ssh` that says it is OpenSSH 10.6.
fn openssh_10_6(root: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let keys = root.join("templates");
    std::fs::create_dir_all(&keys)?;
    for seed in 1..=3_u8 {
        std::fs::write(keys.join(format!("k{seed}")), hybrid_private_key(seed))?;
        std::fs::write(keys.join(format!("k{seed}.pub")), hybrid_line(seed))?;
    }
    let keygen = root.join("ssh-keygen");
    script(
        &keygen,
        &format!(
            r#"#!/bin/sh
dir='{}'
out=""; comment=""
while [ $# -gt 0 ]; do
  case "$1" in
    -f) out=$2; shift ;;
    -C) comment=$2; shift ;;
    -t) printf '%s\n' "$2" >> "$dir/types"; shift ;;
  esac
  shift
done
n=$(cat "$dir/count" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "$dir/count"
cp "$dir/k$n" "$out"; chmod 600 "$out"
printf '%s %s\n' "$(cat "$dir/k$n.pub")" "$comment" > "$out.pub"
"#,
            keys.display()
        ),
    )?;
    let ssh = root.join("ssh");
    script(
        &ssh,
        "#!/bin/sh\necho 'OpenSSH_10.6p1 Debian-1, OpenSSL 3.5.4 30 Sep 2025' >&2\n",
    )?;
    Ok((keygen, ssh))
}

struct NoConnections;

impl KeptConnections for NoConnections {
    fn close_all(&self) {}
}

fn service(home: &Path, programs: Option<(PathBuf, PathBuf)>) -> Arc<KeyService> {
    let run = home.join("run");
    let files = match programs {
        Some((keygen, ssh)) => OpenSshKeyFiles::with_programs(run, keygen, ssh),
        None => OpenSshKeyFiles::new(run),
    };
    Arc::new(KeyService::new(KeyServiceDependencies {
        files: Arc::new(files),
        keychain: Arc::new(NoKeychain),
        file_vault: Arc::new(FileKeyVault),
        connections: Arc::new(NoConnections),
        directory: home.join("identities/ssh"),
        preference: VaultPreference::File,
        owner: "op@laptop".to_owned(),
    }))
}

struct FixedReach(Mutex<KeyReach>);

#[async_trait::async_trait]
impl KeyReachSource for FixedReach {
    async fn reach(&self) -> KeyReach {
        self.0.lock().map(|reach| reach.clone()).unwrap_or_default()
    }
}

fn host(mmd: &str, openssh: Option<&str>, signed_in_with: &str) -> KeyHost {
    KeyHost {
        environment: "production".to_owned(),
        target: "production".to_owned(),
        node: "app-1".to_owned(),
        cluster: true,
        mmd_version: Some(mmd.to_owned()),
        openssh: openssh.map(str::to_owned),
        signed_in_with: Some(signed_in_with.to_owned()),
        problem: None,
        fix: Some("mm --environment production target setup plan --upgrade".to_owned()),
    }
}

fn in_project(hosts: Vec<KeyHost>, listed: &[&str]) -> KeyReach {
    KeyReach {
        in_project: true,
        hosts,
        listed: listed
            .iter()
            .map(|&fingerprint| fingerprint.to_owned())
            .collect(),
        problems: Vec::new(),
    }
}

fn set_reach(reach: &FixedReach, value: KeyReach) {
    if let Ok(mut held) = reach.0.lock() {
        *held = value;
    }
}

// ---- the type itself -------------------------------------------------------

#[test]
fn the_hybrid_type_is_one_definition_and_its_public_key_is_checked() -> TestResult {
    assert_eq!(KeyAlgorithm::NEWEST.ssh_name(), HYBRID);
    assert_eq!(KeyAlgorithm::NEWEST.keygen_type(), "mldsa44-ed25519");
    assert_eq!(KeyAlgorithm::NEWEST.openssh_since(), (10, 6));
    assert_eq!(
        HYBRID.parse::<KeyAlgorithm>(),
        Ok(KeyAlgorithm::MlDsa44Ed25519)
    );
    assert!("ssh-rsa".parse::<KeyAlgorithm>().is_err());
    assert_eq!(
        ManagedKeyKind::Device.file_name(KeyAlgorithm::NEWEST),
        "id_mldsa44_ed25519"
    );
    assert_eq!(
        ManagedKeyKind::Agent.file_names(),
        ["agent_mldsa44_ed25519", "agent_ed25519"]
    );

    let parsed = parse_public_key(&format!("{} mm:op@laptop", hybrid_line(9)))?;
    assert_eq!(parsed.algorithm, HYBRID);
    assert!(parsed.fingerprint.starts_with("SHA256:"));
    let short = format!(
        "{HYBRID} {}",
        base64::engine::general_purpose::STANDARD.encode(hybrid_blob(9, 32))
    );
    assert!(
        parse_public_key(&short)
            .is_err_and(|message| message.contains("not a ssh-mldsa44-ed25519 key")),
        "a hybrid key of the wrong length is refused"
    );

    let gap = KeyAlgorithm::NEWEST.openssh_gap("this device", Some((9, 2)));
    assert!(
        gap.as_deref()
            .is_some_and(|gap| gap.contains("OpenSSH 9.2") && gap.contains("10.6")),
        "{gap:?}"
    );
    assert_eq!(KeyAlgorithm::NEWEST.openssh_gap("x", Some((10, 6))), None);
    Ok(())
}

fn managed(algorithm: KeyAlgorithm, created_days_ago: Option<i64>, now: i64) -> ManagedKey {
    ManagedKey {
        kind: ManagedKeyKind::Device,
        path: PathBuf::from("/srv/mm-home/identities/ssh/id_ed25519"),
        public_key: ALICE.to_owned(),
        fingerprint: "SHA256:alice".to_owned(),
        protection: mm::domain::key::KeyProtection::Passphrase {
            vault: mm::domain::key::KeyVaultKind::Keychain,
        },
        algorithm,
        generation: 3,
        created_unix_ms: created_days_ago.map(|days| now - days * DAY_MS),
    }
}

#[test]
fn a_key_is_due_by_age_first_and_by_type_after() {
    let now = 1_800_000_000_000;
    let policy = KeyAgePolicy::DEFAULT;
    let standing = |algorithm, days, makes| {
        let status = KeyStatus::new(managed(algorithm, days, now), None, (makes, policy), now);
        (status.standing, status.diagnostic().map(|found| found.code))
    };
    let (newest, fallback) = (KeyAlgorithm::NEWEST, KeyAlgorithm::FALLBACK);
    assert_eq!(
        standing(fallback, Some(800), newest),
        (KeyStanding::Expired, Some("MM_KEY_EXPIRED".to_owned()))
    );
    assert_eq!(
        standing(newest, Some(400), newest),
        (KeyStanding::Aging, Some("MM_KEY_AGING".to_owned()))
    );
    assert_eq!(
        standing(fallback, Some(10), newest),
        (KeyStanding::OlderType, Some("MM_KEY_OLDER_TYPE".to_owned()))
    );
    assert_eq!(
        standing(fallback, Some(10), fallback),
        (KeyStanding::Current, None)
    );
    assert_eq!(standing(newest, None, newest), (KeyStanding::Current, None));
}

// ---- the host's policy -----------------------------------------------------

fn project() -> ProjectId {
    ProjectId(uuid::Uuid::from_u128(7))
}

fn host_policy(keys: Option<HostKeyPolicy>) -> HostPolicy {
    HostPolicy {
        schema_version: HOST_POLICY_SCHEMA_VERSION,
        break_glass: vec![BreakGlassKey {
            name: "ops".to_owned(),
            key: BOB.to_owned(),
        }],
        projects: BTreeMap::from([(
            project(),
            EnrolledProject {
                name: "shop".to_owned(),
                origin: "/srv/git/shop.git".to_owned(),
                origin_host_key: None,
                delivery: Default::default(),
                environments: BTreeSet::from(["production".to_owned()]),
                initial_deploy_from: BTreeMap::new(),
                ceiling: BTreeMap::new(),
                allow: Vec::new(),
            },
        )]),
        runtimes: BTreeSet::new(),
        exposed_runtime: None,
        metrics: None,
        keep_commits: None,
        keys,
    }
}

fn record(keys: &[(&str, Option<i64>)]) -> Result<EnvironmentAccessRecord, String> {
    let keys = keys
        .iter()
        .map(|(line, first_seen)| {
            let parsed = parse_public_key(line)?;
            Ok(ReconciledKey {
                public_key: parsed.openssh(),
                fingerprint: parsed.fingerprint,
                expires_at_unix_ms: None,
                first_seen_unix_ms: *first_seen,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(EnvironmentAccessRecord {
        schema_version: ACCESS_RECORD_SCHEMA_VERSION,
        project_id: project(),
        environment: "production".to_owned(),
        commit: "0".repeat(40),
        users: BTreeMap::from([(
            "alice".to_owned(),
            ReconciledUser {
                machine: false,
                keys,
                access: EnvironmentAccess::level(AccessLevel::Deploy),
                agent: None,
            },
        )]),
        deploy_from: None,
        reconciled_at_unix_ms: 1,
        reconciled_by: "test".to_owned(),
    })
}

fn authorized(policy: &AccessPolicy, now: i64) -> Vec<String> {
    policy
        .authorized_keys(now)
        .into_keys()
        .map(|line| {
            line.split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

#[test]
fn a_host_refuses_a_key_type_and_keys_past_their_age_but_never_break_glass() -> TestResult {
    let hybrid = format!("{} mm:alice@laptop", hybrid_line(4));
    let day = |days: i64| days * DAY_MS;
    let now = day(20_000);
    let record = record(&[(ALICE, Some(now - day(731))), (&hybrid, Some(now - day(3)))])?;

    let lenient = effective_policy(&host_policy(None), std::slice::from_ref(&record), &[], 1);
    let mut seen = authorized(&lenient, now);
    seen.sort();
    assert_eq!(
        seen,
        ["ssh-ed25519", HYBRID],
        "break-glass and the young key"
    );
    assert!(
        lenient.authorized_keys(now - day(2)).len() == 3,
        "the old key worked until it was 730 days old"
    );

    let strict = HostKeyPolicy {
        refuse_after_days: Some(10_000),
        refuse_algorithms: BTreeSet::from(["ssh-ed25519".to_owned()]),
    };
    let policy = host_policy(Some(strict.clone()));
    assert_eq!(
        policy.validate(),
        Err("break-glass key 'ops' is ssh-ed25519, which keys.refuse-algorithms refuses; replace it with a key of a type this host takes, so the host can always be recovered".to_owned())
    );
    let mut recoverable = host_policy(Some(strict));
    recoverable.break_glass[0].key = hybrid_line(5);
    recoverable.validate()?;
    let refused = effective_policy(&recoverable, std::slice::from_ref(&record), &[], 1);
    assert_eq!(authorized(&refused, now), [HYBRID, HYBRID]);

    let mut unknown = host_policy(Some(HostKeyPolicy {
        refuse_after_days: None,
        refuse_algorithms: BTreeSet::from(["ssh-rsa".to_owned()]),
    }));
    assert!(
        unknown
            .validate()
            .is_err_and(|message| message.contains("'ssh-rsa'"))
    );
    unknown.keys = Some(HostKeyPolicy {
        refuse_after_days: Some(0),
        refuse_algorithms: BTreeSet::new(),
    });
    assert!(unknown.validate().is_err());
    Ok(())
}

#[test]
fn a_host_dates_each_key_from_when_it_first_saw_it() -> TestResult {
    let previous = record(&[(ALICE, Some(100))])?;
    let mut next = record(&[(ALICE, None), (BOB, None)])?;
    next.first_seen_since(Some(&previous), Some(5_000));
    let seen = next.users["alice"]
        .keys
        .iter()
        .map(|key| key.first_seen_unix_ms)
        .collect::<Vec<_>>();
    let alice = parse_public_key(ALICE)?.fingerprint;
    let first = next.users["alice"]
        .keys
        .iter()
        .find(|key| key.fingerprint == alice)
        .and_then(|key| key.first_seen_unix_ms);
    assert_eq!(first, Some(100), "{seen:?}");
    assert!(seen.contains(&Some(5_000)), "{seen:?}");

    let change = mm::domain::users::AccessChange::between(Some(&previous), next.clone());
    let mut later = next;
    later.first_seen_since(None, Some(9_999));
    let replanned = mm::domain::users::AccessChange::between(Some(&previous), later);
    assert_eq!(change.canonical_hash()?, replanned.canonical_hash()?);
    Ok(())
}

// ---- mm key upgrade --------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn an_upgrade_stages_the_hybrid_key_and_finishes_once_every_host_signs_it_in() -> TestResult {
    let home = temp_dirs::tempdir()?;
    let programs = openssh_10_6(&home.path().join("bin"))?;
    let keys = service(home.path(), Some(programs.clone()));
    let first = service(home.path(), None).create_as(
        ManagedKeyKind::Device,
        false,
        Some(KeyAlgorithm::Ed25519),
    )?;
    assert_eq!(first.key.algorithm, KeyAlgorithm::Ed25519);
    assert_eq!(first.key.generation, 1);
    assert!(first.key.path.ends_with("id_ed25519"));
    let old = first.key.fingerprint.clone();

    let reach = Arc::new(FixedReach(Mutex::new(in_project(
        vec![host("0.1.4", None, &old)],
        &[&old],
    ))));
    let upgrade = KeyUpgradeService::new(keys.clone(), reach.clone());

    let held = upgrade.plan().await?;
    assert_eq!(held.target, KeyAlgorithm::FALLBACK);
    assert!(
        held.held_back.iter().any(|why| why.contains("mmd 0.1.4")
            && why.contains("0.2.0")
            && why.contains("target setup plan --upgrade")),
        "{:?}",
        held.held_back
    );
    assert!(held.change.steps.is_empty());

    set_reach(
        &reach,
        in_project(vec![host("0.2.0", Some("9.2"), &old)], &[&old]),
    );
    let held = upgrade.plan().await?;
    assert!(
        held.held_back.iter().any(|why| why.contains("OpenSSH 9.2")),
        "{:?}",
        held.held_back
    );

    set_reach(
        &reach,
        in_project(vec![host("0.2.0", Some("10.6"), &old)], &[&old]),
    );
    let plan = upgrade.plan().await?;
    assert_eq!(plan.target, KeyAlgorithm::NEWEST);
    assert_eq!(plan.change.steps.len(), 1);
    assert_eq!(plan.change.steps[0].change, KeyChange::Stage);
    assert_eq!(plan.change.steps[0].algorithm, Some(KeyAlgorithm::NEWEST));
    assert!(plan.next.iter().any(|step| step == "mm team join"));
    assert!(upgrade.apply("not the hash").await.is_err());
    let staged = upgrade.apply(&plan.change.plan_hash).await?;
    let next = &staged.keys[0].key;
    assert_eq!(next.algorithm, KeyAlgorithm::NEWEST);
    assert_eq!(next.generation, 2);
    assert!(next.path.ends_with("id_ed25519.next"));
    assert_eq!(keys.path(ManagedKeyKind::Device), first.key.path);
    let unlock = keys.unlock(ManagedKeyKind::Device);
    unlock.passphrase(&first.key.path)?;
    unlock.passphrase(&next.path)?;

    let waiting = upgrade.plan().await?;
    assert!(waiting.change.steps.is_empty());
    assert!(
        waiting.keys[0].says.contains("does not list it yet"),
        "{}",
        waiting.keys[0].says
    );
    set_reach(
        &reach,
        in_project(
            vec![host("0.2.0", Some("10.6"), &old)],
            &[&next.fingerprint],
        ),
    );
    let waiting = upgrade.plan().await?;
    assert!(
        waiting.keys[0]
            .says
            .contains("still signs this device in with the old key"),
        "{}",
        waiting.keys[0].says
    );

    set_reach(
        &reach,
        in_project(
            vec![host("0.2.0", Some("10.6"), &next.fingerprint)],
            &[&next.fingerprint],
        ),
    );
    let finish = upgrade.plan().await?;
    assert_eq!(finish.change.steps.len(), 1);
    assert_eq!(finish.change.steps[0].change, KeyChange::Finish);
    let finished = upgrade.apply(&finish.change.plan_hash).await?;
    assert!(finished.next.is_empty());
    let current = keys.key(ManagedKeyKind::Device)?.ok_or("no key")?;
    assert!(current.path.ends_with("id_mldsa44_ed25519"));
    assert_eq!(current.fingerprint, next.fingerprint);
    assert_eq!(current.generation, 2);
    assert!(!first.key.path.exists(), "the old key is deleted");
    assert!(keys.next_key(ManagedKeyKind::Device)?.is_none());
    unlock.passphrase(&current.path)?;
    let passphrases = std::fs::read_to_string(
        home.path()
            .join("identities/ssh/id_mldsa44_ed25519.passphrase"),
    )?;
    assert_eq!(passphrases.lines().count(), 1);
    assert!(
        !home
            .path()
            .join("identities/ssh/id_ed25519.passphrase")
            .exists()
            || std::fs::read_to_string(home.path().join("identities/ssh/id_ed25519.passphrase"))?
                .trim()
                .is_empty()
    );

    let done = upgrade.plan().await?;
    assert!(done.change.steps.is_empty());
    assert_eq!(done.keys[0].says, "nothing to do: it is current");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_key_past_its_age_is_rotated_on_its_own_type_where_the_new_one_cannot_be_used()
-> TestResult {
    let home = temp_dirs::tempdir()?;
    let keys = service(home.path(), None);
    let made = keys.create(ManagedKeyKind::Device, false)?;
    assert_eq!(
        made.key.algorithm,
        KeyAlgorithm::FALLBACK,
        "the test image's OpenSSH is older than 10.6"
    );
    std::fs::write(
        home.path().join("identities/ssh/id_ed25519.version"),
        r#"{"generation":4,"created-unix-ms":0}"#,
    )?;
    let status = keys.status()?;
    assert_eq!(status.makes, KeyAlgorithm::FALLBACK);
    assert!(status.newest_unavailable.is_some());
    assert_eq!(status.keys[0].standing, KeyStanding::Expired);
    assert_eq!(status.keys[0].key.generation, 4);

    let reach = Arc::new(FixedReach(Mutex::new(KeyReach::default())));
    let plan = KeyUpgradeService::new(keys.clone(), reach).plan().await?;
    assert_eq!(plan.target, KeyAlgorithm::FALLBACK);
    assert_eq!(plan.change.steps.len(), 1);
    assert_eq!(plan.change.steps[0].change, KeyChange::Stage);
    assert_eq!(plan.change.steps[0].algorithm, None);
    assert!(
        plan.keys[0].says.contains("generation 5"),
        "{}",
        plan.keys[0].says
    );
    assert!(
        plan.held_back.iter().any(|why| why.contains("OpenSSH")),
        "{:?}",
        plan.held_back
    );
    Ok(())
}

#[test]
fn a_device_on_openssh_10_6_makes_hybrid_keys_and_older_ones_are_refused_by_name() -> TestResult {
    let home = temp_dirs::tempdir()?;
    let programs = openssh_10_6(&home.path().join("bin"))?;
    let keys = service(home.path(), Some(programs));
    let made = keys.create(ManagedKeyKind::Agent, false)?;
    assert_eq!(made.key.algorithm, KeyAlgorithm::NEWEST);
    assert!(made.key.path.ends_with("agent_mldsa44_ed25519"));
    assert!(made.key.public_key.starts_with(HYBRID));
    assert_eq!(keys.path(ManagedKeyKind::Agent), made.key.path);
    let types = std::fs::read_to_string(home.path().join("bin/templates/types"))?;
    assert_eq!(types.trim(), "mldsa44-ed25519");

    let older = service(home.path(), None);
    let refused = older.create_as(ManagedKeyKind::Device, false, Some(KeyAlgorithm::NEWEST));
    let message = refused
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(
        message.contains("needs OpenSSH 10.6") || message.contains("need OpenSSH 10.6"),
        "{message}"
    );
    assert!(older.key(ManagedKeyKind::Device)?.is_none());
    Ok(())
}

#[test]
fn mm_key_status_and_upgrade_outside_a_project_say_what_holds_the_new_type_back() -> TestResult {
    let root = temp_dirs::tempdir()?;
    let home = root.path().join("home");
    std::fs::create_dir_all(&home)?;
    let mm = || {
        let mut command = temp_dirs::mm();
        command
            .env("HOME", &home)
            .current_dir(root.path())
            .arg("--mm-home")
            .arg(home.join(".mm"));
        command
    };
    mm().args(["key", "create"]).assert().success();
    let status = mm()
        .args(["--output", "json", "key", "status"])
        .assert()
        .success();
    let status: serde_json::Value = serde_json::from_slice(&status.get_output().stdout)?;
    assert_eq!(status["makes"], "ssh-ed25519");
    assert_eq!(status["keys"][0]["algorithm"], "ssh-ed25519");
    assert_eq!(status["keys"][0]["generation"], 1);
    assert_eq!(status["keys"][0]["standing"], "current");
    assert_eq!(status["policy"]["refuse-after-days"], 730);

    let plan = mm()
        .args(["--output", "json", "key", "upgrade"])
        .assert()
        .success();
    let plan: serde_json::Value = serde_json::from_slice(&plan.get_output().stdout)?;
    assert_eq!(plan["target"], "ssh-ed25519");
    assert_eq!(plan["steps"], serde_json::json!([]));
    let shown = mm().args(["key", "upgrade"]).assert().success();
    let shown = String::from_utf8_lossy(&shown.get_output().stdout).into_owned();
    assert!(
        shown.contains("Held back from ssh-mldsa44-ed25519"),
        "{shown}"
    );
    assert!(shown.contains("Nothing to apply now."), "{shown}");

    let refused = mm()
        .args(["key", "create", "--agent", "--algorithm", HYBRID])
        .assert()
        .failure();
    let said = String::from_utf8_lossy(&refused.get_output().stderr).into_owned();
    assert!(said.contains("10.6"), "{said}");
    Ok(())
}
