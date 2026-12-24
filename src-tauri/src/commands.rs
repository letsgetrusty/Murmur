// Tauri IPC commands backing the main (settings/history) window. The overlay
// is event-driven; the settings window is request/response, so it goes through
// `invoke` handlers here.

use serde::Serialize;
use tauri::{AppHandle, State};

use crate::config::Config;
use crate::AppState;

/// Current config, for the Settings form to populate itself.
#[tauri::command]
pub fn get_config(state: State<AppState>) -> Config {
    state.config.lock().map(|c| c.clone()).unwrap_or_default()
}

// --- Onboarding: guided first-success "Try it" -------------------------------

/// Arm the onboarding test for the given step ("dictation", "read", or anything
/// else to disarm both). While a step is armed, a real key press is routed to a
/// throwaway test that reports back to the onboarding window instead of
/// dictating / reading a selection — see `hotkeys::on_press` and `tts_toggle`.
/// Warms the relevant model on arm so the first press isn't slowed by the load.
#[tauri::command]
pub fn set_onboarding_test(state: State<AppState>, step: String) {
    use std::sync::atomic::Ordering::Release;
    let dictation = step == "dictation";
    let read = step == "read";
    if dictation {
        state.transcriber.warm();
    } else if read {
        state.speaker.warm();
    }
    state.onboarding_test.store(dictation, Release);
    state.onboarding_read_test.store(read, Release);
    if !read {
        // Leaving the read step drops any stale selection.
        if let Ok(mut sel) = state.onboarding_read_selection.lock() {
            sel.clear();
        }
    }
}

/// Report the onboarding sample text the webview currently has selected. Stored
/// for `tts_toggle`'s read test to read aloud — see `AppState::onboarding_read_selection`.
#[tauri::command]
pub fn report_read_selection(state: State<AppState>, text: String) {
    if let Ok(mut sel) = state.onboarding_read_selection.lock() {
        *sel = text;
    }
}

/// Temporarily unregister the global-shortcut chords while the hotkey recorder is
/// capturing. Without this, pressing a currently-bound combo fires its action
/// (e.g. read-aloud) instead of reaching the recorder — you couldn't re-record a
/// key that's already assigned. Paired with `resume_shortcuts`.
#[tauri::command]
pub fn suspend_shortcuts(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    app.global_shortcut()
        .unregister_all()
        .map_err(|e| e.to_string())
}

/// Re-register the chords from config after `suspend_shortcuts`. Clears first so
/// it's a clean slate regardless of what happened while suspended — e.g. a
/// `set_hotkey` capture already registered the new chord, which would otherwise
/// double-register here.
#[tauri::command]
pub fn resume_shortcuts(app: AppHandle, state: State<AppState>) -> Result<(), String> {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    let cfg = state
        .config
        .lock()
        .map(|c| c.clone())
        .map_err(|e| e.to_string())?;
    let _ = app.global_shortcut().unregister_all();
    crate::hotkeys::register(&app, &cfg).map_err(|e| e.to_string())
}

/// Persist an edited config and apply it live. The shared `AppState.config` is
/// what the refiner reads on each refine, so refine model/prompt changes take
/// effect immediately; TTS/mic changes take effect on their next use.
#[tauri::command]
pub fn save_config(state: State<AppState>, config: Config) -> Result<(), String> {
    {
        let mut c = state.config.lock().map_err(|e| e.to_string())?;
        *c = config.clone();
    }
    // Vocabulary biasing + corrections apply live on the next transcribe (no
    // model reload).
    state
        .transcriber
        .set_vocabulary(&config.dictation_vocabulary);
    state
        .transcriber
        .set_corrections(&config.dictation_corrections);
    crate::config::save(&config).map_err(|e| e.to_string())?;
    log::info!("config: saved from settings");
    Ok(())
}

#[derive(Serialize)]
pub struct VoiceOption {
    id: String,
    name: String,
}

/// The choices the Settings dropdowns render (speeds, TTS voices, mics).
#[derive(Serialize)]
pub struct Options {
    speeds: Vec<f32>,
    voices: Vec<VoiceOption>,
    mics: Vec<String>,
}

