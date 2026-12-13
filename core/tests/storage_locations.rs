//! Storage locations: what a host policy may declare, how a host finds
//! them, where a project's volume goes, and what is refused.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mm::adapters::config::{ConfigLoader, validate};
use mm::adapters::stack::FilesystemStackArtifactStore;
use mm::adapters::storage_location::{
    create_directory_arguments, delete_directory_arguments, inspect, located_directory,
};
use mm::adapters::target::FilesystemTargetStore;
use mm::app::ports::{ProjectDocumentStore, TargetStore};
use mm::app::{HostDocuments, StackManager, WorkspaceSelection};
use mm::domain::hardening::HostRuntimes;
use mm::domain::host_policy::HostPolicy;
use mm::domain::shared_storage::{VolumeName, WaitingContainer};
use mm::domain::stack::StackCompilationReport;
use mm::domain::storage_location::{
    CONTAINER_LABEL, HostLocations, LocatedVolume, LocationChoice, LocationState, LocationStatus,
    StorageLocation, VOLUME_LABEL, location_diagnostics, mount_points, waits_for,
};
use mm::domain::target::{TargetDefinition, TargetId};
use mm::domain::workspace::ProjectId;
use uuid::Uuid;

mod temp_dirs;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const PROJECT: &str = "019c527b-6242-7b43-bfd4-bd60e27c1de3";
const KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFkPDuJzgp2r/scZMqe+noBIAdbQcrLlOG3w6WBNqR+w";
const COMPOSE: &str = "services:\n  db:\n    image: postgres:17\n    volumes:\n      - db-data:/var/lib/postgresql/data\n      - db-cold:/var/lib/cold\n  web:\n    image: nginx:1.27\nvolumes:\n  db-data: {}\n  db-cold: {}\n";

fn project_id() -> Result<ProjectId, uuid::Error> {
    Ok(ProjectId(Uuid::parse_str(PROJECT)?))
}

fn policy(storage: &str) -> Result<HostPolicy, serde_yaml_ng::Error> {
    serde_yaml_ng::from_str(&format!(
        "schema-version: 1\nbreak-glass:\n  - name: ops\n    key: {KEY}\n{storage}"
    ))
}

/// A project whose stack `app` runs `db` and `web`; `stack` goes under the
/// stack in mm.yaml. `production` runs on target `prod`, `development`
/// here.
fn write_project(root: &Path, compose: &str, stack: &str) -> TestResult {
    fs::create_dir_all(root.join(".config"))?;
    fs::create_dir_all(root.join("app"))?;
    fs::write(root.join("compose.yaml"), compose)?;
    fs::write(
        root.join(".config/mm.yaml"),
        format!(
            "schema-version: 1\nproject:\n  id: {PROJECT}\n  name: shop\n  development-environment: development\ndefault-environment: development\ntarget: local\nruntime:\n  driver: docker-compose\nstacks:\n  app:\n    files: [compose.yaml]\n{stack}modules:\n  app:\n    path: app\n    services:\n      db: {{stack: app}}\n      web: {{stack: app}}\ntargets:\n  prod:\n    host: 203.0.113.11\n    host-key: ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n    daemon-fingerprint: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nenvironments:\n  development:\n    bindings: {{}}\n  production:\n    target: prod\n    bindings: {{}}\n  staging:\n    target: prod\n    bindings: {{}}\n"
        ),
    )?;
    Ok(())
}

fn state(name: &str, root: &Path, require_mount: bool, mounted: bool) -> LocationState {
    LocationState {
        name: name.to_owned(),
        path: root.to_string_lossy().into_owned(),
        require_mount,
        resolved: Some(root.to_path_buf()),
        mounted,
        problem: None,
    }
}

fn locations(states: impl IntoIterator<Item = LocationState>) -> HostLocations {
    HostLocations {
        locations: states
            .into_iter()
            .map(|state| (state.name.clone(), state))
            .collect(),
    }
}

