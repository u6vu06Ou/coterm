//! Window visibility, single-instance launch routing, renderer recovery, and quit.
//!
//! Closing the main window hides it so terminals and future remote services keep
//! running. Only a real application quit starts the bounded shutdown sequence.

use std::{
    collections::HashMap,
    collections::VecDeque,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use coterm_browser::{
    BrowserDisplay, BrowserWindowPlacement, compute_agent_browser_window_placement,
};
use coterm_core::{GlobalLogger, LogCategory, LogSink, WorkspaceOperations};
use coterm_security::NoConsoleWindow;
use tauri::{
    AppHandle, Context, Manager, RunEvent, Runtime, Url, WebviewWindow, WindowEvent,
    utils::config::WindowConfig,
    webview::{NewWindowResponse, PermissionKind, PermissionResponse},
};

use crate::{CommandRouter, terminal_bridge::TerminalBridge};

pub const MAIN_WINDOW_LABEL: &str = "main";
const RELOAD_LIMIT: usize = 3;
const RELOAD_WINDOW: Duration = Duration::from_secs(5 * 60);
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(15);

/// The first navigation comes from the fixed Tauri config. Latch that URL and
/// subsequently accept only an exact same-URL reload; links cannot navigate the
/// desktop renderer to an external or otherwise different document.
#[derive(Clone, Default)]
struct RendererNavigation {
    current: Arc<Mutex<Option<Url>>>,
}

impl RendererNavigation {
    fn allows(&self, target: &Url) -> bool {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match current.as_ref() {
            Some(current) => current == target,
            None => {
                *current = Some(target.clone());
                true
            }
        }
    }
}

const ZOOM_STEPS: [f64; 10] = [0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];
const ZOOM_EPSILON: f64 = 0.001;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DesktopKey {
    R,
    Equal,
    NumpadAdd,
    Minus,
    NumpadSubtract,
    Digit0,
    Numpad0,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ShortcutModifiers {
    control: bool,
    shift: bool,
    alt: bool,
    meta: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ZoomAction {
    Increase,
    Decrease,
    Reset,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DesktopShortcut {
    Reload,
    Zoom(ZoomAction),
}

fn desktop_shortcut(key: DesktopKey, modifiers: ShortcutModifiers) -> Option<DesktopShortcut> {
    if key == DesktopKey::R && modifiers.control && modifiers.shift {
        return Some(DesktopShortcut::Reload);
    }
    if !modifiers.control || modifiers.alt || modifiers.meta {
        return None;
    }
    match key {
        DesktopKey::Equal | DesktopKey::NumpadAdd => {
            Some(DesktopShortcut::Zoom(ZoomAction::Increase))
        }
        DesktopKey::Minus if !modifiers.shift => Some(DesktopShortcut::Zoom(ZoomAction::Decrease)),
        DesktopKey::NumpadSubtract => Some(DesktopShortcut::Zoom(ZoomAction::Decrease)),
        DesktopKey::Digit0 | DesktopKey::Numpad0 if !modifiers.shift => {
            Some(DesktopShortcut::Zoom(ZoomAction::Reset))
        }
        _ => None,
    }
}

fn next_zoom_factor(current: f64, action: ZoomAction) -> f64 {
    match action {
        ZoomAction::Increase => ZOOM_STEPS
            .into_iter()
            .find(|step| *step > current + ZOOM_EPSILON)
            .unwrap_or(current),
        ZoomAction::Decrease => ZOOM_STEPS
            .into_iter()
            .rev()
            .find(|step| *step < current - ZOOM_EPSILON)
            .unwrap_or(current),
        ZoomAction::Reset => 1.0,
    }
}

fn javascript_numeric_string(value: &str) -> Option<f64> {
    let value =
        value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}');
    if value.is_empty() {
        return Some(0.0);
    }
    let bytes = value.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'0' {
        let radix = match bytes[1] {
            b'x' | b'X' => 16,
            b'b' | b'B' => 2,
            b'o' | b'O' => 8,
            _ => 0,
        };
        if radix != 0 {
            return u128::from_str_radix(&value[2..], radix)
                .ok()
                .map(|integer| integer as f64);
        }
    }
    value.parse::<f64>().ok()
}

/// Native WebView shortcuts stay outside the public AiTerminalApi surface. The
/// fixed file lives in the same channel-owned userData directory as Electron.
#[derive(Clone)]
pub struct UiZoom {
    path: std::path::PathBuf,
    factor: Arc<Mutex<f64>>,
    writer: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>>,
}

impl UiZoom {
    pub fn load(path: impl AsRef<std::path::Path>) -> Self {
        let factor = std::fs::read_to_string(&path)
            .ok()
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
            .and_then(|value| value.get("factor").cloned())
            .and_then(|value| match value {
                serde_json::Value::Number(value) => value.as_f64(),
                serde_json::Value::String(value) => javascript_numeric_string(&value),
                // JSON.parse is followed by Number(...) in Electron. Preserve
                // booleans rather than unexpectedly tightening the file schema.
                serde_json::Value::Bool(value) => Some(if value { 1.0 } else { 0.0 }),
                _ => None,
            })
            .filter(|factor| {
                factor.is_finite()
                    && (ZOOM_STEPS[0]..=ZOOM_STEPS[ZOOM_STEPS.len() - 1]).contains(factor)
            })
            .unwrap_or(1.0);
        Self {
            path: path.as_ref().to_owned(),
            factor: Arc::new(Mutex::new(factor)),
            writer: Arc::new(Mutex::new(None)),
        }
    }

    fn factor(&self) -> f64 {
        *self
            .factor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn apply(&self, action: ZoomAction) -> f64 {
        let next = next_zoom_factor(self.factor(), action);
        *self
            .factor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
        // Persistence is intentionally fire-and-forget, including at a step
        // boundary. One FIFO worker prevents an older slow write from winning
        // over a newer zoom while native input never waits for the filesystem.
        let body = serde_json::json!({ "factor": next }).to_string();
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sender = writer.get_or_insert_with(|| {
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
            let path = self.path.clone();
            drop(tauri::async_runtime::spawn(async move {
                while let Some(body) = receiver.recv().await {
                    let _ = tokio::fs::write(&path, body).await;
                }
            }));
            sender
        });
        let _ = sender.send(body);
        next
    }
}

fn main_window_permission(label: &str, kind: PermissionKind) -> PermissionResponse {
    if label == MAIN_WINDOW_LABEL && kind == PermissionKind::Microphone {
        PermissionResponse::Allow
    } else {
        PermissionResponse::Deny
    }
}

fn should_open_external(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

#[cfg(target_os = "linux")]
fn open_external_status(url: &Url) -> std::io::Result<std::process::ExitStatus> {
    Command::new("gio")
        .no_console_window()
        .arg("open")
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

#[cfg(windows)]
fn open_external_status(url: &Url) -> std::io::Result<std::process::ExitStatus> {
    Command::new("rundll32.exe")
        .no_console_window()
        .arg("url.dll,FileProtocolHandler")
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

fn open_external(url: Url) {
    if !should_open_external(&url) {
        return;
    }
    let spawned = thread::Builder::new()
        .name("coterm-open-url".to_owned())
        .spawn(move || match open_external_status(&url) {
            Ok(status) if status.success() => {}
            Ok(status) => GlobalLogger.warn(
                LogCategory::App,
                "window.external.failed",
                "The operating system rejected an external URL",
                Some(serde_json::Map::from_iter([(
                    "status".to_owned(),
                    serde_json::Value::from(status.code()),
                )])),
            ),
            Err(error) => GlobalLogger.warn(
                LogCategory::App,
                "window.external.failed",
                "Unable to launch the external URL handler",
                Some(serde_json::Map::from_iter([(
                    "error".to_owned(),
                    serde_json::Value::String(error.to_string()),
                )])),
            ),
        });
    if let Err(error) = spawned {
        tracing::warn!(
            target = "coterm::desktop",
            %error,
            "Unable to start the external URL worker"
        );
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RendererObservationEvents {
    unresponsive: bool,
    responsive: bool,
    fullscreen: Option<bool>,
}

#[derive(Debug, Default)]
struct RendererObservation {
    generation: u64,
    unresponsive: bool,
    probing: bool,
    fullscreen: bool,
}

impl RendererObservation {
    fn set_responsive(&mut self, responsive: bool) -> RendererObservationEvents {
        if self.unresponsive == !responsive {
            return RendererObservationEvents::default();
        }
        self.unresponsive = !responsive;
        RendererObservationEvents {
            unresponsive: self.unresponsive,
            responsive,
            ..Default::default()
        }
    }

    fn set_fullscreen(&mut self, fullscreen: bool) -> RendererObservationEvents {
        if self.fullscreen == fullscreen {
            return RendererObservationEvents::default();
        }
        self.fullscreen = fullscreen;
        RendererObservationEvents {
            fullscreen: Some(fullscreen),
            ..Default::default()
        }
    }

    #[cfg(any(windows, test))]
    fn begin_recovery_probe(&mut self) -> Option<u64> {
        if !self.unresponsive {
            return None;
        }
        // A repeated native notice re-arms a potentially dropped completion.
        // Any same-generation completion proves this renderer's event loop ran.
        self.probing = true;
        Some(self.generation)
    }

    #[cfg(any(windows, test))]
    fn complete_recovery_probe(&mut self, generation: u64) -> RendererObservationEvents {
        if generation != self.generation || !self.probing {
            return RendererObservationEvents::default();
        }
        self.probing = false;
        self.set_responsive(true)
    }

    #[cfg(windows)]
    fn cancel_recovery_probe(&mut self, generation: u64) {
        if generation == self.generation {
            self.probing = false;
        }
    }

    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.unresponsive = false;
        self.probing = false;
        self.fullscreen = false;
    }
}

fn emit_observation_events(logger: &impl LogSink, events: RendererObservationEvents) {
    if events.unresponsive {
        logger.warn(
            LogCategory::App,
            "app.renderer.unresponsive",
            "Main window renderer stopped responding",
            None,
        );
    }
    if events.responsive {
        logger.info(
            LogCategory::App,
            "app.renderer.responsive",
            "Main window renderer responsive again",
            None,
        );
    }
    match events.fullscreen {
        Some(true) => logger.info(
            LogCategory::App,
            "window.fullscreen.html.enter",
            "Renderer entered HTML fullscreen",
            None,
        ),
        Some(false) => logger.info(
            LogCategory::App,
            "window.fullscreen.html.leave",
            "Renderer left HTML fullscreen",
            None,
        ),
        None => {}
    }
}

#[derive(Clone, Default)]
pub struct DesktopWindowState {
    inner: Arc<WindowStateInner>,
}

#[derive(Default)]
struct WindowStateInner {
    quitting: AtomicBool,
    daily_summary_pending: AtomicBool,
    daily_summary_signal: tokio::sync::Notify,
    reload_history: Mutex<HashMap<String, VecDeque<Instant>>>,
    renderer_observations: Mutex<HashMap<String, RendererObservation>>,
}

impl DesktopWindowState {
    pub fn new(daily_summary_pending: bool) -> Self {
        let state = Self::default();
        state
            .inner
            .daily_summary_pending
            .store(daily_summary_pending, Ordering::Release);
        state
    }

    pub fn should_hide_on_close(&self, label: &str) -> bool {
        label == MAIN_WINDOW_LABEL && !self.inner.quitting.load(Ordering::Acquire)
    }

    fn shutdown_started(&self) -> bool {
        self.inner.quitting.load(Ordering::Acquire)
    }

    fn begin_shutdown(&self) -> bool {
        !self.inner.quitting.swap(true, Ordering::AcqRel)
    }

    fn request_daily_summary(&self) {
        self.inner
            .daily_summary_pending
            .store(true, Ordering::Release);
        self.inner.daily_summary_signal.notify_one();
    }

    /// P6.8 consumes the bootstrap/second-instance queue and hourly schedule.
    pub fn take_daily_summary_request(&self) -> bool {
        self.inner
            .daily_summary_pending
            .swap(false, Ordering::AcqRel)
    }

    pub async fn wait_for_daily_summary_request(&self) {
        loop {
            if self.take_daily_summary_request() {
                return;
            }
            self.inner.daily_summary_signal.notified().await;
        }
    }

    fn forget_window(&self, label: &str) {
        self.inner
            .reload_history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(label);
        // Keep one monotonically advancing generation for the fixed main label.
        // A late WebView2 callback must not match a probing recreated window.
        self.inner
            .renderer_observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(label.to_owned())
            .or_default()
            .reset();
    }

    fn update_renderer_observation(
        &self,
        label: &str,
        update: impl FnOnce(&mut RendererObservation) -> RendererObservationEvents,
    ) -> RendererObservationEvents {
        let mut observations = self
            .inner
            .renderer_observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        update(observations.entry(label.to_owned()).or_default())
    }

    fn set_renderer_responsive(&self, label: &str, responsive: bool) {
        let events = self.update_renderer_observation(label, |observation| {
            observation.set_responsive(responsive)
        });
        emit_observation_events(&GlobalLogger, events);
    }

    fn set_html_fullscreen(&self, label: &str, fullscreen: bool) {
        let events = self.update_renderer_observation(label, |observation| {
            observation.set_fullscreen(fullscreen)
        });
        emit_observation_events(&GlobalLogger, events);
    }

    fn reset_renderer_observation(&self, label: &str) {
        self.inner
            .renderer_observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(label.to_owned())
            .or_default()
            .reset();
    }

    #[cfg(windows)]
    fn begin_renderer_probe(&self, label: &str) -> Option<u64> {
        self.inner
            .renderer_observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(label.to_owned())
            .or_default()
            .begin_recovery_probe()
    }

    #[cfg(windows)]
    fn complete_renderer_probe(&self, label: &str, generation: u64) {
        let events = self.update_renderer_observation(label, |observation| {
            observation.complete_recovery_probe(generation)
        });
        emit_observation_events(&GlobalLogger, events);
    }

    #[cfg(windows)]
    fn cancel_renderer_probe(&self, label: &str, generation: u64) {
        self.inner
            .renderer_observations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(label.to_owned())
            .or_default()
            .cancel_recovery_probe(generation);
    }

    fn allow_automatic_reload(&self, label: &str, now: Instant) -> bool {
        if self.inner.quitting.load(Ordering::Acquire) {
            return false;
        }
        let mut histories = self
            .inner
            .reload_history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let history = histories.entry(label.to_owned()).or_default();
        let cutoff = now.checked_sub(RELOAD_WINDOW).unwrap_or(now);
        while history.front().is_some_and(|attempt| *attempt <= cutoff) {
            history.pop_front();
        }
        if history.len() >= RELOAD_LIMIT {
            return false;
        }
        history.push_back(now);
        true
    }
}

pub fn should_open_desktop(args: &[String]) -> bool {
    !args
        .iter()
        .any(|arg| arg == "--host" || arg == "--summarize-all")
}

pub(crate) fn electron_platform() -> &'static str {
    #[cfg(windows)]
    return "win32";
    #[cfg(not(windows))]
    return std::env::consts::OS;
}

pub(crate) fn log_bootstrap_platform(logger: &impl LogSink, platform: &str) {
    if platform == "win32" {
        return;
    }
    logger.warn(
        LogCategory::App,
        "app.bootstrap.platform",
        "Platform compatibility: Coterm is Windows-first. macOS/Linux support is experimental and untested.",
        Some(serde_json::Map::from_iter([(
            "platform".to_owned(),
            serde_json::Value::String(platform.to_owned()),
        )])),
    );
}

#[cfg(any(windows, test))]
fn glass_enabled_for(platform: &str, environment_enabled: bool, flag_exists: bool) -> bool {
    platform == "win32" && (environment_enabled || flag_exists)
}

fn hidden_titlebar_for(platform: &str, glass: bool, e2e_mobile_viewport: bool) -> bool {
    platform == "win32" && glass && !e2e_mobile_viewport
}

#[cfg(windows)]
pub(crate) fn glass_enabled(user_data_path: &std::path::Path) -> bool {
    glass_enabled_for(
        electron_platform(),
        std::env::var("COTERM_GLASS").as_deref() == Ok("1"),
        user_data_path
            .join("glass.flag")
            .try_exists()
            .unwrap_or(false),
    )
}

#[cfg(not(windows))]
pub(crate) fn glass_enabled(_user_data_path: &std::path::Path) -> bool {
    false
}

/// Managed before initial window creation so second-instance recreation gets
/// exactly the same fixed renderer flags. Glass remains opaque WebGL content;
/// the native window does not become transparent or use OS blur effects.
#[derive(Clone)]
pub(crate) struct GlassMode(pub std::path::PathBuf);

fn renderer_dataset_script(glass: bool, hidden_titlebar: bool) -> String {
    if !glass && !hidden_titlebar {
        return String::new();
    }
    let active = match (glass, hidden_titlebar) {
        (true, true) => r#"["glass", "1"], ["titlebar", "1"]"#,
        (true, false) => r#"["glass", "1"]"#,
        (false, true) => r#"["titlebar", "1"]"#,
        (false, false) => unreachable!("inactive renderer script returned above"),
    };
    let mut script = r#"
if (window === window.top) {
  const active = [__ACTIVE_FLAGS__];
__TITLEBAR_DEFINITIONS__
  const mark = () => {
    const root = document.documentElement;
    if (!root) return;
    for (const [key, value] of active) root.dataset[key] = value;
    __TITLEBAR_SYNC__
  };
  mark();
  // React can replace the topbar during recovery. Reapply only host-owned
  // attributes/controls; renderer content and ordinary navigation stay intact.
  new MutationObserver(mark).observe(document, { childList: true, subtree: true });
}
"#
    .replace("__ACTIVE_FLAGS__", active);
    if hidden_titlebar {
        let titlebar_definitions = r##"
  const titlebarInvoke = (command) => {
    const internals = window.__TAURI_INTERNALS__;
    return internals ? internals.invoke(command) : Promise.resolve(undefined);
  };
  let maximizeDirty = true;
  let maximizeReading = false;
  const syncMaximize = () => {
    maximizeDirty = true;
    if (maximizeReading || !window.__TAURI_INTERNALS__) return;
    maximizeReading = true;
    const read = () => {
      maximizeDirty = false;
      return titlebarInvoke("plugin:window|is_maximized")
        .then((maximized) => {
          const button = document.querySelector("#coterm-native-titlebar [data-coterm-window-maximize]");
          if (button) {
            button.textContent = maximized ? "❐" : "□";
            button.setAttribute("aria-label", maximized ? "Restore" : "Maximize");
            button.title = maximized ? "Restore" : "Maximize";
          }
        })
        .catch(() => undefined)
        .then(() => {
          if (maximizeDirty) return read();
          maximizeReading = false;
        });
    };
    void read();
  };
  const syncFullscreen = () => {
    const controls = document.getElementById("coterm-native-titlebar");
    if (controls) controls.style.visibility = document.fullscreenElement ? "hidden" : "visible";
  };
  const syncTitlebar = (root) => {
    for (const topbar of root.querySelectorAll(".topbar")) {
      // Tauri's native drag script handles drag and double-click maximize. Its
      // composed-path rules exclude buttons, fields, links, roles and editable
      // descendants just as Electron's app-region/no-drag rules did.
      topbar.setAttribute("data-tauri-drag-region", "deep");
    }
    if (!document.body || document.getElementById("coterm-native-titlebar")) {
      syncFullscreen();
      return;
    }

    const controls = document.createElement("div");
    controls.id = "coterm-native-titlebar";
    controls.setAttribute("data-tauri-drag-region", "false");
    controls.setAttribute("role", "group");
    controls.setAttribute("aria-label", "Window controls");
    controls.style.cssText = "position:fixed;top:0;right:0;width:138px;height:40px;display:flex;z-index:2147483647;background:transparent;";
    const style = document.createElement("style");
    style.textContent = "#coterm-native-titlebar button{appearance:none;border:0;border-radius:0;margin:0;padding:0;width:46px;height:40px;background:transparent;color:#d4d4d4;font:16px/40px 'Segoe UI',sans-serif;text-align:center;}#coterm-native-titlebar button:hover{background:rgba(255,255,255,.1);}#coterm-native-titlebar button[data-coterm-window-close]:hover{background:#e81123;color:#fff;}#coterm-native-titlebar button:focus-visible{outline:1px solid #d4d4d4;outline-offset:-2px;}";
    controls.append(style);
    const definitions = [
      ["plugin:window|minimize", "Minimize", "─", "data-coterm-window-minimize"],
      ["plugin:window|internal_toggle_maximize", "Maximize", "□", "data-coterm-window-maximize"],
      ["plugin:window|close", "Close", "×", "data-coterm-window-close"],
    ];
    for (const [command, label, glyph, attribute] of definitions) {
      const button = document.createElement("button");
      button.type = "button";
      button.setAttribute(attribute, "");
      button.setAttribute("aria-label", label);
      button.title = label;
      button.textContent = glyph;
      button.addEventListener("click", () => {
        const result = titlebarInvoke(command);
        if (attribute === "data-coterm-window-maximize") {
          void result.then(() => window.setTimeout(syncMaximize, 0)).catch(() => undefined);
        } else {
          void result.catch(() => undefined);
        }
      });
      controls.append(button);
    }
    document.body.append(controls);
    window.addEventListener("resize", syncMaximize);
    document.addEventListener("fullscreenchange", syncFullscreen);
    syncMaximize();
    syncFullscreen();
  };
"##;
        script = script
            .replace("__TITLEBAR_DEFINITIONS__", titlebar_definitions)
            .replace("__TITLEBAR_SYNC__", "syncTitlebar(root);");
    } else {
        script = script
            .replace("__TITLEBAR_DEFINITIONS__", "")
            .replace("__TITLEBAR_SYNC__", "");
    }
    script
}

pub fn is_beta_channel(override_channel: Option<&str>, version: &str) -> bool {
    override_channel
        .map(|channel| channel.trim().eq_ignore_ascii_case("beta"))
        .unwrap_or_else(|| version.contains('-'))
}

/// Combine the packaged Tauri identifier with the launch-time override. The
/// explicit channel wins, then a known package identity wins over version:
/// `dist:stable` must remain stable even when the source version is prerelease.
pub fn configured_beta_channel(
    override_channel: Option<&str>,
    version: &str,
    identifier: &str,
) -> bool {
    if override_channel.is_some() {
        return is_beta_channel(override_channel, version);
    }
    match identifier {
        "io.coterm.app.beta" => true,
        "io.coterm.app" => false,
        _ => version.contains('-'),
    }
}

/// Apply channel/launch identity before the single-instance plugin acquires its
/// platform lock. The retained config is also used when a second launch must
/// recreate a previously destroyed main window.
pub fn configure_context<R: Runtime>(
    context: &mut Context<R>,
    args: &[String],
    override_channel: Option<&str>,
    version: &str,
) -> WindowConfig {
    let beta = configured_beta_channel(override_channel, version, &context.config().identifier);
    let mut window = context
        .config()
        .app
        .windows
        .first()
        .cloned()
        .unwrap_or_default();
    window.label = MAIN_WINDOW_LABEL.to_owned();
    // Create through create_main_window so the initial and recreated windows
    // both install the same navigation, popup and permission policies.
    window.create = false;
    window.visible = false;
    if beta {
        let identifier = &mut context.config_mut().identifier;
        if !identifier.ends_with(".beta") {
            identifier.push_str(".beta");
        }
        context.config_mut().product_name = Some("Coterm Beta".to_owned());
        window.title = "Coterm Beta".to_owned();
    }
    if std::env::var("COTERM_E2E_MOBILE_VIEWPORT").as_deref() == Ok("1") {
        window.width = 390.0;
        window.height = 844.0;
        window.min_width = Some(320.0);
        window.min_height = Some(480.0);
    }
    context.config_mut().app.windows = if should_open_desktop(args) {
        vec![window.clone()]
    } else {
        Vec::new()
    };
    window
}

trait SecondInstanceHost {
    fn has_main_window(&self) -> bool;
    fn recreate_main_window(&self) -> Result<(), String>;
    fn restore_and_focus_windows(&self);
}

pub(crate) fn focus_main_window<R: Runtime>(app: &AppHandle<R>) {
    if let Some(main) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        if main.is_minimized().unwrap_or(false) {
            log_window_result("restore", main.unminimize());
        }
        log_window_result("show", main.show());
        log_window_result("focus", main.set_focus());
    }
}

/// Read native display work areas at session-creation time. Geometry failures
/// conservatively omit Chromium placement arguments; they never expose a
/// renderer-controlled window command or prevent the original headless mode.
pub(crate) fn agent_browser_window_placement<R: Runtime>(
    app: &AppHandle<R>,
) -> Option<BrowserWindowPlacement> {
    let displays = app
        .available_monitors()
        .unwrap_or_default()
        .into_iter()
        .map(|monitor| {
            let area = monitor.work_area();
            BrowserDisplay {
                work_area: BrowserWindowPlacement {
                    x: area.position.x,
                    y: area.position.y,
                    width: area.size.width,
                    height: area.size.height,
                },
            }
        })
        .collect::<Vec<_>>();
    let main = app
        .get_webview_window(MAIN_WINDOW_LABEL)
        .and_then(|window| {
            let position = window.outer_position().ok()?;
            let size = window.outer_size().ok()?;
            Some(BrowserWindowPlacement {
                x: position.x,
                y: position.y,
                width: size.width,
                height: size.height,
            })
        });
    compute_agent_browser_window_placement(&displays, main)
}

struct NativeSecondInstanceHost<R: Runtime> {
    app: AppHandle<R>,
    config: WindowConfig,
}

impl<R: Runtime> SecondInstanceHost for NativeSecondInstanceHost<R> {
    fn has_main_window(&self) -> bool {
        self.app.get_webview_window(MAIN_WINDOW_LABEL).is_some()
    }

    fn recreate_main_window(&self) -> Result<(), String> {
        create_main_window(&self.app, &self.config).map(|_| ())
    }

    fn restore_and_focus_windows(&self) {
        if let Some(main) = self.app.get_webview_window(MAIN_WINDOW_LABEL)
            && main.is_minimized().unwrap_or(false)
        {
            log_window_result("restore", main.unminimize());
        }
        for window in self.app.webview_windows().into_values() {
            log_window_result("show", window.show());
            log_window_result("focus", window.set_focus());
        }
    }
}

fn handle_second_instance(
    args: &[String],
    state: &DesktopWindowState,
    host: &impl SecondInstanceHost,
) {
    if args.iter().any(|arg| arg == "--summarize-all") {
        state.request_daily_summary();
        tracing::info!(
            target = "coterm::desktop",
            "Queued a daily-summary request from a second instance"
        );
        return;
    }
    if !host.has_main_window() {
        if let Err(error) = host.recreate_main_window() {
            tracing::error!(
                target = "coterm::desktop",
                %error,
                "Unable to recreate the main window for a second instance"
            );
        }
        return;
    }
    host.restore_and_focus_windows();
}

/// The plugin's callback is not guaranteed to run on the UI thread on Linux.
/// Never log forwarded argv/cwd: the original contract uses no deep links or
/// working-directory handoff and those strings may contain private information.
pub fn single_instance_callback<R: Runtime>(
    app: &AppHandle<R>,
    args: Vec<String>,
    state: DesktopWindowState,
    config: WindowConfig,
) {
    let app = app.clone();
    if let Err(error) = app.clone().run_on_main_thread(move || {
        let host = NativeSecondInstanceHost {
            app: app.clone(),
            config,
        };
        handle_second_instance(&args, &state, &host);
    }) {
        tracing::error!(
            target = "coterm::desktop",
            %error,
            "Unable to dispatch a second-instance request"
        );
    }
}

fn create_main_window<R: Runtime>(
    app: &AppHandle<R>,
    config: &WindowConfig,
) -> Result<WebviewWindow<R>, String> {
    // A retained launch-mode creation uses the same fixed WebviewUrl and config;
    // no renderer-supplied URL or script is accepted here.
    let navigation = RendererNavigation::default();
    let mut builder = tauri::WebviewWindowBuilder::from_config(app, config)
        .map_err(|error| error.to_string())?
        .zoom_hotkeys_enabled(false)
        .on_navigation(move |url| navigation.allows(url))
        .on_new_window(|url, _| {
            open_external(url);
            NewWindowResponse::Deny
        })
        .on_permission_request(|webview, kind| main_window_permission(webview.label(), kind));
    let glass = app
        .try_state::<GlassMode>()
        .is_some_and(|glass| glass_enabled(&glass.0));
    let hidden_titlebar = hidden_titlebar_for(
        electron_platform(),
        glass,
        std::env::var("COTERM_E2E_MOBILE_VIEWPORT").as_deref() == Ok("1"),
    );
    if glass || hidden_titlebar {
        // Tauri's default main-document script still needs the top-frame guard
        // on Windows, where WebView2 may run initialization scripts in subframes.
        builder = builder.initialization_script(renderer_dataset_script(glass, hidden_titlebar));
    }
    #[cfg(windows)]
    if hidden_titlebar {
        // Tauri has no Windows titleBarStyle/titleBarOverlay equivalent. Keep
        // native resize/shadow behavior and install the fixed caption-command
        // overlay above instead of exposing new application IPC to the renderer.
        builder = builder.decorations(false).shadow(true);
    }
    let window = builder.build().map_err(|error| error.to_string())?;
    install_renderer_recovery(&window);
    Ok(window)
}

pub fn install_main_window<R: Runtime>(
    app: &AppHandle<R>,
    state: DesktopWindowState,
    config: Option<&WindowConfig>,
) -> Result<(), String> {
    app.manage(state);
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        install_renderer_recovery(&window);
    } else if let Some(config) = config {
        create_main_window(app, config)?;
    }
    Ok(())
}

pub fn restore_zoom<R: Runtime>(window: &tauri::Webview<R>) {
    let Some(zoom) = window.try_state::<UiZoom>() else {
        return;
    };
    let factor = zoom.factor();
    #[cfg(target_os = "linux")]
    if let Err(error) = window.with_webview(move |webview| {
        use webkit2gtk::WebViewExt;
        webview.inner().set_zoom_level(factor);
    }) {
        tracing::warn!(
            target = "coterm::desktop",
            %error,
            "Unable to restore the native renderer zoom"
        );
    }
    #[cfg(windows)]
    windows_native::restore_zoom(window, factor);
}

pub fn reveal_loaded_window<R: Runtime>(window: &tauri::Webview<R>) {
    if window.label() == MAIN_WINDOW_LABEL
        && std::env::var("COTERM_E2E_HEADLESS").as_deref() != Ok("1")
    {
        let owner = window.window();
        log_window_result("show", owner.show());
        // BrowserWindow.show() presents and focuses its window. Webview.show()
        // alone changes only renderer visibility and leaves the owner hidden.
        log_window_result("focus", owner.set_focus());
        log_window_result("webview show", window.show());
    }
}

pub fn handle_window_event<R: Runtime>(
    window: &tauri::Window<R>,
    event: &WindowEvent,
    state: &DesktopWindowState,
) {
    match event {
        WindowEvent::CloseRequested { api, .. } if state.should_hide_on_close(window.label()) => {
            api.prevent_close();
            log_window_result("hide", window.hide());
        }
        WindowEvent::Destroyed => state.forget_window(window.label()),
        _ => {}
    }
}

fn log_window_result(action: &str, result: tauri::Result<()>) {
    if let Err(error) = result {
        tracing::warn!(
            target = "coterm::desktop",
            action,
            %error,
            "Desktop window action failed"
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RendererFailureAction {
    Reload,
    Ignore,
    #[cfg(windows)]
    Unresponsive,
    #[cfg(windows)]
    Gpu,
}

fn recover_renderer<R: Runtime>(
    app: &AppHandle<R>,
    state: &DesktopWindowState,
    label: &str,
    reason: &str,
    exit_code: Option<i32>,
    action: RendererFailureAction,
) {
    let context = serde_json::Map::from_iter([
        (
            "reason".to_owned(),
            serde_json::Value::String(reason.to_owned()),
        ),
        (
            "exitCode".to_owned(),
            exit_code.map_or(serde_json::Value::Null, serde_json::Value::from),
        ),
    ]);
    #[cfg(windows)]
    if action == RendererFailureAction::Unresponsive {
        state.set_renderer_responsive(label, false);
        if let Some(window) = app.get_webview_window(label) {
            install_renderer_recovery_probe(&window);
        }
        return;
    }
    match action {
        #[cfg(windows)]
        RendererFailureAction::Unresponsive => unreachable!("handled above"),
        #[cfg(windows)]
        RendererFailureAction::Gpu => GlobalLogger.error(
            LogCategory::App,
            "gpu.process.gone",
            "The GPU process exited",
            Some(context),
        ),
        RendererFailureAction::Reload | RendererFailureAction::Ignore => {
            state.reset_renderer_observation(label);
            GlobalLogger.error(
                LogCategory::App,
                "app.renderer.gone",
                "Main window renderer process gone",
                Some(context),
            );
        }
    }
    if action != RendererFailureAction::Reload
        || !state.allow_automatic_reload(label, Instant::now())
    {
        if action == RendererFailureAction::Reload {
            tracing::warn!(
                target = "coterm::desktop",
                "Automatic renderer reload suppressed by the five-minute retry limit or shutdown"
            );
        }
        return;
    }
    let Some(window) = app.get_webview_window(label) else {
        return;
    };
    if let Err(error) = window.reload() {
        tracing::error!(
            target = "coterm::desktop",
            %error,
            "Automatic renderer reload failed"
        );
    }
}

/// WebView2 reports unresponsiveness but has no matching responsive event. One
/// script completion on the same renderer proves that it is responsive again;
/// the generation check drops callbacks from a crashed/reloaded document.
#[cfg(windows)]
fn install_renderer_recovery_probe<R: Runtime>(window: &WebviewWindow<R>) {
    let state = window.state::<DesktopWindowState>().inner().clone();
    let label = window.label().to_owned();
    let Some(generation) = state.begin_renderer_probe(&label) else {
        return;
    };
    let callback_state = state.clone();
    let callback_label = label.clone();
    if window
        .eval_with_callback("true", move |_| {
            callback_state.complete_renderer_probe(&callback_label, generation);
        })
        .is_err()
    {
        state.cancel_renderer_probe(&label, generation);
    }
}

fn install_renderer_recovery<R: Runtime>(window: &WebviewWindow<R>) {
    #[cfg(target_os = "linux")]
    {
        let app = window.app_handle().clone();
        let state = window.state::<DesktopWindowState>().inner().clone();
        let label = window.label().to_owned();
        let zoom = window.state::<UiZoom>().inner().clone();
        let shortcut_app = app.clone();
        let shortcut_label = label.clone();
        if let Err(error) = window.with_webview(move |webview| {
            let native = webview.inner();
            register_webkit_recovery(native.clone(), app, state, label);
            register_webkit_shortcuts(&native, shortcut_app, shortcut_label, zoom);
        }) {
            tracing::error!(
                target = "coterm::desktop",
                %error,
                "Unable to register native renderer recovery"
            );
        }
    }
    #[cfg(windows)]
    windows_native::install(window);
}

#[cfg(target_os = "linux")]
fn register_webkit_recovery<R: Runtime>(
    native: webkit2gtk::WebView,
    app: AppHandle<R>,
    state: DesktopWindowState,
    label: String,
) {
    use webkit2gtk::{WebProcessTerminationReason, WebViewExt};
    let responsive_state = state.clone();
    let responsive_label = label.clone();
    native.connect_is_web_process_responsive_notify(move |webview| {
        responsive_state
            .set_renderer_responsive(&responsive_label, webview.is_web_process_responsive());
    });
    let enter_state = state.clone();
    let enter_label = label.clone();
    native.connect_enter_fullscreen(move |_| {
        enter_state.set_html_fullscreen(&enter_label, true);
        // Preserve WebKitGTK's default HTML fullscreen operation.
        false
    });
    let leave_state = state.clone();
    let leave_label = label.clone();
    native.connect_leave_fullscreen(move |_| {
        leave_state.set_html_fullscreen(&leave_label, false);
        false
    });
    native.connect_web_process_terminated(move |_, reason| {
        let (reason, action) = match reason {
            WebProcessTerminationReason::Crashed => ("crashed", RendererFailureAction::Reload),
            WebProcessTerminationReason::ExceededMemoryLimit => {
                ("oom", RendererFailureAction::Reload)
            }
            WebProcessTerminationReason::TerminatedByApi => {
                ("clean-exit", RendererFailureAction::Ignore)
            }
            _ => ("unknown", RendererFailureAction::Reload),
        };
        recover_renderer(&app, &state, &label, reason, None, action);
    });
}

#[cfg(target_os = "linux")]
fn linux_shortcut_key(key: gtk::gdk::keys::Key) -> Option<DesktopKey> {
    use gtk::gdk::keys::constants as keys;
    if [keys::r, keys::R].contains(&key) {
        Some(DesktopKey::R)
    } else if [keys::equal, keys::plus].contains(&key) {
        Some(DesktopKey::Equal)
    } else if key == keys::KP_Add {
        Some(DesktopKey::NumpadAdd)
    } else if key == keys::minus {
        Some(DesktopKey::Minus)
    } else if key == keys::KP_Subtract {
        Some(DesktopKey::NumpadSubtract)
    } else if key == keys::_0 {
        Some(DesktopKey::Digit0)
    } else if [keys::KP_0, keys::KP_Insert].contains(&key) {
        // Electron uses physical input.code. KP_Insert is the same keypad key
        // with NumLock off; the separate Insert key has a different keysym.
        Some(DesktopKey::Numpad0)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn register_webkit_shortcuts<R: Runtime>(
    native: &webkit2gtk::WebView,
    app: AppHandle<R>,
    label: String,
    zoom: UiZoom,
) {
    use gtk::prelude::WidgetExt;
    use webkit2gtk::WebViewExt;

    native.set_zoom_level(zoom.factor());
    native.connect_key_press_event(move |webview, event| {
        use gtk::gdk::ModifierType;
        use webkit2gtk::glib::Propagation;

        let state = event.state();
        let modifiers = ShortcutModifiers {
            control: state.contains(ModifierType::CONTROL_MASK),
            shift: state.contains(ModifierType::SHIFT_MASK),
            alt: state.contains(ModifierType::MOD1_MASK),
            meta: state.intersects(
                ModifierType::META_MASK | ModifierType::SUPER_MASK | ModifierType::HYPER_MASK,
            ),
        };
        let Some(shortcut) =
            linux_shortcut_key(event.keyval()).and_then(|key| desktop_shortcut(key, modifiers))
        else {
            return Propagation::Proceed;
        };
        match shortcut {
            DesktopShortcut::Reload => {
                if let Some(window) = app.get_webview_window(&label) {
                    window
                        .state::<DesktopWindowState>()
                        .reset_renderer_observation(&label);
                    if let Err(error) = window.reload() {
                        tracing::error!(
                            target = "coterm::desktop",
                            %error,
                            "Manual renderer reload failed"
                        );
                    }
                }
            }
            DesktopShortcut::Zoom(action) => {
                webview.set_zoom_level(zoom.apply(action));
            }
        }
        Propagation::Stop
    });
}

/// `app:quit` replies first and asks the run loop to exit a moment later, the
/// equivalent of Electron's `setImmediate(() => app.quit())`, so the renderer
/// never sees its own IPC call fail while the window is being torn down.
const QUIT_REPLY_GRACE: Duration = Duration::from_millis(50);

/// Register the top-bar "Quit Coterm" command. Production passes
/// `move || app.exit(0)`: that raises `RunEvent::ExitRequested`, whose handler
/// runs the single ordered shutdown (web drain, PTYs, providers, router, SQLite
/// WAL checkpoint, log flush) before the process really exits.
pub fn register_quit_command(
    router: &CommandRouter,
    request_exit: impl Fn() + Send + Sync + 'static,
) -> Result<(), coterm_contracts::ErrorEnvelope> {
    let request_exit = Arc::new(request_exit);
    router.register("app:quit", move |_input| {
        let request_exit = Arc::clone(&request_exit);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(QUIT_REPLY_GRACE).await;
            request_exit();
        });
        std::future::ready(Ok(serde_json::Value::Null))
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShutdownOutcome {
    Completed,
    TimedOut,
    Failed,
    AlreadyStarted,
}

fn run_shutdown_once(
    state: &DesktopWindowState,
    deadline: Duration,
    cleanup: impl FnOnce() + Send + 'static,
) -> ShutdownOutcome {
    if !state.begin_shutdown() {
        return ShutdownOutcome::AlreadyStarted;
    }
    let (complete_tx, complete_rx) = mpsc::sync_channel(1);
    if thread::Builder::new()
        .name("coterm-shutdown".to_owned())
        .spawn(move || {
            cleanup();
            let _ = complete_tx.send(());
        })
        .is_err()
    {
        return ShutdownOutcome::Failed;
    }
    match complete_rx.recv_timeout(deadline) {
        Ok(()) => ShutdownOutcome::Completed,
        Err(mpsc::RecvTimeoutError::Timeout) => ShutdownOutcome::TimedOut,
        Err(mpsc::RecvTimeoutError::Disconnected) => ShutdownOutcome::Failed,
    }
}

pub fn handle_run_event<R: Runtime>(app: &AppHandle<R>, event: &RunEvent) {
    match event {
        RunEvent::ExitRequested { code, api, .. } => {
            let state = app.state::<DesktopWindowState>().inner().clone();
            if *code == Some(tauri::RESTART_EXIT_CODE) {
                // ExitRequestApi documents that prevent_exit is ignored for a
                // programmatic restart. The original restart must finish, so do
                // bounded cleanup inline before returning instead of re-entering exit.
                if !state.shutdown_started() {
                    shutdown_services(app, state, tauri::RESTART_EXIT_CODE);
                }
                return;
            }
            if state.shutdown_started() {
                // AppHandle::exit dispatches RequestExit(code), so this is the
                // explicit second request after ordered cleanup, not last-close.
                return;
            }
            // Prevent the low-level last-window/request-exit default before any
            // resource can be destroyed. Cleanup runs synchronously with a bound,
            // then the second request follows this allow-exit branch.
            perform_ordered_exit(
                &state,
                code.unwrap_or(0),
                || api.prevent_exit(),
                |state, code| shutdown_services(app, state, code),
                |code| app.exit(code),
            );
        }
        RunEvent::Exit => {
            let state = app.state::<DesktopWindowState>().inner().clone();
            if !state.shutdown_started() {
                shutdown_services(app, state, 0);
            }
        }
        _ => {}
    }
}

fn perform_ordered_exit(
    state: &DesktopWindowState,
    requested_exit_code: i32,
    prevent_exit: impl FnOnce(),
    cleanup: impl FnOnce(DesktopWindowState, i32) -> i32,
    request_exit: impl FnOnce(i32),
) {
    if state.shutdown_started() {
        return;
    }
    prevent_exit();
    let exit_code = cleanup(state.clone(), requested_exit_code);
    request_exit(exit_code);
}

fn shutdown_services<R: Runtime>(
    app: &AppHandle<R>,
    state: DesktopWindowState,
    requested_exit_code: i32,
) -> i32 {
    let router = app
        .try_state::<CommandRouter>()
        .map(|state| state.inner().clone());
    if let Some(router) = &router {
        router.shutdown();
    }
    let bridge = app
        .try_state::<TerminalBridge>()
        .map(|state| state.inner().clone());
    let repository = app
        .try_state::<WorkspaceOperations>()
        .map(|state| state.repository_handle());
    let web_server = app
        .try_state::<std::sync::Arc<crate::agent_api_host::AgentApiWebServer>>()
        .map(|state| state.inner().clone());
    let notifications = app
        .try_state::<std::sync::Arc<crate::notifications::AgentDoneToastService>>()
        .map(|state| state.inner().clone());
    let provider_runs = app
        .try_state::<std::sync::Arc<crate::provider_runs::NativeProviderRuns>>()
        .map(|state| state.inner().clone());
    let persistent_voice = app
        .try_state::<crate::live_voice::NativePersistentVoice>()
        .map(|state| state.inner().clone());
    let remote = app
        .try_state::<std::sync::Arc<crate::remote_commands::RemoteDesktopRuntime>>()
        .map(|state| state.inner().clone());
    let outcome = run_shutdown_once(&state, SHUTDOWN_DEADLINE, move || {
        if let Some(web_server) = web_server {
            // Drain workflow/session waits before PTYs disappear underneath them.
            web_server.close();
        }
        if let Some(persistent_voice) = persistent_voice {
            tauri::async_runtime::block_on(persistent_voice.shutdown());
        }
        if let Some(remote) = remote {
            // Join the supervisors after cancelling them: every ssh child is
            // killed before process exit, and terminal input cannot be replayed.
            tauri::async_runtime::block_on(remote.shutdown());
        }
        if let Some(bridge) = bridge {
            // TerminalBridge owns snapshot -> waits -> PTY drain/dispose order.
            bridge.shutdown();
        }
        if let Some(notifications) = notifications {
            // Match Electron: dispose settle timers after the PTYs are gone.
            notifications.shutdown();
        }
        if let Some(provider_runs) = provider_runs {
            // Match Electron: councils, then message runs, before SQLite closes.
            tauri::async_runtime::block_on(provider_runs.dispose());
        }
        if let Some(router) = router {
            router.finish_shutdown();
        }
        if let Some(repository) = repository {
            match repository.lock() {
                Ok(repository) => {
                    repository.close_search_index();
                    // Writers (PTY ledger worker, provider runs, web) are all
                    // stopped above, so fold the WAL into the main file now.
                    if let Err(error) = repository.checkpoint_wal() {
                        tracing::warn!(
                            target = "coterm::storage",
                            %error,
                            "Could not checkpoint the SQLite WAL during shutdown"
                        );
                    }
                }
                Err(_) => tracing::warn!(
                    target = "coterm::storage",
                    "Could not lock the repository during shutdown"
                ),
            }
        }
        GlobalLogger.flush();
    });
    match outcome {
        ShutdownOutcome::Completed => requested_exit_code,
        ShutdownOutcome::TimedOut | ShutdownOutcome::Failed => {
            tracing::error!(
                target = "coterm::desktop",
                "Desktop shutdown exceeded its deadline or failed"
            );
            1
        }
        // A repeated run-loop exit notification cannot start a second disposal.
        ShutdownOutcome::AlreadyStarted => requested_exit_code,
    }
}

#[cfg(windows)]
#[path = "desktop_window/windows_native.rs"]
mod windows_native;

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        fs,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::*;
    #[cfg(target_os = "linux")]
    use coterm_core::AppEventBus;

    struct FakeSecondInstanceHost {
        present: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl SecondInstanceHost for RefCell<FakeSecondInstanceHost> {
        fn has_main_window(&self) -> bool {
            self.borrow().present
        }

        fn recreate_main_window(&self) -> Result<(), String> {
            self.borrow_mut().calls.borrow_mut().push("recreate");
            Ok(())
        }

        fn restore_and_focus_windows(&self) {
            self.borrow_mut()
                .calls
                .borrow_mut()
                .push("restore-show-focus");
        }
    }

    #[test]
    fn desktop_integration_launch_modes_and_channel_identity_are_stable() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
        };
        assert!(should_open_desktop(&args(&["coterm"])));
        assert!(!should_open_desktop(&args(&["coterm", "--host"])));
        assert!(!should_open_desktop(&args(&["coterm", "--summarize-all"])));
        assert!(is_beta_channel(Some(" beta "), "1.5.80"));
        assert!(is_beta_channel(None, "1.5.80-beta.1"));
        assert!(!is_beta_channel(Some("stable"), "1.5.80-beta.1"));
        assert!(configured_beta_channel(
            None,
            "1.5.80",
            "io.coterm.app.beta"
        ));
        assert!(configured_beta_channel(
            None,
            "1.5.80-beta.1",
            "io.coterm.app.beta"
        ));
        assert!(!configured_beta_channel(
            None,
            "1.5.80-beta.1",
            "io.coterm.app"
        ));
        assert!(!configured_beta_channel(
            Some("stable"),
            "1.5.80",
            "io.coterm.app.beta"
        ));
        assert!(!configured_beta_channel(None, "1.5.80", "io.coterm.app"));
        assert!(!configured_beta_channel(
            Some(""),
            "1.5.80-beta.1",
            "io.coterm.app"
        ));
        assert!(!configured_beta_channel(
            Some("garbage"),
            "1.5.80-beta.1",
            "io.coterm.app"
        ));
    }

    #[test]
    fn desktop_integration_window_config_matches_original_lifecycle_defaults() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("valid Tauri config");
        let main = &config["app"]["windows"][0];
        assert_eq!(main["label"], "main");
        assert_eq!(main["width"], 1480);
        assert_eq!(main["height"], 940);
        assert_eq!(main["minWidth"], 1024);
        assert_eq!(main["minHeight"], 700);
        assert_eq!(main["backgroundColor"], "#081016");
        assert_eq!(main["visible"], false);
    }

    #[test]
    fn desktop_integration_second_instance_summary_never_focuses_and_coalesces() {
        let state = DesktopWindowState::new(false);
        let host = RefCell::new(FakeSecondInstanceHost {
            present: true,
            calls: RefCell::new(Vec::new()),
        });
        let args = vec![
            "coterm".to_owned(),
            "--summarize-all".to_owned(),
            "private.txt".to_owned(),
        ];
        handle_second_instance(&args, &state, &host);
        assert!(host.borrow().calls.borrow().is_empty());
        assert!(state.inner.daily_summary_pending.load(Ordering::Acquire));
        assert!(state.take_daily_summary_request());
        assert!(!state.take_daily_summary_request());
    }

    #[test]
    fn desktop_integration_second_instance_restores_or_recreates_without_cwd() {
        let state = DesktopWindowState::new(false);
        let host = RefCell::new(FakeSecondInstanceHost {
            present: true,
            calls: RefCell::new(Vec::new()),
        });
        let args = vec!["coterm".to_owned(), "--unknown-file.txt".to_owned()];
        handle_second_instance(&args, &state, &host);
        assert_eq!(&*host.borrow().calls.borrow(), &["restore-show-focus"]);

        host.borrow_mut().present = false;
        handle_second_instance(&args, &state, &host);
        assert_eq!(
            &*host.borrow().calls.borrow(),
            &["restore-show-focus", "recreate"]
        );
    }

    #[test]
    fn desktop_integration_close_hides_until_real_shutdown() {
        let state = DesktopWindowState::new(false);
        assert!(state.should_hide_on_close(MAIN_WINDOW_LABEL));
        assert!(!state.should_hide_on_close("browser-popout"));
        assert!(state.begin_shutdown());
        assert!(!state.should_hide_on_close(MAIN_WINDOW_LABEL));
        assert!(!state.begin_shutdown());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires xvfb, an isolated Chromium, and the generated production sidecar"]
    fn live_browser_ordered_desktop_shutdown_closes_popout_and_sidecar() {
        tauri::async_runtime::block_on(async {
            let fixture = crate::browser_commands::live_tests::LiveBrowserFixture::new().await;
            let outcome = tokio::time::timeout(Duration::from_secs(90), async {
                fixture.create_popout_session().await;
                let terminals = TerminalBridge::new(&fixture.operations, AppEventBus::default())
                    .expect("create the native terminal participant");
                let app = tauri::test::mock_app();
                app.manage(fixture.router.clone());
                app.manage(fixture.operations.clone());
                app.manage(terminals);
                app.manage(fixture.browser.clone());
                let state = DesktopWindowState::new(false);

                let exit_code = shutdown_services(app.handle(), state.clone(), 0);

                assert_eq!(exit_code, 0);
                assert!(state.shutdown_started());
                fixture
                    .assert_owner_rejects_work("COMMAND_UNAVAILABLE")
                    .await;
            })
            .await;
            if outcome.is_err() {
                fixture.browser.shutdown().await;
            }
            fixture.assert_chromium_stopped().await;
            outcome.expect("Chromium-active desktop shutdown exceeded its 90-second deadline");
        });
    }

    /// Regression: the top-bar "Quit Coterm" button did nothing because no
    /// handler served `app:quit`. Quitting must reply, stop real PTYs through
    /// the ordered shutdown, checkpoint the SQLite WAL and only then exit.
    #[cfg(target_os = "linux")]
    #[test]
    fn quit_command_stops_ptys_flushes_the_ledger_and_then_exits() {
        use coterm_contracts::dto::CreateProjectInput;

        tauri::async_runtime::block_on(async {
            let root = tempfile::TempDir::new().unwrap();
            let home = root.path().join("home");
            let project_path = root.path().join("workspace");
            fs::create_dir(&home).unwrap();
            fs::create_dir(&project_path).unwrap();
            let database = root.path().join("ai-terminal.sqlite");
            let wal = root.path().join("ai-terminal.sqlite-wal");
            let mut repository = coterm_storage::Repository::open(&database).unwrap();
            let project = repository
                .create_project(CreateProjectInput {
                    name: "Quit".to_owned(),
                    workspace_path: project_path.to_string_lossy().into_owned(),
                })
                .unwrap();
            let events = AppEventBus::default();
            let workspace = WorkspaceOperations::new(
                repository,
                "1.5.80-test",
                root.path().join("user-data"),
                events.clone(),
            );
            let manager = coterm_terminal::PtyManager::with_environment(
                crate::test_support::isolated_pty_environment(&home),
            );
            let bridge = TerminalBridge::with_manager(&workspace, events, manager).unwrap();
            let router = CommandRouter::default();
            crate::terminal_bridge::register_terminal_commands(&router, &bridge).unwrap();
            let app = tauri::test::mock_app();
            app.manage(router.clone());
            app.manage(workspace.clone());
            app.manage(bridge.clone());
            let state = DesktopWindowState::new(false);

            // Production passes `app.exit(0)`, which raises ExitRequested and
            // runs exactly this ordered path; the mock runtime cannot exit.
            let (exit_tx, exit_rx) = mpsc::channel::<i32>();
            let handle = app.handle().clone();
            let quit_state = state.clone();
            register_quit_command(&router, move || {
                let exit_tx = exit_tx.clone();
                perform_ordered_exit(
                    &quit_state,
                    0,
                    || {},
                    |state, code| shutdown_services(&handle, state, code),
                    move |code| exit_tx.send(code).unwrap(),
                );
            })
            .unwrap();

            router
                .invoke(
                    "terminal:create",
                    serde_json::json!({"input": {
                        "projectId": project.id,
                        "profile": crate::test_support::SHELL_PROFILE,
                        "cwd": project_path,
                        "title": "quit fixture",
                    }}),
                )
                .await
                .expect("create a real shell PTY");
            assert!(bridge.has_running_project_terminal(&project.id));
            assert!(fs::metadata(&wal).map(|m| m.len()).unwrap_or(0) > 0);

            let reply = router.invoke("app:quit", serde_json::json!({})).await;
            assert_eq!(reply.unwrap(), serde_json::Value::Null);
            // The reply comes back before teardown starts.
            assert!(exit_rx.try_recv().is_err());

            let code = exit_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("app:quit must request the process exit");
            assert_eq!(code, 0);
            assert!(state.shutdown_started());
            assert!(!bridge.has_running_project_terminal(&project.id));
            assert_eq!(fs::metadata(&wal).map(|m| m.len()).unwrap_or(0), 0);
            // A second click after teardown is rejected, never a second shutdown.
            let rejected = router
                .invoke("app:quit", serde_json::json!({}))
                .await
                .unwrap_err();
            assert_eq!(rejected.error.code, "COMMAND_UNAVAILABLE");
        });
    }

    #[test]
    fn desktop_integration_renderer_reload_is_three_per_rolling_five_minutes() {
        let state = DesktopWindowState::new(false);
        let start = Instant::now();
        assert!(state.allow_automatic_reload(MAIN_WINDOW_LABEL, start));
        assert!(state.allow_automatic_reload(MAIN_WINDOW_LABEL, start + Duration::from_secs(1)));
        assert!(state.allow_automatic_reload(MAIN_WINDOW_LABEL, start + Duration::from_secs(2)));
        assert!(!state.allow_automatic_reload(MAIN_WINDOW_LABEL, start + Duration::from_secs(3)));
        assert!(state.allow_automatic_reload(MAIN_WINDOW_LABEL, start + RELOAD_WINDOW));
        // The first expiry admits exactly one new attempt; newer history is not
        // reset by a successful page load.
        assert!(!state.allow_automatic_reload(
            MAIN_WINDOW_LABEL,
            start + RELOAD_WINDOW + Duration::from_millis(1)
        ));
        state.forget_window(MAIN_WINDOW_LABEL);
        assert!(state.allow_automatic_reload(
            MAIN_WINDOW_LABEL,
            start + RELOAD_WINDOW + Duration::from_secs(4)
        ));
    }

    #[test]
    fn desktop_integration_real_exit_prevents_destroys_then_repeats_request_after_cleanup() {
        let state = DesktopWindowState::new(false);
        let events = Arc::new(Mutex::new(Vec::new()));
        let worker_events = Arc::clone(&events);
        let cleanup_state = state.clone();
        perform_ordered_exit(
            &state,
            0,
            || events.lock().unwrap().push("prevent-exit"),
            |state, code| {
                worker_events.lock().unwrap().push("cleanup-start");
                let calls = Arc::clone(&worker_events);
                let outcome = run_shutdown_once(&state, Duration::from_secs(1), move || {
                    calls.lock().unwrap().push("cleanup-complete");
                });
                assert_eq!(outcome, ShutdownOutcome::Completed);
                assert!(Arc::ptr_eq(&state.inner, &cleanup_state.inner));
                code
            },
            |code| {
                assert_eq!(code, 0);
                worker_events.lock().unwrap().push("second-exit-request");
            },
        );
        assert_eq!(
            &*events.lock().unwrap(),
            &[
                "prevent-exit",
                "cleanup-start",
                "cleanup-complete",
                "second-exit-request"
            ]
        );
        let duplicate_events = Arc::clone(&events);
        perform_ordered_exit(
            &state,
            0,
            || duplicate_events.lock().unwrap().push("unexpected-prevent"),
            |_, _| panic!("a completed cleanup must not run twice"),
            |_| panic!("completed cleanup must not schedule a third exit"),
        );
        assert_eq!(events.lock().unwrap().len(), 4);
    }

    #[test]
    fn desktop_integration_shutdown_is_once_bounded_and_orders_cleanup() {
        let state = DesktopWindowState::new(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = Arc::clone(&calls);
        let outcome = run_shutdown_once(&state, Duration::from_secs(1), move || {
            worker_calls.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(outcome, ShutdownOutcome::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let duplicate = run_shutdown_once(&state, Duration::from_secs(1), || {
            panic!("a second exit must not dispose resources twice")
        });
        assert_eq!(duplicate, ShutdownOutcome::AlreadyStarted);

        let timed = DesktopWindowState::new(false);
        let outcome = run_shutdown_once(&timed, Duration::from_millis(1), || {
            thread::sleep(Duration::from_millis(30));
        });
        assert_eq!(outcome, ShutdownOutcome::TimedOut);
        assert!(!timed.should_hide_on_close(MAIN_WINDOW_LABEL));
    }

    #[test]
    fn desktop_integration_navigation_allows_only_the_current_renderer_url() {
        let navigation = RendererNavigation::default();
        let current = tauri::Url::parse("tauri://localhost/").unwrap();
        let same = tauri::Url::parse("tauri://localhost/").unwrap();
        let other = tauri::Url::parse("https://example.com/private?q=secret").unwrap();
        assert!(navigation.allows(&current));
        assert!(!navigation.allows(&other));
        assert!(navigation.allows(&same), "reload remains allowed");
    }

    #[test]
    fn desktop_integration_permissions_grant_only_main_window_microphone() {
        assert_eq!(
            main_window_permission(
                MAIN_WINDOW_LABEL,
                tauri::webview::PermissionKind::Microphone
            ),
            tauri::webview::PermissionResponse::Allow
        );
        for kind in [
            tauri::webview::PermissionKind::Camera,
            tauri::webview::PermissionKind::Geolocation,
            tauri::webview::PermissionKind::ClipboardRead,
            tauri::webview::PermissionKind::Notifications,
            tauri::webview::PermissionKind::Other,
        ] {
            assert_eq!(
                main_window_permission(MAIN_WINDOW_LABEL, kind),
                tauri::webview::PermissionResponse::Deny
            );
        }
        assert_eq!(
            main_window_permission("popup", tauri::webview::PermissionKind::Microphone),
            tauri::webview::PermissionResponse::Deny
        );
    }

    #[test]
    fn desktop_integration_only_http_urls_are_opened_externally() {
        for url in ["https://example.com", "http://127.0.0.1:18000/docs"] {
            assert!(should_open_external(&tauri::Url::parse(url).unwrap()));
        }
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "tauri://localhost",
        ] {
            assert!(!should_open_external(&tauri::Url::parse(url).unwrap()));
        }
    }

    #[test]
    fn desktop_integration_shortcuts_match_original_modifier_and_key_gates() {
        let modifiers = |control, shift, alt, meta| ShortcutModifiers {
            control,
            shift,
            alt,
            meta,
        };
        assert_eq!(
            desktop_shortcut(DesktopKey::R, modifiers(true, true, false, false)),
            Some(DesktopShortcut::Reload)
        );
        assert_eq!(
            desktop_shortcut(DesktopKey::R, modifiers(true, false, false, false)),
            None
        );
        for (alt, meta) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                desktop_shortcut(DesktopKey::R, modifiers(true, true, alt, meta)),
                Some(DesktopShortcut::Reload),
                "manual reload is evaluated before zoom's Alt/Meta rejection"
            );
        }
        assert_eq!(
            desktop_shortcut(DesktopKey::Equal, modifiers(true, true, false, false)),
            Some(DesktopShortcut::Zoom(ZoomAction::Increase))
        );
        assert_eq!(
            desktop_shortcut(DesktopKey::NumpadAdd, modifiers(true, false, false, false)),
            Some(DesktopShortcut::Zoom(ZoomAction::Increase))
        );
        for (key, action) in [
            (DesktopKey::Minus, ZoomAction::Decrease),
            (DesktopKey::NumpadSubtract, ZoomAction::Decrease),
            (DesktopKey::Digit0, ZoomAction::Reset),
            (DesktopKey::Numpad0, ZoomAction::Reset),
        ] {
            assert_eq!(
                desktop_shortcut(key, modifiers(true, false, false, false)),
                Some(DesktopShortcut::Zoom(action))
            );
            assert_eq!(
                desktop_shortcut(key, modifiers(true, false, true, false)),
                None
            );
            assert_eq!(
                desktop_shortcut(key, modifiers(true, false, false, true)),
                None
            );
        }
        assert_eq!(
            desktop_shortcut(DesktopKey::Minus, modifiers(true, true, false, false)),
            None
        );
        assert_eq!(
            desktop_shortcut(DesktopKey::Digit0, modifiers(true, true, false, false)),
            None
        );
        assert_eq!(
            desktop_shortcut(DesktopKey::Equal, modifiers(true, false, true, false)),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_integration_linux_numlock_off_keeps_physical_numpad_zero() {
        use gtk::gdk::keys::constants as keys;
        assert_eq!(linux_shortcut_key(keys::KP_0), Some(DesktopKey::Numpad0));
        assert_eq!(
            linux_shortcut_key(keys::KP_Insert),
            Some(DesktopKey::Numpad0)
        );
        assert_eq!(linux_shortcut_key(keys::Insert), None);
    }

    #[test]
    fn desktop_integration_zoom_steps_include_boundaries_and_off_step_values() {
        let factors = [0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];
        for pair in factors.windows(2) {
            assert_eq!(next_zoom_factor(pair[0], ZoomAction::Increase), pair[1]);
            assert_eq!(next_zoom_factor(pair[1], ZoomAction::Decrease), pair[0]);
        }
        assert_eq!(next_zoom_factor(0.67, ZoomAction::Decrease), 0.67);
        assert_eq!(next_zoom_factor(2.0, ZoomAction::Increase), 2.0);
        assert_eq!(next_zoom_factor(1.115, ZoomAction::Increase), 1.25);
        assert_eq!(next_zoom_factor(1.115, ZoomAction::Decrease), 1.1);
        assert_eq!(next_zoom_factor(1.001, ZoomAction::Decrease), 0.9);
        assert_eq!(next_zoom_factor(1.9995, ZoomAction::Increase), 1.9995);
        assert_eq!(next_zoom_factor(0.6705, ZoomAction::Decrease), 0.6705);
        assert_eq!(next_zoom_factor(1.237, ZoomAction::Reset), 1.0);
    }

    #[test]
    fn desktop_integration_zoom_file_restores_valid_arbitrary_values_and_falls_back() {
        let temp = tempfile::TempDir::new().unwrap();
        for (body, expected) in [
            (r#"{"factor":1.115}"#, 1.115),
            (r#"{"factor":0.67}"#, 0.67),
            (r#"{"factor":2}"#, 2.0),
            (r#"{"factor":1.25,"futureField":true}"#, 1.25),
            (r#"{"factor":"1.375"}"#, 1.375),
            (r#"{"factor":"0X2"}"#, 2.0),
            (r#"{"factor":"0b10"}"#, 2.0),
            (r#"{"factor":"﻿0o1﻿"}"#, 1.0),
            (r#"{"factor":true}"#, 1.0),
        ] {
            fs::write(temp.path().join("ui-zoom.json"), body).unwrap();
            assert_eq!(
                UiZoom::load(temp.path().join("ui-zoom.json")).factor(),
                expected
            );
        }
        for body in [
            "{",
            "null",
            r#"{"factor":null}"#,
            r#"{"factor":"0x1.25"}"#,
            r#"{"factor":0.669}"#,
            r#"{"factor":2.001}"#,
            r#"{"other":1.25}"#,
        ] {
            fs::write(temp.path().join("ui-zoom.json"), body).unwrap();
            assert_eq!(
                UiZoom::load(temp.path().join("ui-zoom.json")).factor(),
                1.0,
                "invalid source: {body}"
            );
        }
        fs::remove_file(temp.path().join("ui-zoom.json")).unwrap();
        assert_eq!(UiZoom::load(temp.path().join("ui-zoom.json")).factor(), 1.0);
    }

    #[tokio::test]
    async fn desktop_integration_zoom_updates_immediately_and_persists_compact_json() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("ui-zoom.json");
        let zoom = UiZoom::load(&path);
        assert_eq!(zoom.apply(ZoomAction::Increase), 1.1);
        assert_eq!(zoom.factor(), 1.1);
        zoom.apply(ZoomAction::Increase);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if fs::read_to_string(&path).is_ok_and(|body| body == r#"{"factor":1.25}"#) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("asynchronous zoom persistence");
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 1);
    }

    #[test]
    fn desktop_integration_glass_is_opt_in_and_never_enabled_on_linux() {
        assert!(glass_enabled_for("win32", true, false));
        assert!(glass_enabled_for("win32", false, true));
        assert!(!glass_enabled_for("win32", false, false));
        for platform in ["linux", "darwin"] {
            assert!(!glass_enabled_for(platform, true, true));
        }
        let active = renderer_dataset_script(true, false);
        assert!(active.contains(r#"["glass", "1"]"#));
        assert!(!active.contains(r#"["titlebar", "1"]"#));
        assert!(active.contains("MutationObserver"));
        assert!(!renderer_dataset_script(false, false).contains("dataset"));
    }

    #[test]
    fn desktop_integration_hidden_titlebar_matches_glass_and_mobile_gates() {
        assert!(hidden_titlebar_for("win32", true, false));
        assert!(!hidden_titlebar_for("win32", true, true));
        assert!(!hidden_titlebar_for("win32", false, false));
        for platform in ["linux", "darwin"] {
            assert!(!hidden_titlebar_for(platform, true, false));
        }
    }

    #[test]
    fn desktop_integration_titlebar_uses_fixed_native_commands_and_drag_exclusions() {
        let active = renderer_dataset_script(true, true);
        for marker in [
            r#"["glass", "1"]"#,
            r#"["titlebar", "1"]"#,
            "data-tauri-drag-region",
            "internal_toggle_maximize",
            "is_maximized",
            "plugin:window|minimize",
            "plugin:window|close",
            "document.fullscreenElement",
            "height:40px",
            "width:46px",
            "#d4d4d4",
        ] {
            assert!(
                active.contains(marker),
                "missing native titlebar marker: {marker}"
            );
        }
        assert!(!active.contains("plugin:window|destroy"));
        assert!(!active.contains("plugin:window|create"));

        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/main.json")).unwrap();
        assert_eq!(capability["windows"], serde_json::json!(["main"]));
        let mut permissions = capability["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|permission| permission.as_str().unwrap())
            .collect::<Vec<_>>();
        permissions.sort_unstable();
        assert_eq!(
            permissions,
            [
                "core:event:allow-listen",
                "core:event:allow-unlisten",
                "core:window:allow-close",
                "core:window:allow-internal-toggle-maximize",
                "core:window:allow-is-maximized",
                "core:window:allow-minimize",
                "core:window:allow-start-dragging",
            ]
        );

        let styles = include_str!("../../src/renderer/src/styles.css");
        assert!(styles.contains(":root[data-titlebar=\"1\"] .topbar"));
        assert!(styles.contains("max(138px"));
        for selector in [
            "button",
            "input",
            "select",
            "a",
            "[role=\"button\"]",
            "[role=\"tab\"]",
        ] {
            assert!(styles.contains(&format!(".topbar {selector}")));
        }
    }

    #[test]
    fn desktop_integration_observation_logs_only_real_renderer_transitions() {
        let mut observation = RendererObservation::default();
        assert!(observation.set_responsive(false).unresponsive);
        assert_eq!(
            observation.set_responsive(false),
            RendererObservationEvents::default(),
            "repeated native notices are not new transitions"
        );
        let stale = observation.begin_recovery_probe().unwrap();
        assert_eq!(
            observation.begin_recovery_probe(),
            Some(stale),
            "a repeated native notice re-arms a dropped completion"
        );
        observation.reset();
        assert!(!observation.complete_recovery_probe(stale).responsive);
        assert!(observation.set_responsive(false).unresponsive);
        let current = observation.begin_recovery_probe().unwrap();
        assert!(observation.complete_recovery_probe(current).responsive);
        assert_eq!(
            observation.set_responsive(true),
            RendererObservationEvents::default()
        );
        assert_eq!(observation.set_fullscreen(true).fullscreen, Some(true));
        assert_eq!(
            observation.set_fullscreen(true),
            RendererObservationEvents::default()
        );
        assert_eq!(observation.set_fullscreen(false).fullscreen, Some(false));
        observation.set_responsive(false);
        observation.begin_recovery_probe().unwrap();
        observation.reset();
        assert!(!observation.probing);
        assert!(!observation.unresponsive);
        assert!(!observation.fullscreen);

        let state = DesktopWindowState::new(false);
        let previous = {
            let mut observations = state.inner.renderer_observations.lock().unwrap();
            let observation = observations
                .entry(MAIN_WINDOW_LABEL.to_owned())
                .or_default();
            observation.set_responsive(false);
            observation.begin_recovery_probe().unwrap()
        };
        state.forget_window(MAIN_WINDOW_LABEL);
        let recreated = {
            let mut observations = state.inner.renderer_observations.lock().unwrap();
            let observation = observations
                .entry(MAIN_WINDOW_LABEL.to_owned())
                .or_default();
            observation.set_responsive(false);
            observation.begin_recovery_probe().unwrap()
        };
        assert_ne!(previous, recreated);
        assert_eq!(
            state.update_renderer_observation(MAIN_WINDOW_LABEL, |observation| {
                observation.complete_recovery_probe(previous)
            }),
            RendererObservationEvents::default(),
            "a pre-destruction callback cannot recover the replacement window"
        );
    }

    #[test]
    fn desktop_integration_bootstrap_and_observation_logging_match_original() {
        use coterm_core::{DesktopLogger, LogEntryFilter, LogLevel};
        let temp = tempfile::TempDir::new().unwrap();
        let logger = DesktopLogger::new(temp.path(), Some(LogLevel::Debug));
        log_bootstrap_platform(&logger, "win32");
        log_bootstrap_platform(&logger, "linux");
        emit_observation_events(
            &logger,
            RendererObservationEvents {
                unresponsive: true,
                ..Default::default()
            },
        );
        emit_observation_events(
            &logger,
            RendererObservationEvents {
                responsive: true,
                fullscreen: Some(true),
                ..Default::default()
            },
        );
        emit_observation_events(
            &logger,
            RendererObservationEvents {
                fullscreen: Some(false),
                ..Default::default()
            },
        );
        let entries = logger.recent_entries(&LogEntryFilter::default());
        let codes = entries
            .iter()
            .map(|entry| entry.msg_code.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            [
                "app.bootstrap.platform",
                "app.renderer.unresponsive",
                "app.renderer.responsive",
                "window.fullscreen.html.enter",
                "window.fullscreen.html.leave",
            ]
        );
        assert_eq!(entries[0].context.as_ref().unwrap()["platform"], "linux");
    }

    #[test]
    fn desktop_integration_csp_remains_renderer_local_without_reporting() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("valid Tauri config");
        assert_eq!(config["app"]["security"]["csp"], serde_json::Value::Null);
        let html = include_str!("../../src/renderer/index.html");
        assert!(html.contains("Content-Security-Policy"));
        assert!(!html.contains("report-uri"));
        assert!(!html.contains("report-to"));
        assert!(!html.contains("securitypolicyviolation"));
        let original = fs::read_to_string("../src/main/index.ts").expect("original TS fixture");
        assert!(!original.contains("onHeadersReceived"));
        assert!(!original.contains("app.csp"));
    }

    #[test]
    fn desktop_integration_original_window_lifecycle_surfaces_are_not_invented() {
        let original = fs::read_to_string("../src/main/index.ts").expect("original TS fixture");
        assert!(!original.contains("setAsDefaultProtocolClient"));
        assert!(!original.contains("\"open-url\""));
        assert!(original.contains("app.requestSingleInstanceLock"));
        assert!(original.contains("details.reason === \"clean-exit\""));
    }
}
