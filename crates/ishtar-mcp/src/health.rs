//! EXT-03 health checking for external MCP servers.
//!
//! One pass lists every server and:
//!
//! - skips `disabled` servers entirely (no probes, no reconnects);
//! - probes `connected` servers with a bounded `tools/list`; a
//!   failure drops the client and marks the server `failed` with a
//!   scrubbed `last_error` (single guarded transition + event);
//! - reconnects `failed` / `needs_auth` / stuck-`connecting`
//!   servers (full connect flow, so HTTP URLs are SSRF-revalidated
//!   on every attempt): success lands at `connected`, auth-shaped
//!   failures stay at `needs_auth`, other failures stay `failed`.
//!
//! [`spawn_health_loop`] runs one pass every 60 s for the life of
//! the process (spawned by the composition root).

use std::sync::Arc;
use std::time::Duration;

use ishtar_core::ports::McpServerStatus;

use crate::manager::McpManager;

/// Production health interval.
pub const HEALTH_INTERVAL: Duration = Duration::from_secs(60);

impl McpManager {
    /// One health pass over every configured server.
    pub async fn health_check_once(&self) {
        let servers = match self.list().await {
            Ok(servers) => servers,
            Err(_) => return,
        };
        for server in servers {
            match server.status {
                McpServerStatus::Disabled => {
                    // Disabled stays disabled: no probe, no reconnect.
                }
                McpServerStatus::Connected => match self.live_client(server.id).await {
                    Some(client) => {
                        if let Err(error) = client.probe().await {
                            self.mark_failed(server.id, &error.message).await;
                        }
                    }
                    None => {
                        // Connected on paper but no live client
                        // (e.g. state rebuilt): fail it; the next
                        // pass reconnects.
                        self.mark_failed(server.id, "health check failed: not connected")
                            .await;
                    }
                },
                McpServerStatus::Failed | McpServerStatus::NeedsAuth => {
                    if self.claim_for_reconnect(server.id).await {
                        let _ = self.connect_claimed(server.id).await;
                    }
                }
                McpServerStatus::Connecting => {
                    // Stuck claim (a connect died mid-flight): fail
                    // it; the next pass reconnects.
                    self.mark_failed(server.id, "connect did not complete")
                        .await;
                }
            }
        }
    }
}

/// Spawn the production 60 s health loop.
pub fn spawn_health_loop(manager: Arc<McpManager>) {
    spawn_health_loop_with_interval(manager, HEALTH_INTERVAL);
}

/// Spawn a health loop with a custom interval (tests).
pub fn spawn_health_loop_with_interval(manager: Arc<McpManager>, interval: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        // First tick is immediate for `interval()`; skip it so
        // startup does not race the initial connect pass.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            manager.health_check_once().await;
        }
    });
}