/// Compiles `environment` the way a host with `host` locations does;
/// `None` is the machine `mm` runs on. The overlay is copied next to the
/// project.
fn compile(
    project: &Path,
    environment: &str,
    host: Option<HostLocations>,
) -> Result<StackCompilationReport, Box<dyn std::error::Error>> {
    let home = temp_dirs::tempdir()?;
    let targets: Arc<dyn TargetStore> =
        Arc::new(FilesystemTargetStore::new(home.path().join("targets.yaml")));
    targets.insert_target(
        "local",
        TargetDefinition::local(TargetId(Uuid::parse_str(
            "319c527b-6242-7b43-bfd4-bd60e27c1de3",
        )?)),
    )?;
    let mut documents: Arc<dyn ProjectDocumentStore> = Arc::new(ConfigLoader);
    if let Some(host) = host {
        documents = Arc::new(
            HostDocuments::new(documents, HostRuntimes::default()).with_locations(Some(host)),
        );
    }
    let manager = StackManager::new(
        documents,
        Arc::new(FilesystemStackArtifactStore::new(
            home.path().join("compose"),
        )),
        targets,
    );
    let mut selection = WorkspaceSelection::new(project, Some(environment.to_owned()));
    selection.target = Some("local".to_owned());
    let report = manager.compile(&selection)?;
    let overlay = fs::read_to_string(&report.stacks[0].generated_overlay_path)?;
    fs::write(project.join("overlay.yaml"), overlay)?;
    Ok(report)
}

fn overlay(project: &Path) -> Result<serde_yaml_ng::Value, Box<dyn std::error::Error>> {
    Ok(serde_yaml_ng::from_str(&fs::read_to_string(
        project.join("overlay.yaml"),
    )?)?)
}

fn refusal(
    result: Result<StackCompilationReport, Box<dyn std::error::Error>>,
) -> Result<String, String> {
    match result {
        Ok(_) => Err("the plan was not refused".to_owned()),
        Err(error) => Ok(error.to_string()),
    }
}

#[test]
fn a_host_policy_declares_locations_by_name_and_mount_is_required_unless_turned_off() -> TestResult
{
    let host = policy(
        "storage:\n  locations:\n    bulk:\n      path: /mnt/bulk\n    scratch:\n      path: /srv/scratch\n      require-mount: false\n",
    )?;
    host.validate()?;
    assert_eq!(
        host.storage.locations.get("bulk"),
        Some(&StorageLocation {
            path: "/mnt/bulk".to_owned(),
            require_mount: true,
        })
    );
    assert_eq!(
        host.storage
            .locations
            .get("scratch")
            .map(|location| location.require_mount),
        Some(false)
    );
    // Written back, the default stays implicit, so setup's rewrite of the
    // file keeps what the admin wrote.
    let written = serde_yaml_ng::to_string(&host)?;
    assert!(
        written.contains("bulk:\n      path: /mnt/bulk\n"),
        "{written}"
    );
    assert!(written.contains("require-mount: false"), "{written}");
    assert!(!policy("")?.storage.is_empty().then_some(()).is_none());
    assert!(!serde_yaml_ng::to_string(&policy("")?)?.contains("storage"));
    Ok(())
}

