//! Pausing and resuming a schedule on a host: an operator may, a viewer
//! may only read the schedules, the pause is audited with its principal,
//! and it takes no turn, so it never waits behind a deployment.

mod daemon_host;
mod temp_dirs;

use std::sync::atomic::Ordering;
use std::time::Duration;

use daemon_host::{ALICE, BOB, CAROL, Host, PROMPT, TestResult};
use mm::domain::observability::{ApprovalContext, RestartRequest, ServiceSelector};
use mm::domain::remote::{RemoteMethod, RemoteResult};
use mm::domain::scheduler::ScheduleToggle;

fn pause(schedule: &str) -> RemoteMethod {
    RemoteMethod::SetSchedule(ScheduleToggle {
        schedule: schedule.to_owned(),
        enabled: false,
    })
}

async fn audited(host: &Host, field: &str, value: &str) -> TestResult<Vec<serde_json::Value>> {
    for _ in 0..100 {
        let found = host
            .audit()?
            .into_iter()
            .filter(|record| record["method"] == "set_schedule" && record[field] == value)
            .collect::<Vec<_>>();
        if !found.is_empty() {
            return Ok(found);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(Vec::new())
}

#[tokio::test]
async fn an_operator_pauses_a_schedule_and_the_pause_is_audited() -> TestResult {
    let host = Host::with_alice().await?;
    let RemoteResult::Schedule(schedule) = host
        .ask(BOB, pause("nightly"))
        .await?
        .result(PROMPT)
        .await?
    else {
        return Err("the pause did not answer with the schedule".into());
    };
    assert!(!schedule.enabled);
    assert_eq!(
        schedule.by_hand.map(|by| by.principal).as_deref(),
        Some("bob")
    );
    let succeeded = audited(&host, "result", "succeeded").await?;
    assert_eq!(succeeded.len(), 1);
    assert_eq!(succeeded[0]["principal"], "bob");
    assert_eq!(succeeded[0]["capability"]["action"], "job-run");
    let paused = host
        .audit()?
        .into_iter()
        .find(|record| record["result"] == "schedule-paused")
        .ok_or("the pause left no record of what it paused")?;
    assert_eq!(
        (&paused["principal"], &paused["detail"]["schedule"]),
        (&serde_json::json!("bob"), &serde_json::json!("nightly"))
    );
    Ok(())
}

#[tokio::test]
async fn a_viewer_reads_the_schedules_and_may_not_pause_one() -> TestResult {
    let host = Host::with_alice().await?;
    let (code, message) = host
        .ask(CAROL, pause("nightly"))
        .await?
        .refusal(PROMPT)
        .await?;
    assert_eq!(code, "MM_SECURITY", "{message}");
    assert_eq!(audited(&host, "result", "denied").await?.len(), 1);
    assert_eq!(host.handlers.finished.load(Ordering::SeqCst), 0);
    let RemoteResult::Schedules(schedules) = host
        .ask(CAROL, RemoteMethod::Schedules)
        .await?
        .result(PROMPT)
        .await?
    else {
        return Err("schedules did not answer with schedules".into());
    };
    assert_eq!(schedules.len(), 1);
    assert!(schedules[0].enabled);
    Ok(())
}

#[tokio::test]
async fn a_schedule_the_host_does_not_keep_is_refused_by_name() -> TestResult {
    let host = Host::with_alice().await?;
    let (_, message) = host
        .ask(ALICE, pause("weekly"))
        .await?
        .refusal(PROMPT)
        .await?;
    assert!(message.contains("'weekly'"), "{message}");
    Ok(())
}

#[tokio::test]
async fn a_pause_takes_no_turn_and_goes_ahead_while_a_restart_holds_the_host() -> TestResult {
    let host = Host::with_alice().await?;
    host.handlers.hold_restart.store(true, Ordering::SeqCst);
    let restart = RemoteMethod::Restart(RestartRequest {
        selector: ServiceSelector {
            stack: None,
            module: None,
            service: "web".to_owned(),
            container: None,
        },
        approval: ApprovalContext {
            principal: "bob".to_owned(),
            source: "test".to_owned(),
            approved_high_risk: false,
        },
    });
    let mut restarting = host.ask(BOB, restart).await?;
    host.handlers.entered(1).await?;
    assert!(matches!(
        host.ask(BOB, pause("nightly"))
            .await?
            .result(PROMPT)
            .await?,
        RemoteResult::Schedule(_)
    ));
    host.handlers.hold_restart.store(false, Ordering::SeqCst);
    assert!(matches!(
        restarting.result(PROMPT).await?,
        RemoteResult::Restarted(_)
    ));
    Ok(())
}
