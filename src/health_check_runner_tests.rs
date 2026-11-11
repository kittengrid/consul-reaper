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
