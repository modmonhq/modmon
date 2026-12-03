//! A container keeps the AppArmor profile its engine gave it when it was
//! created. A deployment creates again the containers whose profile is not
//! the one a new container gets on the host, and `mm doctor` names the
//! containers whose profile the kernel has not loaded.

use std::collections::BTreeMap;

use mm::domain::diagnostic::Severity;
use mm::domain::remote::{
    ContainerProfile, EngineFacts, EngineProfile, NodeReport, NodeState, ProfileDrift,
    ServiceConfinement, engine_diagnostics, profile_drift, service_confinement,
    unloaded_profile_diagnostic, unloaded_profiles,
};
use mm::domain::runtime::RuntimeKind;

const LOADED: &str =
    "mm-containers (enforce)\nmm-containers-shared-pid (enforce)\ndocker-default (enforce)\n";

fn container(name: &str, service: &str, profile: &str) -> ContainerProfile {
    ContainerProfile {
        container: name.to_owned(),
        service: Some(service.to_owned()),
        profile: profile.to_owned(),
    }
}

fn services(names: &[&str]) -> BTreeMap<String, ServiceConfinement> {
    names
        .iter()
        .map(|name| ((*name).to_owned(), ServiceConfinement::default()))
        .collect()
}

fn mm_podman() -> EngineProfile {
    EngineProfile::Podman("mm-containers".to_owned())
}

#[test]
fn a_container_created_under_an_older_podman_profile_is_recreated_once_per_service() {
    let containers = [
        container("shop-db-1", "db", "old-profile"),
        container("shop-db-2", "db", "old-profile"),
        container("shop-web-1", "web", "mm-containers"),
    ];
    let drift = profile_drift(
        "shop",
        &containers,
        &services(&["db", "web"]),
        &mm_podman(),
        LOADED,
    );
    assert_eq!(
        drift,
        [ProfileDrift {
            stack: "shop".to_owned(),
            service: "db".to_owned(),
            recorded: "old-profile".to_owned(),
            expected: "mm-containers".to_owned(),
        }]
    );
    assert_eq!(
        drift[0].line(),
        "recreates db of stack shop: its containers run under AppArmor profile old-profile, new ones get mm-containers"
    );
}

#[test]
fn nothing_is_recreated_that_a_new_container_would_not_change_or_could_not_start() {
    let all = services(&["db"]);
    let unloaded = "docker-default (enforce)\n";
    for (containers, services, engine, loaded) in [
        (
            vec![container("a", "db", "mm-containers")],
            &all,
            mm_podman(),
            LOADED,
        ),
        (vec![container("a", "db", "")], &all, mm_podman(), LOADED),
        (
            vec![container("a", "db", "old")],
            &all,
            mm_podman(),
            unloaded,
        ),
        (
            vec![container("a", "gone", "old")],
            &all,
            mm_podman(),
            LOADED,
        ),
        (
            vec![ContainerProfile {
                container: "plain".to_owned(),
                service: None,
                profile: "old".to_owned(),
            }],
            &all,
            mm_podman(),
            LOADED,
        ),
        (
            vec![container("a", "db", "containers-default-0.62.2")],
            &all,
            EngineProfile::Podman(String::new()),
            "",
        ),
        (
            vec![container("a", "db", "docker-default")],
            &all,
            EngineProfile::Docker,
            "",
        ),
    ] {
        assert_eq!(
            profile_drift("shop", &containers, services, &engine, loaded),
            [],
            "{containers:?} {engine:?}"
        );
    }
    let privileged = BTreeMap::from([(
        "db".to_owned(),
        ServiceConfinement {
            apparmor: None,
            privileged: true,
        },
    )]);
    assert_eq!(
        profile_drift(
            "shop",
            &[container("a", "db", "unconfined")],
            &privileged,
            &mm_podman(),
            LOADED
        ),
        []
    );
}

