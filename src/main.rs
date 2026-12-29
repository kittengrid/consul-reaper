use clap::Parser;

use consul_reaper::checkers;
use consul_reaper::checkers::HealthChecker;
use consul_reaper::consul;
use consul_reaper::consul::{HealthCheckEvent, NodeEvent};
use serde_json::json;

use futures::StreamExt;
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, error, info};

const DEFAULT_DELETE_THRESHOLD: usize = 3;

#[cfg(test)]
mod health_check_runner_tests;

async fn perform_health_check<T: HealthChecker + std::fmt::Debug>(
    checker: T,
    health_check_name: &str,
    check_type: &str,
) -> Result<(), checkers::HealthCheckError> {
    info!("Running health check {}: {:?}", health_check_name, checker);
    match checker.check().await {
        Ok(_) => {
            debug!("{} check succeeded for: {}", check_type, health_check_name);
            Ok(())
        }
        Err(e) => {
            error!("{} check failed: {}", check_type, e);
            Err(e)
        }
    }
}

struct HealthCheckRunner {
    task: tokio::task::JoinHandle<()>,
    check: tokio::sync::watch::Sender<consul::HealthCheck>,
}

/// Fast startup retries must not consume the normal failure budget faster.
struct CheckSchedule {
    interval: Duration,
    startup_grace: Duration,
    startup_finished: bool,
    consecutive_failures: usize,
    failure_threshold: usize,
}

impl CheckSchedule {
    fn new(interval_seconds: u64, failure_threshold: usize) -> Self {
        let interval = Duration::from_secs(interval_seconds.max(1));
        let failure_threshold = failure_threshold.max(1);
        Self {
            interval,
            startup_grace: interval
                .saturating_mul(u32::try_from(failure_threshold).unwrap_or(u32::MAX)),
            startup_finished: false,
            consecutive_failures: 0,
            failure_threshold,
        }
    }

    fn record_result(&mut self, passed: bool, elapsed: Duration) -> consul::CheckStatus {
        if passed {
            self.startup_finished = true;
            self.consecutive_failures = 0;
            return consul::CheckStatus::Passing;
        }
        if !self.startup_finished {
            if elapsed < self.startup_grace {
                return consul::CheckStatus::Warning;
            }
            self.startup_finished = true;
            self.consecutive_failures = self.failure_threshold;
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        }
        if self.consecutive_failures >= self.failure_threshold {
            consul::CheckStatus::Critical
        } else {
            consul::CheckStatus::Warning
        }
    }

    fn next_delay(&self) -> Duration {
        if self.startup_finished {
            self.interval
        } else {
            Duration::from_secs(1)
        }
    }
}

#[derive(Debug, Clone)]
enum CheckStatusEvent {
    Registered { check: consul::HealthCheck },
    Upsert { check: consul::HealthCheck },
    Removed { check: consul::HealthCheck },
}

use thiserror::Error;
#[derive(Debug, Clone, Error)]
pub enum Error {
    HealthCheckDefinitionMissing,
    HealthCheckTaskFailed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::HealthCheckDefinitionMissing => write!(f, "Health check definition is missing"),
            Error::HealthCheckTaskFailed(msg) => write!(f, "Health check task failed: {}", msg),
        }
    }
}