#[test]
fn a_location_cannot_be_the_engines_or_mms_state_the_kernels_files_or_overlap() -> TestResult {
    for (path, expected) in [
        ("/var/lib/docker/volumes", "/var/lib/docker"),
        ("/var/lib/containers", "/var/lib/containers"),
        ("/var/lib/mm/storage", "/var/lib/mm"),
        ("/etc/mm", "/etc/mm"),
        ("/var", "holds or is inside /var/"),
        ("/", "root directory"),
        ("/proc", "/proc"),
        ("/sys/fs/x", "/sys"),
        ("/dev/sdb", "/dev"),
        ("relative/path", "absolute"),
        ("/mnt/../var/lib/docker", "absolute path without"),
        (" /mnt/bulk", "spaces"),
    ] {
        let host = policy(&format!(
            "storage:\n  locations:\n    bulk:\n      path: \"{path}\"\n"
        ))?;
        let refused = host.validate().err().unwrap_or_default();
        assert!(
            refused.contains("storage location 'bulk'"),
            "{path}: {refused}"
        );
        assert!(refused.contains(expected), "{path}: {refused}");
    }
    let overlapping = policy(
        "storage:\n  locations:\n    bulk:\n      path: /mnt/bulk\n    cold:\n      path: /mnt/bulk/cold\n",
    )?;
    assert!(
        overlapping
            .validate()
            .err()
            .is_some_and(|problem| problem.contains("overlap")),
    );
    for name in ["Bulk", "1bulk", "bulk_disk", ""] {
        let host = policy(&format!(
            "storage:\n  locations:\n    \"{name}\":\n      path: /mnt/bulk\n"
        ))?;
        assert!(
            host.validate()
                .err()
                .is_some_and(|problem| problem.contains("[a-z][a-z0-9-]")),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn mmd_reads_the_policy_with_locations_and_keeps_them_when_it_reads_one_with_a_missing_disk()
-> TestResult {
    let directory = temp_dirs::tempdir()?;
    let path = directory.path().join("host.yaml");
    let text = format!(
        "schema-version: 1\nbreak-glass:\n  - name: ops\n    key: {KEY}\nstorage:\n  locations:\n    bulk:\n      path: /mnt/no-such-disk-here\n"
    );
    let host = mm::adapters::remote::parse_host_policy(&path, text.as_bytes())?;
    assert!(host.storage.locations.contains_key("bulk"));
    let refused = mm::adapters::remote::parse_host_policy(
        &path,
        text.replace("/mnt/no-such-disk-here", "/var/lib/docker")
            .as_bytes(),
    );
    assert!(
        refused
            .err()
            .is_some_and(|error| error.to_string().contains("/var/lib/docker"))
    );
    Ok(())
}

#[test]
fn a_host_finds_where_a_location_leads_and_whether_a_disk_is_mounted_there() -> TestResult {
    let directory = temp_dirs::tempdir()?;
    let disk = directory.path().join("bulk");
    fs::create_dir(&disk)?;
    let location = |path: &Path, require_mount| StorageLocation {
        path: path.to_string_lossy().into_owned(),
        require_mount,
    };

    let missing = inspect(
        "bulk",
        &location(&directory.path().join("gone"), true),
        &BTreeSet::new(),
    );
    assert!(missing.resolved.is_none());
    assert!(
        missing
            .usable()
            .err()
            .is_some_and(|problem| problem.contains("does not exist"))
    );

    let unmounted = inspect("bulk", &location(&disk, true), &BTreeSet::new());
    assert!(!unmounted.mounted);
    assert!(
        unmounted
            .usable()
            .err()
            .is_some_and(|problem| problem.contains("is not a mount point")
                && problem.contains("require-mount: false")),
    );
    let mounted = inspect(
        "bulk",
        &location(&disk, true),
        &BTreeSet::from([disk.clone()]),
    );
    assert_eq!(mounted.usable()?, disk.as_path());
    let plain = inspect("bulk", &location(&disk, false), &BTreeSet::new());
    assert_eq!(plain.usable()?, disk.as_path());

    // A symlink is followed and the place it leads to checked again.
    let link = directory.path().join("sneaky");
    std::os::unix::fs::symlink("/var/lib/docker", &link)?;
    let sneaky = inspect("bulk", &location(&link, false), &BTreeSet::new());
    if Path::new("/var/lib/docker").exists() {
        assert!(
            sneaky
                .usable()
                .err()
                .is_some_and(|problem| problem.contains("leads to '/var/lib/docker'")),
        );
    } else {
        assert!(sneaky.usable().is_err());
    }
    let file = directory.path().join("file");
    fs::write(&file, b"")?;
    assert!(
        inspect("bulk", &location(&file, false), &BTreeSet::new())
            .usable()
            .err()
            .is_some_and(|problem| problem.contains("is not a directory"))
    );
    Ok(())
}

#[test]
fn mount_points_are_read_with_the_kernels_escapes_undone() {
    let mountinfo = "22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n97 22 8:17 / /mnt/bulk rw,relatime shared:50 - xfs /dev/sdb rw\n98 22 8:33 / /mnt/cold\\040disk rw - ext4 /dev/sdc rw\n";
    assert_eq!(
        mount_points(mountinfo),
        BTreeSet::from([
            PathBuf::from("/"),
            PathBuf::from("/mnt/bulk"),
            PathBuf::from("/mnt/cold disk"),
        ])
    );
}

#[test]
fn a_located_volume_is_a_directory_per_project_environment_stack_and_volume() -> TestResult {
    let bulk = state("bulk", Path::new("/mnt/bulk"), true, true);
    let volume = LocatedVolume::place(
        (project_id()?, "production", "app"),
        "db-cold",
        &bulk,
        vec!["db".to_owned()],
    )?;
    assert_eq!(
        volume.directory,
        format!("{PROJECT}/production/app/db-cold")
    );
    assert_eq!(
        volume.device(),
        PathBuf::from(format!("/mnt/bulk/{PROJECT}/production/app/db-cold"))
    );
    assert_eq!(
        volume.driver_opts(),
        BTreeMap::from([
            ("type".to_owned(), "none".to_owned()),
            ("o".to_owned(), "bind".to_owned()),
            (
                "device".to_owned(),
                format!("/mnt/bulk/{PROJECT}/production/app/db-cold")
            ),
        ])
    );
    assert!(
        volume
            .engine_volume
            .starts_with("mm-located-019c527b6242-production-app-db-cold-"),
        "{}",
        volume.engine_volume
    );
    // Another place is another engine volume: the engine never keeps
    // using one that points at the old directory.
    let moved = LocatedVolume::place(
        (project_id()?, "production", "app"),
        "db-cold",
        &state("bulk", Path::new("/mnt/bulk2"), true, true),
        vec!["db".to_owned()],
    )?;
    assert_ne!(volume.engine_volume, moved.engine_volume);

    let unmounted = state("bulk", Path::new("/mnt/bulk"), true, false);
    assert!(
        LocatedVolume::place(
            (project_id()?, "production", "app"),
            "db-cold",
            &unmounted,
            vec![]
        )
        .is_err()
    );
    assert!(
        LocatedVolume::place((project_id()?, "production", "app"), "../x", &bulk, vec![]).is_err()
    );
    Ok(())
}

#[test]
fn a_volume_names_one_location_or_one_per_environment() -> TestResult {
    let everywhere: LocationChoice = serde_yaml_ng::from_str("bulk")?;
    assert_eq!(everywhere.for_environment("production"), Some("bulk"));
    assert_eq!(everywhere.for_environment("staging"), Some("bulk"));
    let mapped: LocationChoice = serde_yaml_ng::from_str("{production: bulk, staging: cold}")?;
    assert_eq!(mapped.for_environment("production"), Some("bulk"));
    assert_eq!(mapped.for_environment("staging"), Some("cold"));
    assert_eq!(mapped.for_environment("preview"), None);
    assert_eq!(mapped.names().collect::<Vec<_>>(), ["bulk", "cold"]);
    Ok(())
}

#[test]
fn a_host_places_the_volume_in_its_location_and_the_compose_file_keeps_its_key() -> TestResult {
    let project = temp_dirs::tempdir()?;
    write_project(
        project.path(),
        COMPOSE,
        "    volumes:\n      db-cold:\n        location: bulk\n",
    )?;
    let bulk = state("bulk", Path::new("/mnt/bulk"), true, true);
    let report = compile(project.path(), "production", Some(locations([bulk])))?;
    let manifest = &report.stacks[0].manifest;
    assert_eq!(manifest.located_volumes.len(), 1);
    let located = &manifest.located_volumes[0];
    assert_eq!(located.volume, "db-cold");
    assert_eq!(located.location, "bulk");
    assert_eq!(located.services, ["db"]);

    let overlay = overlay(project.path())?;
    let volume = &overlay["volumes"]["db-cold"];
    assert_eq!(
        volume["name"].as_str(),
        Some(located.engine_volume.as_str())
    );
    assert_eq!(volume["driver"].as_str(), Some("local"));
    assert_eq!(volume["driver_opts"]["o"].as_str(), Some("bind"));
    assert_eq!(
        volume["driver_opts"]["device"].as_str(),
        Some(format!("/mnt/bulk/{PROJECT}/production/app/db-cold").as_str())
    );
    assert_eq!(volume["labels"][VOLUME_LABEL].as_str(), Some("app/db-cold"));
    assert_eq!(
        overlay["services"]["db"]["labels"][CONTAINER_LABEL].as_str(),
        Some("bulk")
    );
    assert!(overlay["services"]["web"]["labels"][CONTAINER_LABEL].is_null());
    assert!(overlay["volumes"]["db-data"].is_null());

    // The place is part of what the plan hashes.
    let elsewhere = compile(
        project.path(),
        "production",
        Some(locations([state(
            "bulk",
            Path::new("/mnt/other"),
            true,
            true,
        )])),
    )?;
    assert_ne!(
        report.stacks[0].manifest.artifact_hash,
        elsewhere.stacks[0].manifest.artifact_hash
    );
    Ok(())
}

#[test]
fn this_machine_keeps_every_volume_in_the_engines_default_place() -> TestResult {
    let project = temp_dirs::tempdir()?;
    write_project(
        project.path(),
        COMPOSE,
        "    volumes:\n      db-cold:\n        location: bulk\n",
    )?;
    let report = compile(project.path(), "development", None)?;
    assert!(report.stacks[0].manifest.located_volumes.is_empty());
    assert!(overlay(project.path())?["volumes"]["db-cold"].is_null());

    // A mapping leaves the environments it does not name in place too.
    write_project(
        project.path(),
        COMPOSE,
        "    volumes:\n      db-cold:\n        location: {staging: bulk}\n",
    )?;
    let bulk = state("bulk", Path::new("/mnt/bulk"), true, true);
    let report = compile(project.path(), "production", Some(locations([bulk])))?;
    assert!(report.stacks[0].manifest.located_volumes.is_empty());
    Ok(())
}

#[test]
fn a_host_refuses_a_location_it_does_not_declare_or_cannot_use_now() -> TestResult {
    let project = temp_dirs::tempdir()?;
    write_project(
        project.path(),
        COMPOSE,
        "    volumes:\n      db-cold:\n        location: bulk\n",
    )?;
    let refused = refusal(compile(
        project.path(),
        "production",
        Some(locations([state(
            "cold",
            Path::new("/mnt/cold"),
            true,
            true,
        )])),
    ))?;
    assert!(
        refused.contains("stacks.app.volumes.db-cold places the volume in storage location 'bulk' for environment 'production'"),
        "{refused}"
    );
    assert!(
        refused.contains("under `storage.locations` in /etc/mm/host.yaml; it declares cold"),
        "{refused}"
    );
    let refused = refusal(compile(
        project.path(),
        "production",
        Some(locations([state(
            "bulk",
            Path::new("/mnt/bulk"),
            true,
            false,
        )])),
    ))?;
    assert!(
        refused.contains("on this host '/mnt/bulk' is not a mount point"),
        "{refused}"
    );
    Ok(())
}

fn location_errors(
    project: &Path,
    environment: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let document = ConfigLoader.load_from(project)?;
    Ok(validate(&document, environment)
        .diagnostics
        .into_iter()
        .filter(|diagnostic| diagnostic.code == "MM_STORAGE_LOCATION")
        .map(|diagnostic| diagnostic.message)
        .collect())
}

#[test]
fn validation_checks_what_a_location_may_be_given_without_a_host() -> TestResult {
    let project = temp_dirs::tempdir()?;
    write_project(
        project.path(),
        COMPOSE,
        "    volumes:\n      db-cold:\n        location: bulk\n",
    )?;
    assert!(location_errors(project.path(), "production")?.is_empty());

    write_project(
        project.path(),
        COMPOSE,
        "    shared-volumes: [db-cold]\n    volumes:\n      db-cold:\n        location: Bulk\n      missing:\n        location: bulk\n",
    )?;
    let errors = location_errors(project.path(), "production")?;
    assert!(
        errors.iter().any(|error| error.contains("[a-z][a-z0-9-]")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("shared-volumes lists it too")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|error| error
            .contains("no Compose file of stack 'app' declares a top-level volume of that name")),
        "{errors:?}"
    );

    write_project(
        project.path(),
        &COMPOSE.replace(
            "db-cold: {}",
            "db-cold: {name: elsewhere, driver_opts: {o: bind}}",
        ),
        "    volumes:\n      db-cold:\n        location: {production: bulk, development: bulk, preview: bulk}\n",
    )?;
    let errors = location_errors(project.path(), "production")?;
    for expected in [
        "sets `name`",
        "sets `driver_opts`",
        "names environment 'development', which runs on this machine",
        "names environment 'preview', which mm.yaml does not declare",
    ] {
        assert!(
            errors.iter().any(|error| error.contains(expected)),
            "{expected}: {errors:?}"
        );
    }
    Ok(())
}

#[test]
fn validating_against_a_hosts_policy_names_the_locations_it_lacks() -> TestResult {
    let project = temp_dirs::tempdir()?;
    write_project(
        project.path(),
        COMPOSE,
        "    volumes:\n      db-cold:\n        location: bulk\n",
    )?;
    let document = ConfigLoader.load_from(project.path())?;
    let path = Path::new("/srv/ops/prod-host.yaml");
    let enrolled = format!(
        "projects:\n  {PROJECT}:\n    name: shop\n    delivery: push\n    environments: [production]\n"
    );
    let host = policy(&format!(
        "{enrolled}storage:\n  locations:\n    cold:\n      path: /mnt/cold\n"
    ))?;
    let diagnostics =
        mm::app::remote_guardrail_diagnostics(&document, Some("production"), Some((path, &host)))?;
    let messages = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == "MM_STORAGE_LOCATION")
        .map(|diagnostic| diagnostic.message.as_str())
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        messages[0].contains("storage location 'bulk' for environment 'production', and this host policy declares only cold"),
        "{}",
        messages[0]
    );
    let declared = policy(&format!(
        "{enrolled}storage:\n  locations:\n    bulk:\n      path: /mnt/bulk\n"
    ))?;
    assert!(
        mm::app::remote_guardrail_diagnostics(
            &document,
            Some("production"),
            Some((path, &declared))
        )?
        .iter()
        .all(|diagnostic| diagnostic.code != "MM_STORAGE_LOCATION")
    );
    Ok(())
}

#[test]
fn the_helper_sees_only_the_location_and_creates_or_deletes_one_directory() -> TestResult {
    let volume = LocatedVolume::place(
        (project_id()?, "production", "app"),
        "db-cold",
        &state("bulk", Path::new("/mnt/bulk"), true, true),
        vec!["db".to_owned()],
    )?;
    let create = create_directory_arguments(&volume, "busybox@sha256:abc");
    let at = |flag: &str| {
        create
            .iter()
            .position(|argument| argument == flag)
            .and_then(|index| create.get(index + 1))
            .cloned()
    };
    assert_eq!(at("--network").as_deref(), Some("none"));
    assert_eq!(at("--cap-drop").as_deref(), Some("ALL"));
    assert_eq!(
        at("--mount").as_deref(),
        Some("type=bind,source=/mnt/bulk,target=/location")
    );
    assert!(create.ends_with(&[
        "busybox@sha256:abc".to_owned(),
        "mkdir".to_owned(),
        "-p".to_owned(),
        "-m".to_owned(),
        "755".to_owned(),
        "--".to_owned(),
        format!("/location/{PROJECT}/production/app/db-cold"),
    ]));
    let delete = delete_directory_arguments(Path::new("/mnt/bulk"), &volume.directory, "busybox");
    assert_eq!(delete.last(), Some(&volume.directory));
    assert!(
        delete
            .iter()
            .any(|argument| argument.contains("rm -rf -- \"/location/$1\""))
    );
    Ok(())
}

#[test]
fn deleting_finds_a_volume_only_in_a_location_it_can_use() -> TestResult {
    let directory = temp_dirs::tempdir()?;
    let name = VolumeName::new("app", "db-cold");
    fs::create_dir_all(
        directory
            .path()
            .join(format!("{PROJECT}/production/app/db-cold")),
    )?;
    let usable = locations([state("bulk", directory.path(), true, true)]);
    assert_eq!(
        located_directory(&usable, (project_id()?, "production"), &name),
        Some((
            "bulk".to_owned(),
            directory.path().to_path_buf(),
            format!("{PROJECT}/production/app/db-cold")
        ))
    );
    let away = locations([state("bulk", directory.path(), true, false)]);
    assert_eq!(
        located_directory(&away, (project_id()?, "production"), &name),
        None
    );
    assert_eq!(
        located_directory(&usable, (project_id()?, "staging"), &name),
        None
    );
    Ok(())
}

#[test]
fn a_container_waits_for_its_locations_only_when_a_located_volume_kept_it_from_starting() {
    let waiting = |state: &str, error: &str, policy: &str| WaitingContainer {
        id: "c1".to_owned(),
        name: "db-1".to_owned(),
        storage: "bulk,cold".to_owned(),
        state: state.to_owned(),
        error: error.to_owned(),
        restart_policy: policy.to_owned(),
    };
    let mount_failed = "error while mounting volume '/var/lib/docker/volumes/mm-located-019c527b6242-production-app-db-cold-1a2b3c4d/_data': failed to mount local volume: no such file or directory";
    assert_eq!(
        waits_for(&waiting("created", mount_failed, "unless-stopped")),
        ["bulk", "cold"]
    );
    assert!(waits_for(&waiting("running", mount_failed, "unless-stopped")).is_empty());
    assert!(waits_for(&waiting("exited", mount_failed, "no")).is_empty());
    assert!(waits_for(&waiting("exited", "exit code 1", "always")).is_empty());
}

#[test]
fn status_names_a_location_in_use_that_cannot_be_used_and_one_nearly_full() {
    let location = |problem: Option<&str>, volumes: usize, free: u64| LocationStatus {
        name: "bulk".to_owned(),
        path: "/mnt/bulk".to_owned(),
        require_mount: true,
        mounted: problem.is_none(),
        problem: problem.map(str::to_owned),
        free_bytes: Some(free),
        total_bytes: Some(100 * 1024 * 1024 * 1024),
        volumes: (0..volumes)
            .map(|index| mm::domain::storage_location::LocatedVolumeStatus {
                stack: "app".to_owned(),
                volume: format!("v{index}"),
                path: format!("/mnt/bulk/v{index}"),
                bytes: None,
                files: None,
            })
            .collect(),
    };
    let away = location(Some("'/mnt/bulk' is not a mount point"), 1, 0);
    let diagnostics = location_diagnostics("app-1", std::slice::from_ref(&away));
    assert_eq!(diagnostics[0].code, "MM_STORAGE_LOCATION");
    assert_eq!(
        diagnostics[0].severity,
        mm::domain::diagnostic::Severity::Error
    );
    assert_eq!(
        away.line(),
        "bulk at /mnt/bulk: '/mnt/bulk' is not a mount point"
    );
    let unused = location(Some("'/mnt/bulk' is not a mount point"), 0, 0);
    assert_eq!(
        location_diagnostics("app-1", &[unused])[0].severity,
        mm::domain::diagnostic::Severity::Warning
    );
    let full = location(None, 1, 1024);
    assert_eq!(
        location_diagnostics("app-1", std::slice::from_ref(&full))[0].code,
        "MM_STORAGE_LOCATION_FULL"
    );
    assert!(
        full.line().starts_with("bulk at /mnt/bulk, mounted, "),
        "{}",
        full.line()
    );
    assert!(
        location_diagnostics("app-1", &[location(None, 1, 50 * 1024 * 1024 * 1024)]).is_empty()
    );
}
