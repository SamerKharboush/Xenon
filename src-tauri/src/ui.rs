use anyhow::Result;
use async_channel::Sender;
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, State, WebviewWindow, Window};
use tokio::sync::RwLock;

use crate::config::{SaveOutcome, XenonConfig};
use crate::events::{AudioEvent, PetState, Utterance};

pub struct AppState {
    pub current_state: PetState,
    pub audio_tx: Sender<AudioEvent>,
}

impl AppState {
    pub fn new(audio_tx: Sender<AudioEvent>) -> Self {
        Self {
            current_state: PetState::Idle,
            audio_tx,
        }
    }
}

/// Reported by the frontend on startup so rendering can be verified without
/// screen capture (which needs Screen Recording permission).
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendReady {
    pub width: u32,
    pub height: u32,
    pub opaque_pixels: u32,
}

#[tauri::command]
pub fn frontend_ready(report: FrontendReady) {
    log::info!(
        "Frontend ready: canvas {}x{}, {} pixels drawn",
        report.width,
        report.height,
        report.opaque_pixels
    );
}

#[tauri::command]
pub fn set_click_through(window: Window, ignore: bool) -> Result<(), String> {
    window
        .set_ignore_cursor_events(ignore)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_pet_state(state: State<'_, AppState>) -> PetState {
    state.current_state.clone()
}

/// User tapped the pet. Greet via the agent loop so the reply is spoken.
#[tauri::command]
pub fn pet_tap(state: State<'_, AppState>) -> Result<(), String> {
    state
        .audio_tx
        .try_send(AudioEvent::Greet)
        .map_err(|e| e.to_string())
}

/// Typed input path (used by the HUD and tests): behaves like a spoken line.
#[tauri::command]
pub fn say(state: State<'_, AppState>, text: String) -> Result<(), String> {
    state
        .audio_tx
        .try_send(AudioEvent::Speech(Utterance { text, confidence: 1.0 }))
        .map_err(|e| e.to_string())
}

/// Barge-in / mute: stop any TTS playback immediately. Callable from the
/// frontend (renderer.js "mute voice" and pet-tap mute paths).
#[tauri::command]
pub fn stop_speaking(runtime: State<'_, crate::runtime::Runtime>) {
    runtime.stop_speaking();
}

/// Start the native window drag from the pet's drag handle.
#[tauri::command]
pub fn start_window_drag(window: Window) -> Result<(), String> {
    window.start_dragging().map_err(|e| e.to_string())
}

/// Manually set the pet to Listening (placeholder for wake-word integration).
#[tauri::command]
pub fn trigger_listen(window: Window) -> Result<(), String> {
    window
        .emit("pet-state", PetState::Listening)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_config(
    config: State<'_, ArcRwLockConfig>,
) -> Result<XenonConfig, String> {
    let mut guard = config.write().await;
    guard.migrate();
    Ok(guard.clone())
}

/// Persist *new_config* and apply it to the shared config so the next
/// agent turn picks up the new provider / model / prompt live. The pet
/// renderer gets the new Performance toggles via a `pet-config` event.
#[tauri::command]
pub async fn update_config(
    app: tauri::AppHandle,
    config: State<'_, ArcRwLockConfig>,
    new_config: XenonConfig,
) -> Result<(), String> {
    // Persist non-empty API keys first, then strip secrets for disk. Keys the
    // store could not persist stay in `unpersisted_secrets` so `save` keeps
    // their plaintext instead of dropping them (F2).
    let mut new_config = new_config;
    {
        let guard = config.read().await;
        // Carry over retained-secret markers from the shared config: a value
        // that failed to persist earlier exists only as plaintext in the shared
        // config, so its marker must survive a Settings save.
        new_config
            .unpersisted_secrets
            .extend(guard.unpersisted_secrets.iter().cloned());
        // A Settings snapshot can predate an MCP mutation (import/add): it may
        // omit a server whose secret could not be persisted and therefore lives
        // only as plaintext in the shared config. Keep such a server so the
        // save cannot drop the only copy of its secret (finding 8).
        for shared_srv in &guard.mcp_servers {
            let holds_retained = shared_srv
                .env_secrets
                .iter()
                .chain(shared_srv.header_secrets.iter())
                .any(|k| {
                    guard
                        .unpersisted_secrets
                        .contains(&crate::mcp::secret_account(&shared_srv.name, k))
                });
            if holds_retained && !new_config.mcp_servers.iter().any(|s| s.name == shared_srv.name) {
                new_config.mcp_servers.push(shared_srv.clone());
            }
        }
    }
    let failed = crate::hub::store_keys(&new_config);
    // Provider accounts this save tried to persist: clear their marker when the
    // write succeeded so `save` stops keeping the plaintext, and keep the
    // marker for accounts that failed. MCP/search markers are managed
    // independently and left untouched (finding 9).
    let provider_accounts: std::collections::HashSet<String> =
        std::iter::once(crate::hub::PRIMARY_ACCOUNT.to_string())
            .chain(new_config.providers.iter().map(|p| p.name.clone()))
            .collect();
    for account in provider_accounts {
        if failed.contains(&account) {
            new_config.unpersisted_secrets.insert(account);
        } else {
            new_config.unpersisted_secrets.remove(&account);
        }
    }
    match new_config.save().map_err(|e| e.to_string())? {
        SaveOutcome::Committed => {}
        SaveOutcome::CommittedUnsynced(e) => {
            log::warn!("config committed but directory sync failed: {e}");
        }
    }
    let mut guard = config.write().await;
    *guard = new_config;
    let _ = app.emit("pet-config", &*guard);
    Ok(())
}

#[cfg(target_os = "macos")]
fn parse_macos_major_version(version: &str) -> Option<u32> {
    version.trim().split('.').next()?.parse().ok()
}

#[cfg(target_os = "macos")]
fn macos_major_version() -> Option<u32> {
    let output = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_macos_major_version(std::str::from_utf8(&output.stdout).ok()?)
}

/// Native Liquid Glass on macOS 26+, visual-effect vibrancy elsewhere.
#[cfg(target_os = "macos")]
fn native_window_effect() -> tauri::window::Effect {
    if macos_major_version().is_some_and(|major| major >= 26) {
        tauri::window::Effect::LiquidGlassRegular
    } else {
        tauri::window::Effect::UnderWindowBackground
    }
}

/// Settings window, created on demand.
///
/// Keeping it out of `tauri.conf.json` means no second WebContent process
/// (and its ~20 MB) is spawned until the user actually opens Settings.
/// Closing the window destroys it; the next open rebuilds it.
pub fn show_settings<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<(), String> {
    // Opening Settings is a user-visible moment to check for updates.
    crate::updater::check_on_settings_open(app);
    if let Some(window) = app.get_webview_window("settings") {
        window.show().map_err(|e| e.to_string())?;
        window.set_focus().map_err(|e| e.to_string())?;
        return Ok(());
    }
    let mut builder = tauri::WebviewWindowBuilder::new(
        app,
        "settings",
        tauri::WebviewUrl::App("settings.html".into()),
    )
    .title("Xenon Settings")
    .inner_size(760.0, 800.0)
    .min_inner_size(480.0, 480.0)
    .resizable(true)
    .decorations(true)
    .transparent(true)
    .shadow(true)
    .title_bar_style(tauri::TitleBarStyle::Overlay)
    .hidden_title(true);
    // Native macOS vibrancy behind the glass control layer. Requires transparent.
    #[cfg(target_os = "macos")]
    {
        builder = builder.effects(
            tauri::window::EffectsBuilder::new()
                .effect(native_window_effect())
                .state(tauri::window::EffectState::FollowsWindowActiveState)
                .radius(12.0)
                .build(),
        );
    }
    builder.build().map_err(|e| e.to_string())?;
    Ok(())
}

/// Settings deep link requested by the onboarding cards ("Connect a big model",
/// "Add plugins"). The settings page reads it once on load and scrolls there.
static PENDING_SETTINGS_SECTION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Consume the pending Settings section (Settings page, on load).
#[tauri::command]
pub fn take_settings_section() -> Option<String> {
    PENDING_SETTINGS_SECTION
        .lock()
        .unwrap()
        .take()
}

/// Onboarding window, created on demand for the same reason as Settings.
pub fn show_onboarding<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("onboarding") {
        window.show().map_err(|e| e.to_string())?;
        window.set_focus().map_err(|e| e.to_string())?;
        return Ok(());
    }
    let mut builder = tauri::WebviewWindowBuilder::new(
        app,
        "onboarding",
        tauri::WebviewUrl::App("onboarding.html".into()),
    )
    .title("Xenon — Permission Setup")
    .inner_size(520.0, 560.0)
    .min_inner_size(480.0, 420.0)
    .resizable(true)
    .decorations(true)
    .transparent(true)
    .shadow(true)
    .title_bar_style(tauri::TitleBarStyle::Overlay)
    .hidden_title(true);
    #[cfg(target_os = "macos")]
    {
        builder = builder.effects(
            tauri::window::EffectsBuilder::new()
                .effect(native_window_effect())
                .state(tauri::window::EffectState::FollowsWindowActiveState)
                .radius(12.0)
                .build(),
        );
    }
    builder.build().map_err(|e| e.to_string())?;
    Ok(())
}

/// Dismiss onboarding for the current app version.
#[tauri::command]
pub fn dismiss_onboarding(
    app: tauri::AppHandle,
    config: State<'_, ArcRwLockConfig>,
) -> Result<(), String> {
    let version = env!("CARGO_PKG_VERSION");
    let mut guard = config.blocking_write();
    guard.onboarding_dismissed_for_version = version.to_string();
    guard.save().map_err(|e| e.to_string())?;
    drop(guard);
    if let Some(win) = app.get_webview_window("onboarding") {
        let _ = win.close();
    }
    Ok(())
}

#[tauri::command]
pub fn open_settings(app: tauri::AppHandle, section: Option<String>) -> Result<(), String> {
    if let Some(section) = section {
        *PENDING_SETTINGS_SECTION.lock().unwrap() = Some(section);
    }
    show_settings(&app)
}

/// Keeps the window click-through only while the cursor is away from the pet.
///
/// A whole-window `set_ignore_cursor_events(true)` at idle (the old behaviour)
/// meant the webview received *no* mouse events at all: no hover, no click, no
/// double-click, so the settings window was unreachable. Hit-testing the cursor
/// in Rust keeps the "click-through when idle" promise while the pet itself
/// stays interactive.
///
/// Uses `NSEvent::mouseLocation()` (thread-safe, no TCC permission) rather than
/// the old `CGEventSource`+`CGEvent` pair, which triggered the Input Monitoring
/// (`kTCCServiceListenEvent`) prompt just to read the cursor.
static TYPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Typed-message input is up: keep the window interactive everywhere.
pub fn set_typing(active: bool) {
    TYPING.store(active, std::sync::atomic::Ordering::Relaxed);
}
fn spawn_hit_test(window: WebviewWindow) {
    std::thread::spawn(move || {
        let mut ignore: Option<bool> = None;

        loop {
            std::thread::sleep(std::time::Duration::from_millis(40));

            let (cursor_x, cursor_y) = match crate::cursor::location() {
                Some(p) => p,
                None => continue,
            };

            let (wx, wy) = match window.outer_position() {
                Ok(p) => (p.x as f64, p.y as f64),
                Err(_) => continue,
            };
            let size = match window.inner_size() {
                Ok(s) => (s.width as f64, s.height as f64),
                Err(_) => continue,
            };

            let cx = wx + size.0 / 2.0;
            // Pet is anchored bottom-center; its feet sit ~30px above the
            // window bottom. Center hit-test on that lower region.
            let cy = wy + size.1 - 100.0;
            let dx = cursor_x - cx;
            let dy = cursor_y - cy;

            // Pet body is ~120px tall / ~120px wide when drawn at 240px sprite.
            let hit_radius = 90.0_f64.max(size.0.min(size.1) / 2.0);
            let over_pet = (dx * dx + dy * dy) <= hit_radius * hit_radius;

            let should_ignore = !over_pet && !TYPING.load(std::sync::atomic::Ordering::Relaxed);
            if ignore != Some(should_ignore) {
                if let Err(e) = window.set_ignore_cursor_events(should_ignore) {
                    log::warn!("hit-test: set_ignore_cursor_events failed: {e}");
                    continue;
                }
                log::info!(
                    "hit-test: cursor=({:.0},{:.0}) pet=({cx},{cy}) r={hit_radius:.0} -> click_through={should_ignore}",
                    cursor_x, cursor_y
                );
                ignore = Some(should_ignore);
            }
        }
    });
}

pub fn setup_window(window: &WebviewWindow) -> Result<()> {
    // Capture the primary screen height on the main thread so the off-thread
    // hit-test can convert Cocoa coordinates (NSScreen is main-thread-only).
    crate::cursor::init_primary_screen_height();
    window.set_always_on_top(true)?;
    window.set_decorations(false)?;
    // Start interactive; spawn_hit_test flips to click-through only while the
    // cursor is off the pet.
    window.set_ignore_cursor_events(false)?;
    window.show()?;
    spawn_hit_test(window.clone());
    Ok(())
}

/// Type alias so Tauri commands can reference the shared config state
/// without a long generic parameter.
pub type ArcRwLockConfig = std::sync::Arc<RwLock<XenonConfig>>;

/// Update the tray tooltip (issue #7). No-op without an app handle.
pub fn update_escalation_badge(app: Option<&tauri::AppHandle>, count: u32, cap: u32) {
    let Some(app) = app else { return };
    let label = format!("Escalations today: {count}/{cap}");
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(format!("Xenon — {label}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_app_state_default() {
        let (tx, _rx) = async_channel::bounded(4);
        let state = AppState::new(tx);
        assert!(matches!(state.current_state, PetState::Idle));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_macos_major_version_parse() {
        assert_eq!(parse_macos_major_version("26.0.1\n"), Some(26));
        assert_eq!(parse_macos_major_version("15.8"), Some(15));
        assert_eq!(parse_macos_major_version("bad"), None);
    }

    /// Ticket 09: window config must stay transparent, frameless, always-on-top.
    #[test]
    fn test_window_config_matches_spec() {
        let raw = include_str!("../tauri.conf.json");
        let value: serde_json::Value = serde_json::from_str(raw).unwrap();
        let win = &value["app"]["windows"][0];

        assert_eq!(win["transparent"], true);
        assert_eq!(win["decorations"], false);
        assert_eq!(win["alwaysOnTop"], true);
        assert_eq!(win["visible"], true);
        assert_eq!(win["backgroundColor"], serde_json::json!([0, 0, 0, 0]));
        assert_eq!(value["app"]["withGlobalTauri"], true);
        assert_eq!(value["build"]["frontendDist"], "../src");

        // Task 5: enlarged to 320x300 so the pet + speech bubble fit above.
        let width = win["width"].as_u64().expect("width");
        let height = win["height"].as_u64().expect("height");
        assert!(width >= 320, "window too narrow for pet + bubble: {width}");
        assert!(height >= 280, "window too short for pet + bubble: {height}");
    }
}