#[tauri::command]
pub fn get_options(state: State<AppState>) -> Options {
    let provider = state
        .config
        .lock()
        .map(|c| c.tts_provider.clone())
        .unwrap_or_default();
    Options {
        speeds: crate::tts::SPEEDS.to_vec(),
        voices: crate::tts::voices_for(&provider)
            .iter()
            .map(|(id, name)| VoiceOption {
                id: (*id).to_string(),
                name: (*name).to_string(),
            })
            .collect(),
        // Re-enumerate live (not the startup-cached `state.mic_names`) so a mic
        // plugged in after launch shows up when the user opens Settings. Safe
        // here: this command runs off the main thread, well past the startup
        // window where early CoreAudio enumeration crashes the release build —
        // the recorder already enumerates on demand the same way (`audio.rs`).
        mics: crate::audio::list_input_devices(),
    }
}

// Speed/voice/mic go through the same `apply_*` helpers the tray uses, so the
// tray checkmarks and on-disk config stay in lockstep with the window.
#[tauri::command]
pub fn set_speed(app: AppHandle, speed: f32) {
    crate::apply_speed(&app, speed);
}

#[tauri::command]
pub fn set_voice(app: AppHandle, voice_id: String) {
    crate::apply_voice(&app, &voice_id);
}

/// Play a short sample in the current voice, so picking one in Settings gives an
/// instant preview. Call after `set_voice` so it uses the just-selected voice.
/// `name` is the voice's friendly name (e.g. "Puck"). Kokoro caches the rendered
/// clip so replays are instant (`Speaker::preview`); `preview_text` keeps the
/// phrasing identical to the pre-generated cache.
#[tauri::command]
pub fn preview_voice(state: State<AppState>, name: String) {
    let sample = crate::tts::preview_text(&name);
    state.speaker.preview(&sample);
}

#[tauri::command]
pub fn set_mic(app: AppHandle, name: Option<String>) {
    crate::apply_mic(&app, name);
}

/// Rebind a global chord live and persist it. `action` is one of
/// "dictate" | "tts_toggle" | "tts_speed"; `shortcut` is the plugin format.
#[tauri::command]
pub fn set_hotkey(
    app: AppHandle,
    state: State<AppState>,
    action: String,
    shortcut: String,
) -> Result<(), String> {
    let hk = crate::hotkeys::HotkeyAction::parse(&action)
        .ok_or_else(|| format!("unknown hotkey action: {action}"))?;

    let old = {
        let cfg = state.config.lock().map_err(|e| e.to_string())?;
        match action.as_str() {
            "dictate" => cfg.hotkey_dictate.clone(),
            "tts_toggle" => cfg.hotkey_tts.clone(),
            "tts_speed" => cfg.hotkey_tts_speed.clone(),
            _ => return Err(format!("unknown hotkey action: {action}")),
        }
    };

    crate::hotkeys::rebind(&app, hk, &old, &shortcut).map_err(|e| e.to_string())?;

    let snapshot = {
        let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
        match action.as_str() {
            "dictate" => cfg.hotkey_dictate = shortcut.clone(),
            "tts_toggle" => cfg.hotkey_tts = shortcut.clone(),
            "tts_speed" => cfg.hotkey_tts_speed = shortcut.clone(),
            _ => {}
        }
        cfg.clone()
    };
    // Keep the tray's "Read selection (…)" hint in sync with the new chord.
    if action == "tts_toggle" {
        crate::refresh_read_label(&app, &shortcut);
    }
    crate::config::save(&snapshot).map_err(|e| e.to_string())
}

