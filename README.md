# consul-reaper

`consul-reaper` watches Consul nodes and health checks, runs external probe checks itself, updates Consul with the latest health check status, emits node-level webhook events when a node transitions between `healthy` and `unhealthy`, and deregisters nodes that keep failing beyond a configured threshold.

## What it does

For each matching node in Consul:

1. watches the node's health checks
2. starts a Tokio task per health check to execute the probe periodically
3. writes probe results back to Consul
4. aggregates all check states for that node
5. sends service webhooks when individual service/check status changes
6. sends a node webhook when the node's derived network status changes
7. sends a delete webhook and cleans up when a node is removed
8. deregisters a node from Consul only when all tracked checks for that node are critical

The current node webhook payload is:

```json
{
  "node": "node-name",
  "network_status": "healthy"
}
```

or:

```json
{
  "node": "node-name",
  "network_status": "unhealthy"
}
```

The node status webhook is sent with an HTTP `POST` to `<events_webhook_url>/node`.

When a node is removed, a delete webhook is sent with an HTTP `DELETE` to `<events_webhook_url>/node` using this payload:

```json
{
  "node": "node-name"
}
```

Service status changes are sent with an HTTP `PATCH` to `<events_webhook_url>/service`, and service removals are sent with an HTTP `DELETE` to `<events_webhook_url>/service` using this payload:

```json
{
  "node": "node-name",
  "check": {
    "id": "service:api",
    "name": "Service 'api' check",
    "status": "passing"
  },
  "service": {
    "id": "api-1",
    "name": "api",
    "meta": {
      "id": "service-uuid"
    }
  }
}
```

---

## High-level architecture

There are three main moving parts:

- **Consul node watcher**: discovers matching nodes
- **Per-node health check watcher**: tracks health checks attached to one node
- **Per-health-check runner**: executes the actual HTTP/TCP check loop

On top of that, each node has a **node status aggregator task** that reacts to health check status changes and decides whether the node is currently `healthy` or `unhealthy`.

## Tokio tasks

At runtime, the application starts these classes of tasks:

### 1. Main node watcher task
Started in `main()`.

Responsibility:
- subscribe to matching Consul nodes using `consul.watch_nodes(...)`
- create a `NodeHealthChecker` for each newly added node

This stream is asynchronous, but internally the Consul client currently polls Consul every 1 second to detect changes.

### 2. Per-node check watcher task
Started by `NodeHealthChecker::start()`.

Responsibility:
- subscribe to `watch_health_checks(node_name)` for a single node
- react to:
  - `HealthCheckEvent::Added`
  - `HealthCheckEvent::Updated`
  - `HealthCheckEvent::Removed`
- create/replace/stop health check runner tasks as needed
- forward health check status changes into the node-local status channel

### 3. Per-node status aggregator task
Also started by `NodeHealthChecker::start()`.

Responsibility:
- receive `CheckStatusEvent`s over a Tokio `mpsc` channel
- maintain an in-memory map of `check_name -> CheckStatus`
- derive the node's `network_status`
- send webhook notifications only when the node status changes

This task is fully event-driven. There is no `sleep()` loop at the node aggregation layer anymore.

### 4. Per-health-check runner task
Started by `HealthCheckRunner::try_new(...)`.

Responsibility:
- execute one Consul health check repeatedly at its configured interval
- convert probe results into Consul `CheckStatus`
- update the check in Consul
- emit a status event when the check status changes
- mark the check critical if failures exceed the configured threshold

There is one such task per active health check.

---

## Event flow

## 1. Node discovery

In `main()`, the application watches only nodes that match:

```text
Meta.external_probe == "true" and Meta.wg_network == "<wg_network>"
```

When a matching node is added:

- a `NodeHealthChecker` is created
- `NodeHealthChecker::start()` spawns the per-node tasks

## 2. Health check discovery

For each node, `watch_health_checks(node_name)` yields health check lifecycle events.

### Added
When a health check is added:

- registration is pushed into the node status channel as `CheckStatusEvent::Registered` (not a completed probe result)
- a new `HealthCheckRunner` task is started for that check
- the per-node check watcher owns the runner, keyed by check ID

### Updated
When a health check is updated:

- the latest Consul status is pushed into the node status channel
- status-only and metadata-only updates keep the existing runner, startup deadline, and failure counter
- metadata is refreshed for subsequent probe publications without interrupting the timer
- only a changed check definition (URL/address, interval, timeout, or type), or an already-finished task, replaces the runner

In particular, the runner's own Consul status writes do not trigger new immediate probes.