impl HealthCheckRunner {
    fn try_new(
        health_check: consul::HealthCheck,
        consul: consul::Consul,
        status_tx: mpsc::UnboundedSender<CheckStatusEvent>,
        delete_threshold: usize,
    ) -> Result<Self, Error> {
        let (check, latest_check) = tokio::sync::watch::channel(health_check.clone());
        let probe = {
            let status_tx = status_tx.clone();
            let mut health_check = health_check.clone();

            if health_check.definition.is_none() {
                error!("Health check definition is None, cannot start task.");
                return Err(Error::HealthCheckDefinitionMissing);
            }

            if matches!(
                health_check.definition.clone().unwrap().check_type(),
                consul::CheckType::Unknown
            ) {
                error!("Script health checks are not supported yet.");
                return Err(Error::HealthCheckTaskFailed(
                    "Script health checks are not supported yet.".to_string(),
                ));
            }

            async move {
                let mut schedule = CheckSchedule::new(
                    health_check
                        .definition
                        .as_ref()
                        .unwrap()
                        .interval_in_seconds(),
                    delete_threshold,
                );
                let started = tokio::time::Instant::now();
                let mut last_reported_status: Option<consul::CheckStatus> = None;

                loop {
                    // Refresh metadata without resetting probe scheduling.
                    health_check = latest_check.borrow().clone();
                    let definition = health_check.definition.clone();
                    if definition.is_none() {
                        error!("Health check definition is None, skipping.");
                        break;
                    }

                    let definition = definition.unwrap();

                    // Probe immediately, then retry startup failures quickly.
                    let result = match definition.check_type() {
                        consul::CheckType::Http => {
                            let checker = checkers::HTTPChecker::from(&definition);
                            perform_health_check(checker, &health_check.name, "HTTP").await
                        }
                        consul::CheckType::Tcp => {
                            let checker = checkers::TCPChecker::from(&definition);
                            perform_health_check(checker, &health_check.name, "TCP").await
                        }
                        _ => {
                            error!("Not implemented: Health check type supported yet.");
                            break;
                        }
                    };
                    health_check
                        .set_status(schedule.record_result(result.is_ok(), started.elapsed()));
                    if health_check.status == consul::CheckStatus::Critical {
                        error!(
                            "Health check {} exhausted its failure grace, marking as critical.",
                            health_check.name
                        );
                    }

                    match consul.register_node(health_check.clone().into()).await {
                        Ok(_) => {
                            debug!(
                                "Health check {} registered successfully.",
                                health_check.name
                            );

                            if last_reported_status.as_ref() != Some(&health_check.status) {
                                if status_tx
                                    .send(CheckStatusEvent::Upsert {
                                        check: health_check.clone(),
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                                last_reported_status = Some(health_check.status.clone());
                            }
                        }
                        Err(e) => {
                            error!(
                                "Failed to register health check {}: {}",
                                health_check.name, e
                            );
                        }
                    }

                    tokio::time::sleep(schedule.next_delay()).await;
                }
            }
        };
        let task = tokio::spawn(async move {
            // Retirement also cancels a pending probe, write or interval sleep.
            tokio::select! {
                biased;
                _ = status_tx.closed() => {},
                _ = probe => {},
            }
        });

        Ok(Self { task, check })
    }

    /// Our own status writes must not create new runners or reset failure grace.
    fn update(&self, check: &consul::HealthCheck) -> bool {
        if self.task.is_finished() || self.check.borrow().definition != check.definition {
            return false;
        }
        self.check.send_replace(check.clone());
        true
    }

    async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

// A bare JoinHandle detaches on drop, including during watcher cancellation.
impl Drop for HealthCheckRunner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct NodeHealthChecker {
    consul: consul::Consul,
    node: consul::Node,
    events_webhook_url: String,
    delete_threshold: usize,
    check_watcher: Option<tokio::task::JoinHandle<()>>,
    node_watcher: Option<tokio::task::JoinHandle<()>>,
}

impl NodeHealthChecker {
    fn new(
        node: consul::Node,
        consul: consul::Consul,
        events_webhook_url: String,
        delete_threshold: usize,
    ) -> Self {
        Self {
            consul,
            node,
            events_webhook_url,
            delete_threshold,
            check_watcher: None,
            node_watcher: None,
        }
    }

    async fn stop(&mut self) {
        // Closing the status receiver signals retirement to the check watcher
        // and every runner. Join them before the node deletion webhook.
        if let Some(watcher) = &mut self.node_watcher {
            watcher.abort();
            let _ = watcher.await;
        }
        if let Some(watcher) = &mut self.check_watcher {
            let _ = watcher.await;
        }
        self.node_watcher = None;
        self.check_watcher = None;
    }

    fn start(&mut self) {
        if self.check_watcher.is_none() {
            let (status_tx, mut status_rx) = mpsc::unbounded_channel::<CheckStatusEvent>();
            let node_name = self.node.name.clone();
            let consul = self.consul.clone();
            let check_watcher = tokio::spawn({
                let delete_threshold = self.delete_threshold;

                async move {
                    // Only this task can install runners. Stop consuming events
                    // before draining, even if a final status echo is ready.
                    let mut runners = HashMap::new();
                    let mut stream = consul.watch_health_checks(&node_name);
                    loop {
                        let event = tokio::select! {
                            biased;
                            _ = status_tx.closed() => break,
                            event = stream.next() => match event {
                                Some(event) => event,
                                None => break,
                            },
                        };
                        match event {
                            HealthCheckEvent::Added(check) => {
                                let check_key = check.key();
                                let _ = status_tx.send(CheckStatusEvent::Registered {
                                    check: check.clone(),
                                });

                                if let Ok(health_checker) = HealthCheckRunner::try_new(
                                    check.clone(),
                                    consul.clone(),
                                    status_tx.clone(),
                                    delete_threshold,
                                ) {
                                    runners.insert(check_key, health_checker);

                                    info!("Healthcheck added: {:?}", check);
                                }
                            }
                            HealthCheckEvent::Removed(check) => {
                                let check_key = check.key();
                                if let Some(runner) = runners.remove(&check_key) {
                                    runner.stop().await;
                                }

                                let _ = status_tx.send(CheckStatusEvent::Removed { check });
                            }
                            HealthCheckEvent::Updated(check) => {
                                let check_key = check.key();
                                let _ = status_tx.send(CheckStatusEvent::Upsert {
                                    check: check.clone(),
                                });

                                if runners
                                    .get(&check_key)
                                    .is_some_and(|runner| runner.update(&check))
                                {
                                    continue;
                                }
                                if let Some(runner) = runners.remove(&check_key) {
                                    runner.stop().await;
                                }

                                if let Ok(health_checker) = HealthCheckRunner::try_new(
                                    check.clone(),
                                    consul.clone(),
                                    status_tx.clone(),
                                    delete_threshold,
                                ) {
                                    runners.insert(check_key, health_checker);

                                    info!("Healthcheck definition updated: {:?}", check);
                                }
                            }
                            HealthCheckEvent::Error(err) => {
                                error!("Error watching check: {}", err);
                            }
                        }
                    }
                    for runner in runners.into_values() {
                        runner.stop().await;
                    }
                }
            });

            let node_watcher = tokio::spawn({
                let node = self.node.clone();
                let consul = self.consul.clone();
                let service_webhook_url = webhook_url(&self.events_webhook_url, "service");

                async move {
                    let client = reqwest::Client::new();
                    let mut check_statuses: HashMap<String, consul::CheckStatus> = HashMap::new();
                    let mut last_network_status: Option<&'static str> = None;

                    while let Some(event) = status_rx.recv().await {
                        match event {
                            CheckStatusEvent::Registered { check } => {
                                let check_name = check.key();
                                info!("health check registered: {}", check_name);
                                if should_notify_service(&check) {
                                    notify_service_registered(
                                        &client,
                                        &service_webhook_url,
                                        &check,
                                    )
                                    .await;
                                }
                                continue;
                            }
                            CheckStatusEvent::Upsert { check } => {
                                let check_name = check.key();
                                let status = check.status.clone();
                                info!("health status for: {} is {}", check_name, status);
                                check_statuses.insert(check_name, status);
                                if should_notify_service(&check) {
                                    notify_service_status_changed(
                                        &client,
                                        &service_webhook_url,
                                        &check,
                                    )
                                    .await;
                                }
                            }
                            CheckStatusEvent::Removed { check } => {
                                let check_name = check.key();
                                info!("health check removed: {}", check_name);
                                check_statuses.remove(&check_name);
                                if should_notify_service(&check) {
                                    notify_service_deleted(&client, &service_webhook_url, &check)
                                        .await;
                                }
                            }
                        }

                        if check_statuses.is_empty() {
                            continue;
                        }

                        let network_status = if check_statuses
                            .values()
                            .all(|status| *status == consul::CheckStatus::Critical)
                        {
                            "unhealthy"
                        } else {
                            "healthy"
                        };

                        if last_network_status == Some(network_status) {
                            info!("Node {} status unchanged: {}", node.name, network_status);
                            continue;
                        }

                        if network_status == "unhealthy" {
                            match consul.deregister_node(node.clone().into()).await {
                                Ok(_) => {
                                    info!(
                                        "Node {} deregistered because all health checks are critical.",
                                        node.name
                                    );
                                    // Do not wait for the catalog watch to catch up.
                                    return;
                                }
                                Err(e) => {
                                    error!(
                                        "Failed to deregister unhealthy node {}: {}",
                                        node.name, e
                                    );
                                    continue;
                                }
                            }
                        }

                        info!("Node {} status changed: {}", node.name, network_status);
                        last_network_status = Some(network_status);
                    }
                }
            });

            self.check_watcher = Some(check_watcher);
            self.node_watcher = Some(node_watcher);
        }
    }
}

impl Drop for NodeHealthChecker {
    fn drop(&mut self) {
        // The parent watch may itself be cancelled or replace a map entry.
        for watcher in [&self.node_watcher, &self.check_watcher]
            .into_iter()
            .flatten()
        {
            watcher.abort();
        }
    }
}

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    #[arg(long, env, default_value = "http://localhost:8500")]
    consul_http_addr: String,

    #[arg(long, env)]
    wg_network: String,

    #[arg(long, env)]
    events_webhook_url: String,

    #[arg(long, env, default_value_t = DEFAULT_DELETE_THRESHOLD)]
    delete_threshold: usize,
}

fn webhook_url(base_url: &str, path: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    let base_url = base_url
        .strip_suffix("/node")
        .or_else(|| base_url.strip_suffix("/service"))
        .unwrap_or(base_url);

    format!("{}/{}", base_url, path.trim_start_matches('/'))
}

fn should_notify_service(check: &consul::HealthCheck) -> bool {
    check
        .service_id()
        .is_some_and(|service_id| !service_id.is_empty())
        && check
            .service_meta()
            .is_some_and(|meta| meta.get("id").is_some_and(|id| !id.is_empty()))
}

fn network_status_from_check_status(status: &consul::CheckStatus) -> &'static str {
    match status {
        consul::CheckStatus::Passing => "healthy",
        consul::CheckStatus::Warning | consul::CheckStatus::Critical => "unhealthy",
    }
}

fn service_payload(check: &consul::HealthCheck, network_status: &str) -> serde_json::Value {
    json!({
        "node": check.node(),
        "check": {
            "id": check.key(),
            "name": check.name.clone(),
            "status": check.status.clone(),
        },
        "network_status": network_status,
        "service": {
            "id": check.service_id(),
            "name": check.service_name(),
            "meta": check.service_meta(),
        }
    })
}

async fn notify_service_registered(
    client: &reqwest::Client,
    service_webhook_url: &str,
    check: &consul::HealthCheck,
) {
    if let Err(e) = client
        .patch(service_webhook_url)
        .json(&service_payload(check, "registered"))
        .send()
        .await
    {
        error!(
            "Failed to notify service registration webhook for {}: {}",
            check.key(),
            e
        );
    } else {
        info!("Service registration webhook notified for {}", check.key());
    }
}

async fn notify_service_status_changed(
    client: &reqwest::Client,
    service_webhook_url: &str,
    check: &consul::HealthCheck,
) {
    if let Err(e) = client
        .patch(service_webhook_url)
        .json(&service_payload(
            check,
            network_status_from_check_status(&check.status),
        ))
        .send()
        .await
    {
        error!(
            "Failed to notify service status webhook for {}: {}",
            check.key(),
            e
        );
    } else {
        info!("Service status webhook notified for {}", check.key());
    }
}

async fn notify_service_deleted(
    client: &reqwest::Client,
    service_webhook_url: &str,
    check: &consul::HealthCheck,
) {
    if let Err(e) = client
        .delete(service_webhook_url)
        .json(&service_payload(
            check,
            network_status_from_check_status(&check.status),
        ))
        .send()
        .await
    {
        error!(
            "Failed to notify service deletion webhook for {}: {}",
            check.key(),
            e
        );
    } else {
        info!("Service deletion webhook notified for {}", check.key());
    }
}

async fn notify_node_deleted(client: &reqwest::Client, node_webhook_url: &str, node_name: &str) {
    if let Err(e) = client
        .delete(node_webhook_url)
        .json(&json!({
            "node": node_name,
        }))
        .send()
        .await
    {
        error!(
            "Failed to notify node deletion webhook for {}: {}",
            node_name, e
        );
    } else {
        info!("Node deletion webhook notified for {}", node_name);
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 10)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    let args = Args::parse();

    info!("Consul address: {}", args.consul_http_addr);
    let consul = consul::Consul::from_url(&args.consul_http_addr)?;

    info!("Starting Consul Node Reaper...");

    let node_task = tokio::spawn({
        let consul = consul.clone();
        let webhook_client = reqwest::Client::new();

        async move {
            let mut node_health_checkers = HashMap::new();
            let mut stream = consul.watch_nodes(
                &("Meta.external_probe == \"true\" and Meta.wg_network == \"".to_string()
                    + &args.wg_network
                    + "\""),
            );

            while let Some(event) = stream.next().await {
                match event {
                    NodeEvent::Added(node) => {
                        info!("Node added {:?}", node);

                        let mut node_health_checker = NodeHealthChecker::new(
                            node.clone(),
                            consul.clone(),
                            args.events_webhook_url.clone(),
                            args.delete_threshold,
                        );
                        node_health_checker.start();

                        node_health_checkers.insert(node.name.clone(), node_health_checker);
                    }
                    NodeEvent::Removed(node) => {
                        info!("Node removed {:?}", node);

                        if let Some(mut node_health_checker) =
                            node_health_checkers.remove(&node.name)
                        {
                            node_health_checker.stop().await;
                        }

                        notify_node_deleted(
                            &webhook_client,
                            &webhook_url(&args.events_webhook_url, "node"),
                            &node.name,
                        )
                        .await;
                    }
                    NodeEvent::Updated(node) => {
                        info!("Node updated: {:?}", node);
                    }
                    NodeEvent::Error(err) => {
                        error!("Error watching nodes: {}", err);
                    }
                }
            }
        }
    });

    node_task.await?;

    Ok(())
}