/// Reset every key binding — the alternate chords, the hold-to-talk trigger, and
/// the refine modifier — to their defaults. Re-registers the global chords live
/// (so they work without a restart) and persists. Returns the updated config so
/// the settings UI can re-render its controls.
#[tauri::command]
pub fn reset_hotkeys(
    app: AppHandle,
    state: State<AppState>,
) -> Result<crate::config::Config, String> {
    use crate::config::{
        DEFAULT_DICTATION_TRIGGER, DEFAULT_HOTKEY_DICTATE, DEFAULT_HOTKEY_TTS,
        DEFAULT_HOTKEY_TTS_SPEED, DEFAULT_REFINE_MODIFIER,
    };
    use crate::hotkeys::HotkeyAction;

    // Current chords, so each can be unregistered before rebinding to its default.
    let (old_dictate, old_tts, old_speed) = {
        let cfg = state.config.lock().map_err(|e| e.to_string())?;
        (
            cfg.hotkey_dictate.clone(),
            cfg.hotkey_tts.clone(),
            cfg.hotkey_tts_speed.clone(),
        )
    };

    // Re-register each chord at its default. `rebind` restores the old binding if
    // the new one fails, so a chord never ends up unbound.
    for (action, old, default) in [
        (HotkeyAction::Dictate, &old_dictate, DEFAULT_HOTKEY_DICTATE),
        (HotkeyAction::TtsToggle, &old_tts, DEFAULT_HOTKEY_TTS),
        (HotkeyAction::TtsSpeed, &old_speed, DEFAULT_HOTKEY_TTS_SPEED),
    ] {
        crate::hotkeys::rebind(&app, action, old, default).map_err(|e| e.to_string())?;
    }

    // Persist all keybinding fields at their defaults. The trigger + refine
    // modifier are read live by the Fn tap, so they need no re-registration.
    let snapshot = {
        let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
        cfg.hotkey_dictate = DEFAULT_HOTKEY_DICTATE.to_string();
        cfg.hotkey_tts = DEFAULT_HOTKEY_TTS.to_string();
        cfg.hotkey_tts_speed = DEFAULT_HOTKEY_TTS_SPEED.to_string();
        cfg.dictation_trigger = DEFAULT_DICTATION_TRIGGER.to_string();
        cfg.refine_modifier = DEFAULT_REFINE_MODIFIER.to_string();
        cfg.clone()
    };
    crate::config::save(&snapshot).map_err(|e| e.to_string())?;
    // The read-aloud chord just reset to its default — resync the tray hint.
    crate::refresh_read_label(&app, &snapshot.hotkey_tts);
    log::info!("config: key bindings reset to defaults");
    Ok(snapshot)
}

/// Cumulative local usage totals (refinements, dictations, read-alouds).
#[tauri::command]
pub fn get_usage(state: State<AppState>) -> crate::usage::UsageStats {
    state.usage.lock().map(|u| u.clone()).unwrap_or_default()
}

/// Set the modifier held with Fn for refined dictation. Read live by the Fn
/// tap from the shared config, so it applies without a restart.
#[tauri::command]
pub fn set_refine_modifier(state: State<AppState>, modifier: String) -> Result<(), String> {
    if !["Ctrl", "Shift", "Alt", "Cmd"].contains(&modifier.as_str()) {
        return Err(format!("invalid modifier: {modifier}"));
    }
    let snapshot = {
        let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
        cfg.refine_modifier = modifier.clone();
        cfg.clone()
    };
    crate::config::save(&snapshot).map_err(|e| e.to_string())?;
    log::info!("config: refine modifier → Fn+{modifier}");
    Ok(())
}

/// Set the hold-to-talk trigger key (for keyboards without an Fn key, or to use a
/// dedicated modifier). Read live by the hardware tap, so it applies without a
/// restart. One of "Fn" | "RightCtrl" | "RightAlt" | "RightCmd" | "Ctrl" | "Alt"
/// | "Cmd".
#[tauri::command]
pub fn set_dictation_trigger(state: State<AppState>, trigger: String) -> Result<(), String> {
    const ACCEPTED: &[&str] = &[
        "Fn",
        "RightCtrl",
        "RightAlt",
        "RightCmd",
        "Ctrl",
        "Alt",
        "Cmd",
    ];
    if !ACCEPTED.contains(&trigger.as_str()) {
        return Err(format!("invalid trigger: {trigger}"));
    }
    let snapshot = {
        let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
        cfg.dictation_trigger = trigger.clone();
        cfg.clone()
    };
    crate::config::save(&snapshot).map_err(|e| e.to_string())?;
    log::info!("config: dictation trigger → {trigger}");
    Ok(())
}

/// Retry (or start) a model download after a failure — powers the onboarding
/// "Retry" buttons and any in-app retry. `id` is "whisper" | "llm" | "kokoro".
/// Guarded, so a click while a download is running is a harmless no-op.
#[tauri::command]
pub fn retry_download(app: AppHandle, id: String) -> Result<(), String> {
    let id = match id.as_str() {
        "whisper" => crate::ipc::download::WHISPER,
        "llm" => crate::ipc::download::LLM,
        "kokoro" => crate::ipc::download::KOKORO,
        other => return Err(format!("unknown download id: {other}")),
    };
    crate::spawn_download(&app, id);
    Ok(())
}

// --- Onboarding (first-run setup) --------------------------------------------

