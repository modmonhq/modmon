//! Host setup goes on when Podman cannot start a workload container at
//! boot, and names each container it could not start.

use std::path::Path;
use std::process::Command;

use mm::domain::target::BootstrapAccessReport;
use serde_yaml_ng::Value;

const PLAYBOOK: &str = include_str!("../src/adapters/target/ansible_bootstrap/access.yml");
const HOST_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn tasks() -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let playbook: Value = serde_yaml_ng::from_str(PLAYBOOK)?;
    Ok(playbook[0]["tasks"]
        .as_sequence()
        .ok_or("the access playbook has no tasks")?
        .clone())
}

fn named(tasks: &[Value], name: &str) -> Result<usize, String> {
    tasks
        .iter()
        .position(|task| task["name"].as_str() == Some(name))
        .ok_or_else(|| format!("the access playbook has no task {name:?}"))
}

#[test]
fn setup_enables_podman_restart_and_goes_on_when_it_cannot_start_a_container() -> TestResult {
    let tasks = tasks()?;
    for task in &tasks {
        let module = &task["ansible.builtin.systemd_service"];
        if module["name"].as_str() == Some("podman-restart.service") {
            assert_eq!(module["enabled"].as_bool(), Some(true));
            assert!(module.get("state").is_none(), "{task:?}");
        }
    }
    let enable = named(&tasks, "Have Podman start containers at boot")?;
    let start = named(&tasks, "Start the containers Podman starts at boot")?;
    assert!(enable < start);
    assert_eq!(
        tasks[start]["ansible.builtin.command"]["argv"],
        serde_yaml_ng::from_str::<Value>(
            "[timeout, '300', systemctl, start, podman-restart.service]"
        )?
    );
    for reading in [
        start,
        named(&tasks, "Read the containers Podman starts at boot")?,
        named(&tasks, "Read why Podman could not start them")?,
        named(&tasks, "Read what Podman's restart at boot logged")?,
    ] {
        assert_eq!(tasks[reading]["failed_when"].as_bool(), Some(false));
        assert!(reading < named(&tasks, "Start mmd")?);
    }
    let report = &tasks[named(&tasks, "Report the host facts to mm")?];
    let content = report["ansible.builtin.copy"]["content"]
        .as_str()
        .ok_or("the report has no content")?;
    assert!(content.contains("'warnings': found.warnings"));
    Ok(())
}

#[test]
fn a_report_carries_the_containers_podman_could_not_start() -> TestResult {
    let older: BootstrapAccessReport = serde_json::from_value(serde_json::json!({
        "version": "0.1.4",
        "host-key": HOST_KEY,
        "daemon-fingerprint": "d".repeat(64),
        "deploy-key": "",
    }))?;
    older.validate()?;
    assert!(older.warnings.is_empty());
    assert!(serde_json::to_value(&older)?.get("warnings").is_none());

    let warning = "Podman could not start container web-1 (created): crun: profile not found";
    let mut report: BootstrapAccessReport = serde_json::from_value(serde_json::json!({
        "version": "0.1.5",
        "host-key": HOST_KEY,
        "daemon-fingerprint": "d".repeat(64),
        "deploy-key": "",
        "warnings": [warning],
    }))?;
    report.validate()?;
    assert_eq!(report.warnings, [warning]);
    assert_eq!(serde_json::to_value(&report)?["warnings"][0], warning);

    report.warnings = vec![warning.to_owned(); 33];
    assert!(report.validate().is_err());
    report.warnings = vec!["x".repeat(4096)];
    assert!(report.validate().is_err());
    Ok(())
}

fn render_report(
    directory: &Path,
    registered: &str,
) -> Result<Option<BootstrapAccessReport>, Box<dyn std::error::Error>> {
    let ansible = Path::new("/usr/bin/ansible-playbook");
    if !ansible.is_file() {
        return Ok(None);
    }
    let tasks = tasks()?;
    let content =
        tasks[named(&tasks, "Report the host facts to mm")?]["ansible.builtin.copy"]["content"]
            .as_str()
            .ok_or("the report has no content")?
            .to_owned();
    let output = directory.join("report.json");
    let playbook = serde_json::json!([{
        "hosts": "localhost",
        "connection": "local",
        "gather_facts": false,
        "tasks": [{
            "name": "report",
            "ansible.builtin.copy": {"dest": output, "mode": "0600", "content": content},
        }],
    }]);
    let header = format!(
        "mm_version: {{stdout: mm 0.1.5}}\nmm_host_key: {{content: {}}}\nmm_daemon_identity: {{stdout: {}}}\nmm_enrollment: {{stdout: '{{\"deploy-key\": \"\"}}'}}\n",
        base64_encode(HOST_KEY.as_bytes()),
        "d".repeat(64),
    );
    let variables = directory.join("registered.yml");
    std::fs::write(&variables, format!("{header}{registered}"))?;
    let path = directory.join("report.yml");
    std::fs::write(&path, serde_json::to_string(&playbook)?)?;
    let run = Command::new(ansible)
        .args(["--inventory", "localhost,", "--extra-vars"])
        .arg(format!("@{}", variables.display()))
        .arg(&path)
        .env("HOME", directory)
        .env("ANSIBLE_LOCAL_TEMP", directory.join("tmp"))
        .env("ANSIBLE_REMOTE_TEMP", directory.join("tmp"))
        .env("LC_ALL", "C.UTF-8")
        .output()?;
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
    Ok(Some(serde_json::from_slice(&std::fs::read(output)?)?))
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[test]
fn the_report_names_each_container_and_why_or_falls_back_to_the_units_log() -> TestResult {
    let directory = tempfile::tempdir()?;
    let inspected = serde_json::json!([
        {"Name": "web-1", "State": {"Status": "created", "Error": "crun: profile {{ mm-containers }} not loaded", "ExitCode": 0}},
        {"Name": "job-1", "State": {"Status": "exited", "Error": "", "ExitCode": 137}},
    ])
    .to_string();
    let failed = format!(
        "mm_podman_restart_start: {{rc: 1, stderr: Job for podman-restart.service failed}}\nmm_podman_restart_inspected: {{rc: 0, stdout: !unsafe {}}}\n",
        serde_json::to_string(&inspected)?
    );
    let Some(report) = render_report(directory.path(), &failed)? else {
        return Ok(());
    };
    report.validate()?;
    assert_eq!(
        report.warnings,
        [
            "Podman could not start container web-1 (created): crun: profile {{ mm-containers }} not loaded",
            "Podman could not start container job-1 (exited, exit code 137)",
        ]
    );

    let logged = "mm_podman_restart_start: {rc: 1, stderr: Job failed}\nmm_podman_restart_inspected: {skipped: true}\nmm_podman_restart_journal: {rc: 0, stdout_lines: [starting, 'Error: unable to start container \"abc\": crun: boom']}\n";
    let report = render_report(directory.path(), logged)?.ok_or("ansible-playbook left")?;
    assert_eq!(
        report.warnings,
        [r#"podman-restart.service failed: Error: unable to start container "abc": crun: boom"#]
    );

    let started = "mm_podman_restart_start: {rc: 0}\n";
    let report = render_report(directory.path(), started)?.ok_or("ansible-playbook left")?;
    assert!(report.warnings.is_empty());
    Ok(())
}
