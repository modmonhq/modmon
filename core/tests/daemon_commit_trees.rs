//! What a host's daemon keeps of the commits it deployed: the trees a
//! deployment, a rollback, a plan, or a container needs, and the newest
//! `keep-commits` others. And a host whose disk is full can still be read.

mod daemon_host;
mod temp_dirs;

use std::path::{Path, PathBuf};
use std::time::Duration;

use daemon_host::{ALICE, Host, OPS, PROMPT, TestResult, exec_request, project};
use mm::domain::remote::{RemoteMethod, RemoteResult};

fn trees(host: &Host) -> PathBuf {
    host.config
        .projects_root
        .join(project().0.to_string())
        .join("production")
}

fn tree(host: &Host, commit: &str) -> PathBuf {
    trees(host).join(&commit[..12])
}

fn keep_commits(host: &Host, keep: u32) -> TestResult {
    let path = &host.config.host_policy_path;
    let policy = std::fs::read_to_string(path)?;
    std::fs::write(path, format!("{policy}keep-commits: {keep}\n"))?;
    Ok(())
}

fn engine_sees(host: &Host, paths: Option<Vec<PathBuf>>) {
    *host
        .handlers
        .in_use
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = paths;
}

/// Makes every tree, and with `plans` every stored plan, an hour older.
fn age(host: &Host, plans: bool) -> TestResult {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(trees(host))? {
        let marker = entry?.path().join(".mm-commit");
        if marker.is_file() {
            files.push(marker);
        }
    }
    if plans {
        for entry in std::fs::read_dir(host.config.state_root.join("plans"))? {
            files.push(entry?.path());
        }
    }
    for file in files {
        let modified = std::fs::metadata(&file)?.modified()?;
        std::fs::File::options()
            .write(true)
            .open(file)?
            .set_modified(modified - Duration::from_secs(60 * 60))?;
    }
    Ok(())
}

async fn deploy(host: &Host, note: &str) -> TestResult<String> {
    let commit = host.commit_files(&[("note.txt", note)])?;
    let plan = host.plan_at(ALICE, &commit).await?;
    let apply = RemoteMethod::ApplyDeployment {
        remote_plan_hash: plan,
    };
    match host.ask(ALICE, apply).await?.result(PROMPT).await? {
        RemoteResult::DeploymentApplied(_) => Ok(commit),
        other => Err(format!("unexpected apply answer: {other:?}").into()),
    }
}

/// Deploys `count` commits, each an hour after the one before.
async fn deploy_many(host: &Host, count: usize) -> TestResult<Vec<String>> {
    let mut commits = Vec::new();
    for index in 0..count {
        commits.push(deploy(host, &format!("deployment {index}")).await?);
        age(host, true)?;
    }
    Ok(commits)
}

async fn gone(path: &Path) -> bool {
    for _ in 0..500 {
        if !path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn a_deployment_removes_the_trees_no_deployment_needs() -> TestResult {
    let host = Host::with_alice().await?;
    keep_commits(&host, 0)?;
    engine_sees(&host, Some(Vec::new()));
    let commits = deploy_many(&host, 3).await?;
    let planned = host.commit_files(&[("note.txt", "planned")])?;
    host.plan_at(ALICE, &planned).await?;
    age(&host, false)?;
    let last = deploy(&host, "last").await?;

    assert!(gone(&tree(&host, &commits[0])).await, "an old tree stayed");
    assert!(gone(&tree(&host, &commits[1])).await, "an old tree stayed");
    for kept in [&commits[2], &planned, &last] {
        assert!(
            tree(&host, kept).join(".mm-commit").is_file(),
            "the tree of {kept} is gone: the rollback target, a recent plan and the running commit stay"
        );
    }
    let left = std::fs::read_dir(trees(&host))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|name| !name.starts_with('.'))
        .collect::<Vec<_>>();
    assert_eq!(left.len(), 3, "{left:?}");
    Ok(())
}

#[tokio::test]
async fn the_newest_trees_stay_by_default() -> TestResult {
    let host = Host::with_alice().await?;
    engine_sees(&host, Some(Vec::new()));
    let commits = deploy_many(&host, 5).await?;

    assert!(gone(&tree(&host, &commits[0])).await);
    assert!(gone(&tree(&host, &commits[1])).await);
    for kept in &commits[2..] {
        assert!(tree(&host, kept).is_dir(), "the tree of {kept} is gone");
    }
    Ok(())
}

#[tokio::test]
async fn a_tree_a_container_uses_stays() -> TestResult {
    let host = Host::with_alice().await?;
    keep_commits(&host, 0)?;
    let first = deploy(&host, "first").await?;
    age(&host, true)?;
    engine_sees(
        &host,
        Some(vec![tree(&host, &first).join("config/app.conf")]),
    );
    let mut commits = deploy_many(&host, 3).await?;
    commits.insert(0, first);

    assert!(gone(&tree(&host, &commits[1])).await);
    assert!(
        tree(&host, &commits[0]).is_dir(),
        "a tree a container mounts was removed"
    );
    Ok(())
}

#[tokio::test]
async fn nothing_goes_while_the_engine_does_not_say_what_it_uses() -> TestResult {
    let host = Host::with_alice().await?;
    keep_commits(&host, 0)?;
    engine_sees(&host, None);
    let commits = deploy_many(&host, 4).await?;
    for commit in &commits {
        assert!(tree(&host, commit).is_dir(), "the tree of {commit} is gone");
    }
    Ok(())
}

#[tokio::test]
async fn a_daemon_that_starts_removes_what_an_older_one_kept() -> TestResult {
    let host = Host::with_alice().await?;
    let commits = deploy_many(&host, 5).await?;
    let leftover = trees(&host).join(".retired-0");
    std::fs::create_dir_all(leftover.join("src"))?;
    keep_commits(&host, 1)?;
    engine_sees(&host, Some(Vec::new()));

    host.next_daemon()?.prune_commit_trees().await;

    for removed in &commits[..3] {
        assert!(
            gone(&tree(&host, removed)).await,
            "the tree of {removed} stayed"
        );
    }
    assert!(gone(&leftover).await, "a tree moved aside stayed");
    assert!(tree(&host, &commits[3]).is_dir());
    assert!(tree(&host, &commits[4]).is_dir());
    Ok(())
}

#[tokio::test]
async fn a_host_that_cannot_write_its_records_still_answers_reads() -> TestResult {
    let host = Host::with_alice().await?;
    let requests = host.config.state_root.join("requests");
    std::fs::remove_dir_all(&requests)?;
    std::fs::write(&requests, "")?;
    let audit = host.config.state_root.join("audit.jsonl");
    if audit.exists() {
        std::fs::remove_file(&audit)?;
    }
    std::fs::create_dir(&audit)?;

    assert!(matches!(
        host.ask(OPS, RemoteMethod::Status)
            .await?
            .result(PROMPT)
            .await?,
        RemoteResult::Status(_)
    ));
    let facts = match host
        .ask(OPS, RemoteMethod::Node)
        .await?
        .result(PROMPT)
        .await?
    {
        RemoteResult::Node(facts) => facts,
        other => return Err(format!("unexpected node answer: {other:?}").into()),
    };
    let disks = facts
        .daemon
        .ok_or("the node says nothing of its daemon")?
        .disks;
    assert!(
        disks
            .iter()
            .any(|disk| disk.paths.iter().any(|path| path == "/")),
        "{disks:?}"
    );

    host.ask(ALICE, RemoteMethod::Exec(exec_request()))
        .await?
        .refusal(PROMPT)
        .await?;
    Ok(())
}