/// Live permission + model-download state for the onboarding window to poll.
#[derive(Serialize)]
pub struct OnboardingStatus {
    /// Accessibility grant — the one required permission.
    accessibility: bool,
    /// Microphone: mirrors AVAuthorizationStatus (0 notDetermined, 1 restricted,
    /// 2 denied, 3 authorized).
    microphone: i64,
    /// Whether the default Whisper + refine models are already on disk.
    whisper_ready: bool,
    llm_ready: bool,
    /// Whether the Kokoro neural-voice assets are already on disk.
    kokoro_ready: bool,
    /// Whether the Fn dictation tap is installed and live. Distinct from
    /// `accessibility`: right after a fresh grant the tap installs live (via
    /// `fn_key::try_activate` below) so this flips true without a relaunch — but
    /// in the rare "born disabled" case it stays false and the app must relaunch.
    /// Drives whether the "Try it" step can use the real Fn key now.
    fn_tap_active: bool,
}

#[tauri::command]
pub fn onboarding_status(app: AppHandle, state: State<AppState>) -> OnboardingStatus {
    let (stt_model, llm_model) = state
        .config
        .lock()
        .map(|c| (c.stt_model.clone(), c.llm_model.clone()))
        .unwrap_or_default();
    let whisper_ready = crate::stt::model_path(&stt_model)
        .map(|p| p.exists())
        .unwrap_or(false);
    let accessibility = crate::permissions::accessibility_granted();
    // Accessibility just granted but the Fn tap not live yet? Install it now, so a
    // grant made during onboarding activates Fn without relaunching the app. No-op
    // once the tap is live (or a born-disabled attempt already happened).
    if accessibility {
        crate::fn_key::try_activate(&app);
    }
    OnboardingStatus {
        accessibility,
        microphone: crate::permissions::microphone_status(),
        whisper_ready,
        llm_ready: crate::local_llm::assets_present(&llm_model),
        kokoro_ready: crate::tts::kokoro_assets_present(),
        fn_tap_active: crate::fn_key::is_active(),
    }
}

#[tauri::command]
pub fn open_accessibility_settings() {
    crate::permissions::open_accessibility_settings();
}

#[tauri::command]
pub fn open_microphone_settings() {
    crate::permissions::open_microphone_settings();
}

/// Trigger the macOS microphone-permission prompt and return the resulting
/// authorization status. Uses `AVCaptureDevice.requestAccess`, which reliably
/// raises the TCC dialog and reports the user's actual decision (it blocks until
/// they answer) — run on a blocking pool thread so the async runtime isn't held.
#[tauri::command]
pub async fn request_microphone() -> i64 {
    tauri::async_runtime::spawn_blocking(crate::permissions::request_microphone_access)
        .await
        .unwrap_or_else(|_| crate::permissions::microphone_status())
}

/// Mark onboarding complete, persist it, and land the user in the desktop UI.
/// The caller (onboarding JS) then either relaunches — to activate the Fn tap
/// once Accessibility is granted — or closes the window, so we don't tear the
/// webview down mid-call here. `will_relaunch` mirrors that choice: when a
/// relaunch follows, a settings window shown now would just be torn down, so we
/// drop a one-shot marker the restarted app reads instead; otherwise we open it
/// immediately.
#[tauri::command]
pub fn finish_onboarding(
    app: AppHandle,
    state: State<AppState>,
    will_relaunch: bool,
) -> Result<(), String> {
    let snapshot = {
        let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
        cfg.onboarding_done = true;
        cfg.clone()
    };
    crate::config::save(&snapshot).map_err(|e| e.to_string())?;
    log::info!("onboarding: complete");
    if will_relaunch {
        crate::set_reveal_main_on_launch();
    } else {
        crate::show_main_window(&app);
    }
    Ok(())
}

/// Close the onboarding window. The onboarding JS calls this at Finish when no
/// relaunch is needed — done backend-side (by window label) so it doesn't depend
/// on the webview's global window API, which proved unreliable. `close()` only
/// schedules the teardown, so this command still returns before the webview goes
/// away.
#[tauri::command]
pub fn close_onboarding(app: AppHandle) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("onboarding") {
        let _ = w.close();
    }
}

/// Set the status-overlay anchor ("bottom-center", "top-left", …), persist it,
/// and flash the overlay so the user sees where it lands.
#[tauri::command]
pub fn set_overlay_position(
    app: AppHandle,
    state: State<AppState>,
    position: String,
) -> Result<(), String> {
    let snapshot = {
        let mut c = state.config.lock().map_err(|e| e.to_string())?;
        c.overlay_position = position;
        c.clone()
    };
    crate::config::save(&snapshot).map_err(|e| e.to_string())?;
    crate::preview_overlay_position(&app);
    Ok(())
}