#[test]
fn a_service_that_names_its_profile_is_held_to_that_profile() -> Result<(), serde_yaml_ng::Error> {
    let files = [
        "services:\n  base: &base\n    image: example/base\n    security_opt: [\"apparmor:mm-containers-shared-pid\"]\n  sidecar:\n    <<: *base\n  tool:\n    image: example/tool\n    privileged: true\n",
        "services:\n  web:\n    image: example/web\n    security_opt: [\"seccomp=unconfined\", \"apparmor=unconfined\"]\n",
    ]
    .iter()
    .map(|text| {
        let mut model = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text)?;
        model.apply_merge()?;
        Ok(model)
    })
    .collect::<Result<Vec<_>, serde_yaml_ng::Error>>()?;
    let confinement = service_confinement(files);
    let shared = Some("mm-containers-shared-pid".to_owned());
    assert_eq!(confinement["base"].apparmor, shared);
    assert_eq!(confinement["sidecar"].apparmor, shared);
    assert!(confinement["tool"].privileged);
    assert_eq!(confinement["web"].apparmor.as_deref(), Some("unconfined"));

    let containers = [
        container("shop-sidecar-1", "sidecar", "mm-containers-shared-pid"),
        container("shop-base-1", "base", "mm-containers"),
        container("shop-web-1", "web", "mm-containers"),
    ];
    let drift = profile_drift("shop", &containers, &confinement, &mm_podman(), LOADED)
        .into_iter()
        .map(|drift| (drift.service, drift.expected))
        .collect::<Vec<_>>();
    assert_eq!(
        drift,
        [
            ("base".to_owned(), "mm-containers-shared-pid".to_owned()),
            ("web".to_owned(), "unconfined".to_owned()),
        ]
    );
    Ok(())
}

#[test]
fn podmans_own_profile_replaces_one_an_administrator_had_set() {
    let drift = profile_drift(
        "shop",
        &[container("shop-db-1", "db", "old-profile")],
        &services(&["db"]),
        &EngineProfile::Podman(String::new()),
        "",
    );
    assert_eq!(drift.len(), 1);
    assert!(drift[0].line().ends_with("new ones get Podman's default"));
}

#[test]
fn doctor_names_containers_whose_profile_the_kernel_has_not_loaded() -> Result<(), &'static str> {
    let found = unloaded_profiles(
        vec![
            container("shop-db-1", "db", "old-profile"),
            container("shop-web-1", "web", "mm-containers"),
            container("shop-job-1", "job", "unconfined"),
            container("shop-api-1", "api", "docker-default"),
            container("shop-cache-1", "cache", "containers-default-0.62.2"),
            container("shop-raw-1", "raw", ""),
        ],
        LOADED,
    );
    assert_eq!(found, [container("shop-db-1", "db", "old-profile")]);
    assert!(unloaded_profile_diagnostic("app-1", &[]).is_none());

    let many = (1..=7)
        .map(|index| container(&format!("shop-db-{index}"), "db", "old-profile"))
        .collect::<Vec<_>>();
    let diagnostic =
        unloaded_profile_diagnostic("app-1", &many).ok_or("no diagnostic for seven containers")?;
    assert_eq!(diagnostic.code, "MM_APPARMOR_PROFILE");
    assert_eq!(diagnostic.severity, Severity::Error);
    assert!(diagnostic.message.contains("7 container(s) on 'app-1'"));
    assert!(diagnostic.message.contains("shop-db-1 (old-profile)"));
    assert!(diagnostic.message.contains("2 more"));
    assert!(!diagnostic.message.contains("shop-db-6"));
    assert!(diagnostic.help.as_deref().is_some_and(
        |help| help.contains("mm deploy plan") && help.contains("mm service recreate")
    ));
    Ok(())
}

#[test]
fn doctor_reports_unloaded_profiles_on_docker_and_podman_nodes() {
    for runtime in [RuntimeKind::DockerCompose, RuntimeKind::PodmanCompose] {
        let report = NodeReport {
            name: "app-1".to_owned(),
            host: "203.0.113.11".to_owned(),
            port: 22,
            mesh_address: None,
            repo_address: None,
            state: NodeState::Ready,
            reachable: true,
            problem: None,
            mmd_version: Some("0.1.5".to_owned()),
            deployed: None,
            rollout: None,
            engine: Some(EngineFacts {
                runtime,
                version: Some("podman version 5.7.0".to_owned()),
                compose: Some("docker-compose".to_owned()),
                compose_version: Some("Docker Compose version 2.37.1".to_owned()),
                problem: None,
                apparmor: None,
                recursive_read_only: false,
                unloaded_profiles: vec![container("shop-db-1", "db", "old-profile")],
            }),
            daemon: None,
            secret_store: None,
            rollout_steps: Vec::new(),
        };
        let codes = engine_diagnostics(&[report])
            .into_iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(codes, ["MM_APPARMOR_PROFILE"], "{runtime:?}");
    }
}

#[test]
fn engine_facts_from_an_older_mmd_have_no_unloaded_profiles() -> Result<(), serde_json::Error> {
    let facts = serde_json::from_str::<EngineFacts>(r#"{"runtime":"docker-compose"}"#)?;
    assert!(facts.unloaded_profiles.is_empty());
    assert!(!serde_json::to_string(&facts)?.contains("unloaded_profiles"));
    Ok(())
}
