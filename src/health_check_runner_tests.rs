use super::*;
use std::time::Duration;

async fn first_probe(http_status: Option<usize>, expected_status: consul::CheckStatus) {
    let mut server = mockito::Server::new_async().await;
    let probe = if let Some(status) = http_status {
        Some(
            server
                .mock("GET", "/ready")
                .with_status(status)
                .expect(1)
                .create_async()
                .await,
        )
    } else {
        None
    };
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut definition = json!({"Interval": "60s", "Timeout": "1s"});
    if http_status.is_some() {
        definition["HTTP"] = json!(format!("{}/ready", server.url()));
    } else {
        definition["TCP"] = json!(tcp.local_addr().unwrap().to_string());
    }
    let registration = server
        .mock("PUT", "/v1/catalog/register")
        .match_body(mockito::Matcher::PartialJson(json!({
            "Node": "test-node",
            "Check": {"Status": expected_status, "CheckID": "ready"}
        })))
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let check = serde_json::from_value(json!({
        "Node": "test-node", "CheckID": "ready", "Name": "ready",
        "Status": "critical", "ModifyIndex": 1, "Definition": definition
    }))
    .unwrap();
    let consul = consul::Consul::from_url(&server.url()).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut runner = HealthCheckRunner::try_new(check, consul, tx, 3).unwrap();

    // A 60-second interval must not delay the initial probe or catalog update.
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await;
    if !matches!(&event, Ok(Some(CheckStatusEvent::Upsert { check })) if check.status == expected_status)
    {
        runner.stop();
        panic!("Expected immediate {expected_status:?} update, got {event:?}");
    }
    let Some(CheckStatusEvent::Upsert { mut check }) = event.unwrap() else {
        unreachable!();
    };
    let task_id = runner.task.id();
    // Echoes of our own status writes and metadata-only updates keep the task.
    check.set_service_meta(HashMap::from([("id".into(), "new-metadata".into())]));
    assert!(runner.update(&check));
    assert_eq!(runner.task.id(), task_id);
    assert_eq!(runner.check.borrow().service_meta(), check.service_meta());
    let mut changed = check.clone();
    changed.definition = Some(
        serde_json::from_value(json!({
            "Interval": "20s", "Timeout": "1s", "HTTP": format!("{}/other", server.url())
        }))
        .unwrap(),
    );
    assert!(
        !runner.update(&changed),
        "definition changes require a replacement"
    );
    // Subsequent probes still wait: there must be no tight polling loop.
    tokio::time::sleep(Duration::from_millis(100)).await;
    runner.stop();
    registration.assert_async().await;
    if let Some(probe) = probe {
        probe.assert_async().await;
    }
}

#[tokio::test]
async fn http_passes_immediately_after_one_success() {
    first_probe(Some(200), consul::CheckStatus::Passing).await;
}

#[tokio::test]
async fn tcp_passes_immediately_after_one_success() {
    first_probe(None, consul::CheckStatus::Passing).await;
}

#[tokio::test]
async fn failed_first_probe_does_not_advertise_passing() {
    first_probe(Some(503), consul::CheckStatus::Warning).await;
}

#[test]
fn startup_retries_keep_the_full_time_based_grace() {
    let mut schedule = CheckSchedule::new(10, 3);
    for second in 0..30 {
        assert_eq!(
            schedule.record_result(false, Duration::from_secs(second)),
            consul::CheckStatus::Warning
        );
        assert_eq!(schedule.next_delay(), Duration::from_secs(1));
    }
    assert_eq!(
        schedule.record_result(false, Duration::from_secs(30)),
        consul::CheckStatus::Critical
    );
    assert_eq!(schedule.next_delay(), Duration::from_secs(10));
    // A single later success still recovers the service.
    assert_eq!(
        schedule.record_result(true, Duration::from_secs(40)),
        consul::CheckStatus::Passing
    );
}

#[test]
fn success_restores_normal_interval_and_consecutive_failure_policy() {
    let mut schedule = CheckSchedule::new(10, 3);
    assert_eq!(
        schedule.record_result(false, Duration::ZERO),
        consul::CheckStatus::Warning
    );
    assert_eq!(
        schedule.record_result(true, Duration::from_secs(1)),
        consul::CheckStatus::Passing
    );
    assert_eq!(schedule.next_delay(), Duration::from_secs(10));
    for second in [11, 21] {
        assert_eq!(
            schedule.record_result(false, Duration::from_secs(second)),
            consul::CheckStatus::Warning
        );
    }
    assert_eq!(
        schedule.record_result(false, Duration::from_secs(31)),
        consul::CheckStatus::Critical
    );
    assert_eq!(
        schedule.record_result(true, Duration::from_secs(41)),
        consul::CheckStatus::Passing
    );
    assert_eq!(
        schedule.record_result(false, Duration::from_secs(51)),
        consul::CheckStatus::Warning
    );
}

#[test]
fn zero_interval_and_threshold_cannot_create_a_busy_loop() {
    let mut schedule = CheckSchedule::new(0, 0);
    assert_eq!(schedule.next_delay(), Duration::from_secs(1));
    assert_eq!(
        schedule.record_result(false, Duration::ZERO),
        consul::CheckStatus::Warning
    );
    assert_eq!(
        schedule.record_result(false, Duration::from_secs(1)),
        consul::CheckStatus::Critical
    );
    assert_eq!(schedule.next_delay(), Duration::from_secs(1));
}

#[tokio::test]
async fn startup_failure_retries_in_one_second_then_returns_to_normal_interval() {
    let mut server = mockito::Server::new_async().await;
    let failed = server
        .mock("GET", "/ready")
        .with_status(503)
        .expect(1)
        .create_async()
        .await;
    let registration = server
        .mock("PUT", "/v1/catalog/register")
        .with_status(200)
        .expect(2)
        .create_async()
        .await;
    let check = serde_json::from_value(json!({
        "Node": "test-node", "CheckID": "ready", "Name": "ready",
        "Status": "critical", "ModifyIndex": 1,
        "Definition": {"Interval": "60s", "Timeout": "1s", "HTTP": format!("{}/ready", server.url())}
    })).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut runner = HealthCheckRunner::try_new(
        check,
        consul::Consul::from_url(&server.url()).unwrap(),
        tx,
        3,
    )
    .unwrap();
    let Some(CheckStatusEvent::Upsert { check }) =
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
    else {
        panic!("missing failure update")
    };
    assert_eq!(check.status, consul::CheckStatus::Warning);
    // A status echo must neither restart the timer nor trigger another probe.
    assert!(runner.update(&check));
    failed.assert_async().await;
    failed.remove_async().await;
    let healthy = server
        .mock("GET", "/ready")
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let Some(CheckStatusEvent::Upsert { check }) =
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
    else {
        panic!("missing success update")
    };
    assert_eq!(check.status, consul::CheckStatus::Passing);
    assert!(runner.update(&check));
    // Wait past the startup cadence: a third probe would fail the expectations.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    runner.stop();
    healthy.assert_async().await;
    registration.assert_async().await;
}