// --- Auto-update -------------------------------------------------------------

/// The staged (already-downloaded) update's info — version, the version it
/// replaces, and release notes — if one is ready. Drives the settings "Restart
/// to update" banner when the window opens after the update was already staged
/// (the live path uses the `update-staged` event, which carries the same shape).
#[tauri::command]
pub fn pending_update_version(state: State<AppState>) -> Option<crate::update::UpdateInfo> {
    state
        .pending_update
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|u| u.info()))
}

/// Apply the staged (already-downloaded + verified) update and relaunch.
#[tauri::command]
pub async fn install_staged_update(app: AppHandle) -> Result<(), String> {
    crate::install_pending(&app).await
}

// --- History -----------------------------------------------------------------

#[tauri::command]
pub fn list_history(
    state: State<AppState>,
    query: String,
    limit: i64,
    offset: i64,
) -> Result<Vec<crate::history::Entry>, String> {
    let conn = state.history.lock().map_err(|e| e.to_string())?;
    crate::history::list(&conn, &query, limit, offset).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_history(state: State<AppState>, id: i64) -> Result<(), String> {
    let conn = state.history.lock().map_err(|e| e.to_string())?;
    crate::history::delete(&conn, id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn clear_history(state: State<AppState>) -> Result<(), String> {
    let conn = state.history.lock().map_err(|e| e.to_string())?;
    crate::history::clear(&conn).map_err(|e| e.to_string())
}

/// Aggregate usage stats for the Insights tab (14-day activity window).
#[tauri::command]
pub fn history_stats(state: State<AppState>) -> Result<crate::history::Stats, String> {
    let conn = state.history.lock().map_err(|e| e.to_string())?;
    crate::history::stats(&conn, 14).map_err(|e| e.to_string())
}

/// Put arbitrary text on the clipboard (used by the History "Copy" button).
#[tauri::command]
pub fn copy_text(text: String) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut c| c.set_text(text))
        .map_err(|e| e.to_string())
}

/// Relaunch the app so a startup-time change (e.g. the STT/TTS engine, built
/// once at launch) takes effect — one click instead of re-running dev.sh.
/// Delegates to `crate::relaunch` (LaunchServices `open`, not `app.restart()`).
#[tauri::command]
pub fn relaunch_app(app: AppHandle) {
    crate::relaunch(&app);
}

/// Murmur's version (compile-time), for the Support tab's "About" card.
#[tauri::command]
pub fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// True for the project's own GitHub pages, the only links the UI opens.
fn is_project_url(url: &str) -> bool {
    url.strip_prefix(crate::diagnostics::REPO)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Open a project GitHub page in the user's default browser. Anything else is
/// refused, so page content can't use this to open a local path, another app's
/// URL scheme, or a site that receives data in its address.
#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    if !is_project_url(&url) {
        return Err("only Murmur's GitHub pages can be opened".into());
    }
    std::process::Command::new("open")
        .arg(&url)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Gather on-device diagnostics (version, macOS, permission + secure-input
/// state, config summary, recent log tail), copy the full report to the
/// clipboard, and open a prefilled GitHub "new issue" page. Returns a short
/// confirmation summary for the UI. The log rides the clipboard (too big for a
/// URL); the URL body carries only the environment block.
#[tauri::command]
pub fn report_bug(app: AppHandle) -> Result<String, String> {
    let report = crate::diagnostics::gather(&app);
    if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(report.full.clone())) {
        // Non-fatal: the prefilled issue still opens with the environment block.
        log::warn!("report_bug: clipboard copy failed: {e}");
    }
    let url = crate::diagnostics::issue_url(&report);
    std::process::Command::new("open")
        .arg(&url)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())?;
    Ok(report.summary)
}

#[cfg(test)]
mod tests {
    use super::is_project_url;

    #[test]
    fn only_project_pages_open() {
        let repo = crate::diagnostics::REPO;
        assert!(is_project_url(repo));
        assert!(is_project_url(&format!("{repo}/compare/v0.3.3...v0.3.4")));
        for bad in [
            "http://github.com/letsgetrusty/Murmur",
            "https://github.com/letsgetrusty/Murmur.evil.com",
            "https://example.com",
            "file:///etc/passwd",
        ] {
            assert!(!is_project_url(bad), "{bad}");
        }
    }
}
