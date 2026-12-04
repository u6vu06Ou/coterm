//! Global paid-account usage HUD composition (Claude 5h/7d + Codex 7d).
//!
//! [`coterm_terminal::usage_monitor::UsageMonitor`] owns the 10s poll of the
//! local Claude/Codex files and the throttled OAuth refresh. This module wires
//! it into the desktop shell: `usage:get` answers the current snapshot, every
//! change is republished on the shared event bus (`usage:changed` towards the
//! Tauri renderer, `usageChanged` towards the web `/live` socket), and the live
//! socket hydrates new connections through [`coterm_web::live_socket::UsageAccessor`].
//! Tokens stay inside the terminal crate's metadata-only HTTP adapter; nothing
//! here logs or serializes credentials.

use std::sync::Arc;

use coterm_contracts::{ErrorEnvelope, dto::UsageSnapshot};
use coterm_core::{AppEventBus, EventChannel};
use coterm_terminal::usage_monitor::{UsageChanged, UsageMonitor, UsageMonitorOptions};
use coterm_web::live_socket::UsageAccessor;
use serde_json::Value;

use crate::CommandRouter;

/// Shared monitor handle: the command handler, the web live accessor, and the
/// Tauri managed state all borrow the same snapshot. Dropping the last handle
/// stops the polling worker.
pub struct DesktopUsageMonitor {
    monitor: UsageMonitor,
}

impl DesktopUsageMonitor {
    pub fn snapshot(&self) -> UsageSnapshot {
        self.monitor.get_snapshot()
    }

    #[cfg(test)]
    fn tick(&self) {
        self.monitor.tick();
    }
}

impl UsageAccessor for DesktopUsageMonitor {
    fn get(&self) -> Value {
        serde_json::to_value(self.monitor.get_snapshot()).unwrap_or(Value::Null)
    }
}

/// Publishes every changed snapshot onto the shared bus, preserving the exact
/// `UsageSnapshot` wire payload the Electron monitor emitted.
pub fn usage_change_publisher(events: &AppEventBus) -> Arc<UsageChanged> {
    let events = events.clone();
    Arc::new(move |snapshot: &UsageSnapshot| {
        let payload = serde_json::to_value(snapshot).unwrap_or(Value::Null);
        events.emit(EventChannel::UsageChanged, payload);
    })
}

fn register_usage_get(
    router: &CommandRouter,
    usage: &Arc<DesktopUsageMonitor>,
) -> Result<(), ErrorEnvelope> {
    let usage = Arc::clone(usage);
    router.register("usage:get", move |_input| {
        let usage = Arc::clone(&usage);
        async move {
            serde_json::to_value(usage.snapshot())
                .map_err(|error| ErrorEnvelope::new("USAGE_SNAPSHOT_FAILED", error.to_string()))
        }
    })
}