### Removed
When a health check is removed:

- the runner is cancelled and joined before the watcher processes another event
- the check is removed from the node-local status map via `CheckStatusEvent::Removed`

## 3. Health check execution

Each `HealthCheckRunner` loops forever:

1. read the health check definition
2. execute the probe immediately
3. update local health status (one successful probe marks the check passing)
4. register the updated health check back into Consul
5. if the check status changed, emit an event to the node aggregator
6. wait 1 second between startup failures, otherwise wait the configured interval

Supported check types:

- `HTTP`
- `TCP`

Unsupported today:

- script checks
- unknown check types

---

## Health check execution details

The probe logic lives in `src/checkers.rs`.

### HTTP checks

`HTTPChecker`:
- builds a `reqwest::Client` with the configured timeout
- sends a `GET` to the check URL
- returns success only for HTTP success status codes

### TCP checks

`TCPChecker`:
- tries to open a TCP connection to the configured address
- wraps the connection attempt in a Tokio timeout

### Probe scheduling

The first probe runs immediately when a runner starts, including when a check definition changes. Until the first success, failed startup probes retry 1 second after the previous probe and catalog update complete. One success publishes `passing` immediately and switches to the configured interval.

Fast startup retries have a time-based grace period of `interval × delete_threshold` (30 seconds for a 10-second interval and the default threshold of 3). Failed probes remain `warning` during this window, not `passing`. A failed probe at or after the deadline becomes `critical` and subsequent probes use the normal interval. An in-flight probe is still bounded by its configured timeout; the grace deadline does not cancel probes. A successful probe at any point recovers the check.

Intervals and failure thresholds are clamped to at least 1, avoiding busy loops. Status-only updates do not reset the startup deadline.

The interval comes from the Consul check definition:

- `Definition.Interval`

If parsing fails, the Consul helper falls back to its internal default interval.

### Failure threshold

A check is not marked critical on the first failure.

After the first successful probe, the runner maintains a consecutive failure counter. Before that success, startup uses the time-based grace period described above. The threshold is configurable with `--delete-threshold` and defaults to:

```text
3
```

Behavior:

- success => status becomes `passing`, failure counter resets to `0`
- failure => failure counter increments
- after `delete_threshold` consecutive failures => status becomes `critical`
- after more than `delete_threshold` consecutive failures => the check stays `critical`

With the default value `3`:

- 3 consecutive failures => check becomes `critical`
- 4+ consecutive failures => check remains `critical`

This dampens transient failures. The node is deregistered only when all tracked checks for that node are critical.

---

## How node status is derived

The node-local aggregator maintains:

```text
HashMap<String, CheckStatus>
```

where the key is the health check name.

### Current rule

A node is considered:

- **`unhealthy`** if **all** known checks are `critical`
- **`healthy`** otherwise

If there are no known checks yet, no webhook is sent.

### Why this is event-driven now

Previously, node status was recomputed in a loop with a 10-second sleep. That design had two drawbacks:

- up to 10 seconds of delay before emitting a state change
- periodic work even when nothing changed

The current design removes that polling loop.

Now:

- health check runners emit status changes immediately
- the node aggregator reacts immediately
- webhooks are sent on transitions only

---

## How webhook notifications are controlled

The node aggregator keeps:

```text
last_network_status: Option<&'static str>
```

After every incoming check event:

1. recompute node status
2. compare with `last_network_status`
3. if unchanged, do nothing
4. if changed, send webhook and update `last_network_status`

This prevents duplicate notifications when repeated probe results produce the same effective node state.

---

## Consul interaction model

There are two distinct Consul interaction paths:

### 1. Watching
The project exposes:

- `watch_nodes(filter)`
- `watch_health_checks(node_name)`

These return asynchronous streams, but they are currently implemented by repeatedly polling Consul and diffing results internally.

So from the application's point of view the API is async and stream-based, but under the hood it still uses periodic polling against Consul.

### 2. Writing check status
After each probe iteration, the runner calls:

- `consul.register_node(health_check.clone().into())`

This updates Consul with the latest health check state.

### 3. Deregistering unhealthy nodes
The per-node aggregator deregisters a node only when every tracked check for that node is `critical`:

- `consul.deregister_node(node.clone().into())`

After a successful deregistration the status aggregator exits immediately. Closing its status channel cancels the check watch and probes, even if the catalog still returns the old checks. A failed deregistration does not stop monitoring.

When the main node watcher observes removal (whether initiated by the reaper or another client), it waits for both per-node tasks to finish before sending the delete webhook. An address can be reused by a different node, so a late status update must not restart a probe for the old node.

