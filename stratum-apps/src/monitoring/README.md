# Monitoring Module

HTTP JSON API and Prometheus metrics for SV2 applications.

This API is not stable yet: endpoints and fields can change or go away between releases. Breaking changes are listed in the release notes.

## API Endpoints

Endpoints returning lists support pagination via `?offset=N&limit=M` query params.

| Endpoint | Description |
|----------|-------------|
| `/swagger-ui` | Swagger UI (interactive API docs) |
| `/api-docs/openapi.json` | OpenAPI specification |
| `/api/v1/health` | Health check: the process answers |
| `/api/v1/state` | Whether the app is ready and, when it is not, why |
| `/api/v1/global` | Global statistics |
| `/api/v1/server` | Server metadata |
| `/api/v1/server/channels` | Server channels (paginated) |
| `/api/v1/clients` | All Sv2 clients metadata (paginated) |
| `/api/v1/clients/{id}` | Single Sv2 client metadata |
| `/api/v1/clients/{id}/channels` | Sv2 client channels (paginated) |
| `/api/v1/sv1/clients` | Sv1 clients (Translator Proxy only, paginated) |
| `/api/v1/sv1/clients/{id}` | Single Sv1 client (Translator Proxy only) |
| `/metrics` | Prometheus metrics |

Server and client endpoints return metadata only (counts, hashrate). Use `/channels` sub-resource for channel details.

## State

`/api/v1/health` answers `ok` for as long as the process runs. `/api/v1/state` tells whether the app is doing its job:

```json
{
  "ready": false,
  "reason": "template_provider_unreachable",
  "message": "cannot connect to the Bitcoin Core IPC socket at /home/user/.bitcoin/node.sock: No such file or directory",
  "since": 1797408000
}
```

- `ready`: the app accepts clients, so that they can mine. `reason` and `message` are `null` then.
- `reason`: a code, the same in every app for the same cause. Codes are added over time, so a client has to expect one it does not know.
- `message`: the reason in words, `null` when there is nothing to add. It can change at any time, so a client should not match on it.
- `since`: when the app became ready, or stopped being ready for this reason, in seconds since the Unix epoch.

| `reason` | Meaning |
|----------|---------|
| `starting` | Connecting, or waiting for the first block template |
| `not_configured` | A setting the app cannot mine without is missing, or cannot be used |
| `template_provider_unreachable` | The Template Provider cannot be reached, or the connection to it was lost |
| `no_server_available` | None of the configured servers can be used for now |
| `listener_failed` | An address the app accepts clients on cannot be opened |
| `internal_error` | A component stopped on an error it could not go on from |

After an error the reason stays until the app is ready again, or until there is another one.

## OpenAPI Schema

The committed `openapi.json` is generated with `monitoring,asic-rs-telemetry` and represents the superset schema used by downstream consumers such as `sv2-ui`. Runtime schemas exposed at `/api-docs/openapi.json` depend on the features used to build each app; apps built without `asic-rs-telemetry` omit miner telemetry fields.

## Traits

Applications implement these traits on their data structures:

- `ServerMonitoring` - For upstream connection info
- `Sv2ClientsMonitoring` - For Sv2 downstream client info (Pool, JDC)
- `Sv1ClientsMonitoring` - For Sv1 downstream client info (Translator Proxy only)

## Usage

```rust
use stratum_apps::monitoring::MonitoringServer;
use std::sync::Arc;

let server = MonitoringServer::new(
    "127.0.0.1:9090".parse()?,
    Some(Arc::new(channel_manager.clone())), // server monitoring
    Some(Arc::new(channel_manager.clone())), // Sv2 clients monitoring
    std::time::Duration::from_secs(15),      // cache refresh interval
)?;

// For Translator, add SV1 monitoring
let server = server.with_sv1_monitoring(Arc::new(sv1_server.clone()))?;

// Create a shutdown signal (any Future that completes when shutdown is needed)
let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
let shutdown_signal = async move {
    shutdown_rx.recv().await.ok();
};

// Spawn monitoring server
tokio::spawn(async move {
    if let Err(e) = server.run(shutdown_signal).await {
        eprintln!("Monitoring server error: {}", e);
    }
});

// Later, trigger shutdown:
// shutdown_tx.send(()).ok();
```

`run` binds the address and serves. An application that has to treat an address it cannot bind as
a startup error calls `bind` first, where the error comes back to it, and `spawn` on the result,
which runs the server in a task until the application shuts down.

`with_app_state` gives the server the `AppState` that `/api/v1/state` reports.

The server keeps the sources it was created with. An application that builds its components anew
while it runs, for instance at every upstream connection, gives the server a
`SharedLock<Option<Arc<_>>>` instead, and puts the current component in it. While that is `None`
the API reports no channels and no clients, so it keeps answering while there is no component to
report from.

## Prometheus Metrics

**System:**
- `sv2_uptime_seconds` - Server uptime

**Server:**
- `sv2_server_channels{channel_type}` - Server channels by type (extended/standard)
- `sv2_server_hashrate_total` - Total server hashrate
- `sv2_server_channel_hashrate{channel_id, user_identity}` - Per-channel hashrate
- `sv2_server_shares_accepted_total{channel_id, user_identity}` - Per-channel shares
- `sv2_server_shares_rejected_total{channel_id, user_identity, error_code}` - Per-channel rejected shares by error code
- `sv2_server_blocks_found_total` - Total blocks found across all current server channels

**Clients:**
- `sv2_clients_total` - Connected client count
- `sv2_client_channels{channel_type}` - Client channels by type (extended/standard)
- `sv2_client_hashrate_total` - Total client hashrate
- `sv2_client_channel_hashrate{client_id, channel_id, user_identity}` - Per-channel hashrate
- `sv2_client_shares_accepted_total{client_id, channel_id, user_identity}` - Per-channel shares
- `sv2_client_shares_rejected_total{client_id, channel_id, user_identity, error_code}` - Per-channel rejected shares by error code
- `sv2_client_blocks_found_total` - Total blocks found across client channels. The pool counts
  every block for its process lifetime, so the total survives the finding channel closing; the
  default `Sv2ClientsMonitoring` implementation, which the JDC uses, sums current channels only

**Sv1 (Translator Proxy only):**
- `sv1_clients_total` - Sv1 client count
- `sv1_hashrate_total` - Sv1 total hashrate