/// Start the production monitor and register `usage:get`. The caller keeps the
/// returned handle alive as managed state and shares it with the web host.
pub fn install_usage_monitor(
    router: &CommandRouter,
    events: &AppEventBus,
) -> Result<Arc<DesktopUsageMonitor>, ErrorEnvelope> {
    let mut monitor = UsageMonitor::new(UsageMonitorOptions::new(usage_change_publisher(events)));
    monitor.start();
    let usage = Arc::new(DesktopUsageMonitor { monitor });
    register_usage_get(router, &usage)?;
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use coterm_terminal::usage_monitor::{UsageHttpClient, UsageHttpResponse};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    struct OfflineHttp;

    impl UsageHttpClient for OfflineHttp {
        fn get_usage(
            &self,
            _endpoint: &str,
            _bearer_token: &str,
        ) -> Result<UsageHttpResponse, String> {
            Err("offline test: no network".to_owned())
        }
    }

    fn fixture_usage(dir: &Path, events: &AppEventBus) -> Arc<DesktopUsageMonitor> {
        let mut options = UsageMonitorOptions::new(usage_change_publisher(events));
        options.claude_cache_path = dir.join("usage-cache.json");
        options.claude_credentials_path = dir.join(".credentials.json");
        options.codex_sessions_root = dir.join("codex-sessions");
        options.codex_auth_path = dir.join("auth.json");
        options.http = Arc::new(OfflineHttp);
        options.interval = Duration::from_secs(3600);
        Arc::new(DesktopUsageMonitor {
            monitor: UsageMonitor::new(options),
        })
    }

    fn write_claude_cache(dir: &Path) {
        std::fs::write(
            dir.join("usage-cache.json"),
            serde_json::to_vec(&json!({"rate_limits": {
                "five_hour": {"used_percentage": 42, "resets_at": 1_900_000_100},
                "seven_day": {"used_percentage": "63.5", "resets_at": 1_900_000_200}
            }}))
            .expect("serialize fixture"),
        )
        .expect("write Claude cache fixture");
        std::fs::write(
            dir.join(".credentials.json"),
            serde_json::to_vec(&json!({"claudeAiOauth": {
                "accessToken": "test-token",
                "expiresAt": 4_000_000_000_000_i64
            }}))
            .expect("serialize credentials fixture"),
        )
        .expect("write Claude credentials fixture");
        std::fs::write(
            dir.join("auth.json"),
            serde_json::to_vec(&json!({"tokens": {"refresh_token": "test-refresh"}}))
                .expect("serialize Codex auth fixture"),
        )
        .expect("write Codex auth fixture");
    }

    #[test]
    fn usage_get_returns_the_shared_snapshot_shape() {
        // Synchronous test: replacing the default reqwest blocking client in
        // the fixture must not drop its runtime inside an async context.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let dir = TempDir::new().expect("tempdir");
        write_claude_cache(dir.path());
        let events = AppEventBus::default();
        let router = CommandRouter::default();
        let usage = fixture_usage(dir.path(), &events);
        register_usage_get(&router, &usage).expect("register usage:get");
        usage.tick();

        let snapshot = runtime
            .block_on(router.invoke("usage:get", json!({})))
            .expect("usage:get result");
        assert_eq!(snapshot["claude5h"]["percent"], json!(42.0));
        assert_eq!(snapshot["claude5h"]["resetAt"], json!(1_900_000_100));
        assert_eq!(snapshot["claude5h"]["source"], json!("claude"));
        assert_eq!(snapshot["claude7d"]["percent"], json!(63.5));
        assert_eq!(snapshot["codex7d"], Value::Null);
        assert_eq!(snapshot["codexUnavailableReason"], json!("no-usage-data"));
        assert!(snapshot.get("claudeUnavailableReason").is_none());
        assert!(snapshot["claude5h"]["updatedAt"].is_i64());
        assert!(snapshot["fetchedAt"].as_i64().is_some_and(|at| at > 0));
    }

    #[test]
    fn usage_changed_is_emitted_only_when_the_snapshot_changes() {
        let dir = TempDir::new().expect("tempdir");
        write_claude_cache(dir.path());
        let events = AppEventBus::default();
        let mut receiver = events.subscribe();
        let usage = fixture_usage(dir.path(), &events);

        usage.tick();
        let event = receiver.blocking_recv().expect("usage:changed event");
        assert_eq!(event.channel, EventChannel::UsageChanged);
        assert_eq!(
            event.channel.renderer_name().expect("public name").as_str(),
            "usage:changed"
        );
        assert_eq!(event.payload["claude5h"]["percent"], json!(42.0));
        assert_eq!(event.payload["claude7d"]["percent"], json!(63.5));
        usage.tick();
        assert!(
            receiver.try_recv().is_err(),
            "identical snapshots must not re-emit"
        );

        std::fs::write(
            dir.path().join("usage-cache.json"),
            serde_json::to_vec(&json!({"rate_limits": {
                "five_hour": {"used_percentage": 77, "resets_at": 1_900_000_100}
            }}))
            .expect("serialize fixture"),
        )
        .expect("rewrite Claude cache fixture");
        usage.tick();
        let event = receiver
            .blocking_recv()
            .expect("updated usage:changed event");
        assert_eq!(event.payload["claude5h"]["percent"], json!(77.0));
        assert_eq!(event.payload["claude7d"], Value::Null);
    }

    #[test]
    fn live_accessor_hydrates_the_same_wire_payload() {
        let dir = TempDir::new().expect("tempdir");
        write_claude_cache(dir.path());
        let events = AppEventBus::default();
        let usage = fixture_usage(dir.path(), &events);
        let empty = UsageAccessor::get(usage.as_ref());
        assert_eq!(empty["fetchedAt"], json!(0));
        usage.tick();
        let hydrated = UsageAccessor::get(usage.as_ref());
        assert_eq!(hydrated["claude5h"]["percent"], json!(42.0));
        assert_eq!(hydrated["claude7d"]["percent"], json!(63.5));
    }
}