---

## Important in-memory state

### Runner ownership

Each check watcher owns its own `HashMap<String, HealthCheckRunner>`. The watcher stops accepting events before cancelling and joining the runners. No other task can insert a runner during cleanup. Dropping a runner also aborts its task so cancellation cannot detach a background probe.

### Node status channel

Each node creates an unbounded Tokio channel:

```rust
mpsc::unbounded_channel::<CheckStatusEvent>()
```

This channel carries status events from:
- the health check watcher
- the health check runner tasks

to:
- the node status aggregator

### `CheckStatusEvent`

Two event types exist:

- `Upsert { check }`
- `Removed { check }`

The full check is carried so service webhook payloads can include service ID, name, and Consul service meta.

---

## Current lifecycle example

Imagine a node with two checks:

- `http-api`
- `tcp-wireguard`

### Startup
- node is discovered
- node watcher task starts
- check watcher task sees two checks added
- two health check runners are spawned
- current check states are inserted into the node status map
- if at least one check is not critical, node becomes `healthy`
- webhook is sent once with `network_status=healthy`

### One check starts failing
- `http-api` fails once, then twice
- still not critical yet because threshold is 3
- node status may remain `healthy`

### Third consecutive failure
- `http-api` becomes `critical`
- runner emits `Upsert(http-api, critical)`
- aggregator recomputes node status
- if `tcp-wireguard` is still passing, node remains `healthy`
- no webhook is sent because effective node state did not change

### All checks critical
- `tcp-wireguard` also becomes `critical`
- aggregator now sees all checks critical
- node transitions to `unhealthy`
- webhook is sent once with `network_status=unhealthy`

### Recovery
- one check becomes `passing`
- aggregator recomputes immediately
- node transitions back to `healthy`
- webhook is sent once with `network_status=healthy`

### All services fail
- each check reaches the configured threshold and becomes `critical`
- when all tracked checks are critical, the node aggregator deregisters the node from Consul
- the node watcher later observes `NodeEvent::Removed`
- the node-local tasks are stopped
- a `DELETE` webhook is sent with the node name

---

## CLI / environment variables

The binary accepts these arguments, all of which can also be provided via environment variables because of Clap's `env` support:

### `--consul-http-addr`
Default:

```text
http://localhost:8500
```

### `--wg-network`
Used in the Consul node filter.

### `--events-webhook-url`
The base URL that receives events. Node events are sent to `/node`; service events are sent to `/service`.

### `--delete-threshold`
Default:

```text
3
```

A check becomes `critical` after this many consecutive failures. The node is deregistered from Consul only when all tracked checks for that node are critical.

Example:

```bash
cargo run -- \
  --consul-http-addr http://localhost:8500 \
  --wg-network prod-eu \
  --events-webhook-url https://example.com/events \
  --delete-threshold 3
```

---

## Limitations / current behavior to be aware of

### 1. Watch streams are async but internally poll Consul
Node and health check watches are implemented as streams over internal polling/diffing, currently at a 1-second cadence.

### 2. Health check definition changes restart runner tasks
A changed definition cancels and joins the old runner before starting its replacement. Status and metadata updates alone preserve the running probe and its schedule.

### 3. Only HTTP and TCP probes are supported
Script-based checks are explicitly unsupported.

### 4. Empty check set does not emit a node state
If all checks disappear, the node aggregator simply keeps waiting and does not send a webhook for an "unknown" or empty state.

### 5. Node deletion happens only when all checks are critical
The current behavior is intentionally split:
- at `delete_threshold` consecutive failures, each failing check becomes `critical`
- the node is deregistered only when all tracked checks for that node are `critical`

### 6. Channel is unbounded
The per-node `mpsc` channel is unbounded. That is simple and effective here, but it is still worth remembering if event volume grows significantly.

---

## Source map

- `src/main.rs`
  - application orchestration
  - Tokio task creation
  - node aggregation
  - webhook sending
- `src/checkers.rs`
  - HTTP and TCP probe implementations
- `src/consul.rs`
  - Consul client
  - node and health check watch streams
  - Consul models and serialization

---

## Summary

`consul-reaper` is effectively an event-driven health orchestration loop around Consul:

- discover nodes
- discover checks
- run probes
- write status back to Consul
- aggregate per-node state
- emit webhooks on transitions
- deregister persistently failing nodes
- emit delete webhooks on node removal

The most important design point is that **node status propagation is now event-driven**: health check changes are pushed through Tokio channels and webhooks are emitted immediately when the effective node state changes.
