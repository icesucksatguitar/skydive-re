#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture;
mod cli_bridge;
mod control;
mod hotkey;
mod instant;
mod overlay;
mod voice;

use control::{Phase, Run, Speed};
use hotkey::{HotkeyAction, HotkeyBinding};
use instant::{AgentCmd, VoiceShortcut};
use overlay::PillPosition;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{
    AppHandle, Emitter, Manager, WindowEvent,
    ipc::{InvokeBody, Request},
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    webview::{PermissionKind, PermissionResponse},
};

#[derive(Default)]
struct App {
    /// The latest task. It stays here after it is over.
    run: Mutex<Option<Arc<Run>>>,
    settings: Mutex<Settings>,
    hotkey_errors: Mutex<HashMap<String, String>>,
    history: Mutex<Vec<HistoryEntry>>,
    last_status: Mutex<(Phase, String)>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    id: u64,
    text: String,
    kind: String, // "agent" | "guide" | "instant"
    status: String,
    timestamp_ms: u64,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Theme {
    #[default]
    Light,
    Dark,
    System,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    // Existing fields kept identical for backwards compatibility with existing settings.json.
    hotkey: String,
    speed: Speed,
    model: cli_bridge::Model,

    // Hotkeys
    voice_hotkey: String,
    app_hotkey: String,
    guide_hotkey: String,
    stop_hotkey: String,
    voice_hold_mode: bool,

    // Voice & Live Streaming
    voice_mode: bool,
    live_voice: bool,
    instant_commands: bool,
    mic_device_id: String,
    vad_sensitivity: u8,
    silence_ms: u32,
    voice_shortcuts: Vec<VoiceShortcut>,

    // Behavior & Safety
    pause_on_mouse: bool,
    step_limit: u32,
    start_with_pill: bool,
    minimize_to_tray: bool,

    // Appearance
    theme: Theme,
    pill_position: PillPosition,
    pill_x: Option<i32>,
    pill_y: Option<i32>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            hotkey: "Ctrl+Space".into(),
            speed: Speed::Normal,
            model: cli_bridge::Model::Sonnet,
            voice_hotkey: "Ctrl+Shift+Space".into(),
            app_hotkey: "Ctrl+Shift+O".into(),
            guide_hotkey: "Ctrl+Shift+G".into(),
            stop_hotkey: String::new(),
            voice_hold_mode: false,
            voice_mode: false,
            live_voice: true,
            instant_commands: true,
            mic_device_id: String::new(),
            vad_sensitivity: 50,
            silence_ms: 750,
            voice_shortcuts: vec![],
            pause_on_mouse: true,
            step_limit: 50,
            start_with_pill: true,
            minimize_to_tray: true,
            theme: Theme::Light,
            pill_position: PillPosition::BottomCenter,
            pill_x: None,
            pill_y: None,
        }
    }
}

#[derive(Serialize)]
struct LoadResponse {
    settings: Settings,
    hotkey_problem: Option<String>,
    hotkey_errors: HashMap<String, String>,
    phase: Phase,
    status_text: String,
    data_dir: String,
    history: Vec<HistoryEntry>,
}

#[derive(Serialize)]
struct LiveTranscriptResponse {
    text: String,
    is_hallucination: bool,
    matched_key: Option<String>,
    executed_label: Option<String>,
    remainder: Option<String>,
    immediate: bool,
    agent_cmd: Option<AgentCmd>,
    error: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn push_history(app: &AppHandle, text: &str, kind: &str, status: &str) {
    let entry = HistoryEntry {
        id: now_ms(),
        text: text.trim().chars().take(160).collect(),
        kind: kind.into(),
        status: status.into(),
        timestamp_ms: now_ms(),
    };
    let snapshot = {
        let state = app.state::<App>();
        let mut hist = state.history.lock().unwrap();
        hist.insert(0, entry);
        hist.truncate(40);
        hist.clone()
    };
    let _ = app.emit("history-updated", snapshot);
}

fn hotkey_bindings(settings: &Settings) -> Vec<HotkeyBinding> {
    vec![
        HotkeyBinding { action: HotkeyAction::TogglePill, combo: settings.hotkey.clone() },
        HotkeyBinding { action: HotkeyAction::ToggleVoice, combo: settings.voice_hotkey.clone() },
        HotkeyBinding { action: HotkeyAction::OpenApp, combo: settings.app_hotkey.clone() },
        HotkeyBinding { action: HotkeyAction::GuideMode, combo: settings.guide_hotkey.clone() },
        HotkeyBinding { action: HotkeyAction::StopTask, combo: settings.stop_hotkey.clone() },
    ]
}

fn stop_active_run(app: &AppHandle) {
    if let Some(run) = current_run(app) {
        run.end("Stopped");
    }
    overlay::close(app);
}

fn apply_hotkeys(app: &AppHandle, settings: &Settings) -> HashMap<String, String> {
    let errors = hotkey::bind_all(app, &hotkey_bindings(settings), stop_active_run);
    *app.state::<App>().hotkey_errors.lock().unwrap() = errors.clone();
    errors
}

fn persist_settings(app: &AppHandle, settings: &Settings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    let dir = data_dir(app)?;
    let saved = fs::create_dir_all(&dir).and_then(|()| fs::write(dir.join("settings.json"), json));
    saved.map_err(|e| format!("Couldn't save the settings: {e}"))
}

/// Holds the settings and the speech model. WebView2 keeps its own profile there too.
fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_local_data_dir().map_err(|e| e.to_string())
}

fn current_run(app: &AppHandle) -> Option<Arc<Run>> {
    app.state::<App>().run.lock().unwrap().clone()
}

fn is_task_active(app: &AppHandle) -> bool {
    matches!(app.state::<App>().last_status.lock().unwrap().0, Phase::Running | Phase::Paused | Phase::Asking | Phase::Waiting)
}

/// What the pill and dedicated app need when they load.
#[tauri::command(async)]
fn load(app: AppHandle) -> LoadResponse {
    let state = app.state::<App>();
    let settings = state.settings.lock().unwrap().clone();
    let hotkey_errors = state.hotkey_errors.lock().unwrap().clone();
    let hotkey_problem = hotkey_errors.get("hotkey").cloned();
    let (phase, status_text) = state.last_status.lock().unwrap().clone();
    let history = state.history.lock().unwrap().clone();
    let data_dir = data_dir(&app).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    LoadResponse { settings, hotkey_problem, hotkey_errors, phase, status_text, data_dir, history }
}

#[tauri::command(async)]
fn setup_problem() -> Option<String> {
    cli_bridge::setup_problem()
}

#[tauri::command(async)]
fn save_settings(app: AppHandle, mut settings: Settings) -> Result<HashMap<String, String>, String> {
    settings.vad_sensitivity = settings.vad_sensitivity.clamp(5, 100);
    settings.silence_ms = settings.silence_ms.clamp(350, 2500);
    settings.step_limit = settings.step_limit.clamp(5, 250);
    // Validate custom shortcuts before saving.
    for s in &mut settings.voice_shortcuts {
        s.phrase = s.phrase.trim().to_owned();
        s.target = instant::validate_shortcut_target(&s.target)?;
        s.label = s.label.trim().to_owned();
    }
    settings.voice_shortcuts.retain(|s| !s.phrase.is_empty());

    let pos_changed = {
        let state = app.state::<App>();
        let old = state.settings.lock().unwrap().clone();
        old.pill_position != settings.pill_position
    };

    let errors = apply_hotkeys(&app, &settings);
    persist_settings(&app, &settings)?;
    *app.state::<App>().settings.lock().unwrap() = settings.clone();

    if pos_changed {
        overlay::position_pill(settings.pill_position, settings.pill_x, settings.pill_y);
    }

    let _ = app.emit("settings-updated", &settings);
    let _ = app.emit("hotkey-errors", &errors);
    Ok(errors)
}

#[tauri::command(async)]
fn validate_shortcut(target: String) -> Result<String, String> {
    instant::validate_shortcut_target(&target)
}

/// Starts a task, or redirects the one under way.
#[tauri::command(async)]
fn submit(app: AppHandle, text: String, guide: bool) {
    let text = text.trim().to_owned();
    if text.is_empty() {
        return;
    }
    push_history(&app, &text, if guide { "guide" } else { "agent" }, "Running");
    let state = app.state::<App>();
    let mut current = state.run.lock().unwrap();
    if !current.as_ref().is_some_and(|run| run.redirect(&text)) {
        let pages = app.clone();
        let show = move |phase: Phase, text: &str| {
            *pages.state::<App>().last_status.lock().unwrap() = (phase, text.into());
            // These two wait for the user, and the pill may be hidden.
            if matches!(phase, Phase::Asking | Phase::Paused) {
                overlay::show_pill();
            }
            let _ = pages.emit("state", (phase, text));
        };
        let run = Arc::new(Run::new(guide, Box::new(show)));
        *current = Some(run.clone());
        let app = app.clone();
        thread::spawn(move || work(&app, &run, &text));
    }
    drop(current); // moving focus involves the main thread, which takes this lock when the pill gets focus
    control::give_back_focus();
}

fn work(app: &AppHandle, run: &Arc<Run>, task: &str) {
    let _ = run.say(0, "Starting"); // fails only if it was stopped already
    overlay::open(app);
    let model = app.state::<App>().settings.lock().unwrap().model;
    let speed = || app.state::<App>().settings.lock().unwrap().speed;
    let step_limit = || app.state::<App>().settings.lock().unwrap().step_limit;
    let pause_on_mouse = {
        let app = app.clone();
        move || app.state::<App>().settings.lock().unwrap().pause_on_mouse
    };
    let watch = hotkey::Watch::start(app, run.clone(), pause_on_mouse);
    let outcome = match &watch {
        Ok(_) => catch_unwind(AssertUnwindSafe(|| capture::drive(app, run, task, model, speed, step_limit)))
            .unwrap_or_else(|_| Err("Something broke inside the app. Try again.".into())),
        Err(why) => Err(why.clone()),
    };
    // Being signed out shows up as an odd failure in the middle of a task, and the setup check words it better.
    if let Some(ending) = outcome.unwrap_or_else(|why| Some(cli_bridge::setup_problem().unwrap_or(why))) {
        run.end(&ending);
        push_history(app, task, if run.guide { "guide" } else { "agent" }, &ending);
        thread::sleep(Duration::from_secs(6)); // time to read the last drawing and the ending in the corner
    }
    let state = app.state::<App>();
    let current = state.run.lock().unwrap();
    if current.as_ref().is_some_and(|latest| Arc::ptr_eq(latest, run)) {
        overlay::close(app);
    }
}

#[tauri::command(async)]
fn stop(app: AppHandle) {
    stop_active_run(&app);
}

#[tauri::command(async)]
fn pause_run(app: AppHandle) {
    if let Some(run) = current_run(&app) {
        run.pause("Paused");
    }
}

#[tauri::command(async)]
fn resume(app: AppHandle) {
    if let Some(run) = current_run(&app) {
        control::give_back_focus();
        run.resume();
    }
}

#[tauri::command(async)]
fn answer(app: AppHandle, asked: Phase, yes: bool) {
    if let Some(run) = current_run(&app) {
        control::give_back_focus();
        run.answer(asked, yes);
    }
}

#[tauri::command(async)]
fn voice_ready(app: AppHandle) -> Result<bool, String> {
    Ok(voice::model(&data_dir(&app)?).is_file())
}

#[tauri::command(async)]
fn get_voice(app: AppHandle) -> Result<(), String> {
    let dir = data_dir(&app)?;
    voice::download(&dir)?;
    let _ = voice::preload(&voice::model(&dir));
    let _ = app.emit("voice-model-ready", true);
    Ok(())
}

#[tauri::command(async)]
fn preload_voice(app: AppHandle) -> Result<(), String> {
    let path = voice::model(&data_dir(&app)?);
    if path.is_file() {
        voice::preload(&path)?;
    }
    Ok(())
}

/// Mono 16 kHz samples in, words out.
#[tauri::command(async)]
fn transcribe(app: AppHandle, request: Request<'_>) -> Result<String, String> {
    let InvokeBody::Raw(bytes) = request.body() else { return Err("No recording arrived".into()) };
    let (samples, _) = bytes.as_chunks::<4>();
    voice::transcribe(&voice::model(&data_dir(&app)?), samples.iter().map(|b| f32::from_le_bytes(*b)).collect())
}

fn sensitivity_to_rms(sensitivity: u8) -> f32 {
    // sensitivity 0 (least sensitive) -> 0.018 RMS, 50 -> 0.006 RMS, 100 (most sensitive) -> 0.0025 RMS
    let t = (f32::from(sensitivity.clamp(0, 100)) / 100.0).clamp(0.0, 1.0);
    0.018 * (1.0 - t) + 0.0025 * t
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Low-latency streaming transcription that also matches & executes instant commands right in the same IPC call!
#[tauri::command(async)]
fn transcribe_live(app: AppHandle, request: Request<'_>) -> Result<LiveTranscriptResponse, String> {
    let InvokeBody::Raw(bytes) = request.body() else { return Err("No recording arrived".into()) };
    let is_final = request.headers().get("x-final").and_then(|v| v.to_str().ok()) == Some("1");
    let skip_key = request
        .headers()
        .get("x-fired-key")
        .and_then(|v| v.to_str().ok())
        .map(percent_decode)
        .unwrap_or_default();

    let settings = app.state::<App>().settings.lock().unwrap().clone();
    let min_rms = sensitivity_to_rms(settings.vad_sensitivity);
    let (samples, _) = bytes.as_chunks::<4>();
    let pcm: Vec<f32> = samples.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let text = voice::transcribe_live(&voice::model(&data_dir(&app)?), pcm, min_rms)?;
    let is_hallucination = instant::is_hallucination(&text);

    if text.is_empty() || is_hallucination || !settings.instant_commands {
        return Ok(LiveTranscriptResponse {
            text,
            is_hallucination,
            matched_key: None,
            executed_label: None,
            remainder: None,
            immediate: false,
            agent_cmd: None,
            error: None,
        });
    }

    let task_active = is_task_active(&app);
    let Some(matched) = instant::match_command(&text, is_final, task_active, &settings.voice_shortcuts) else {
        return Ok(LiveTranscriptResponse {
            text,
            is_hallucination: false,
            matched_key: None,
            executed_label: None,
            remainder: None,
            immediate: false,
            agent_cmd: None,
            error: None,
        });
    };

    // Never double-execute the same instant command within a single utterance.
    if matched.key == skip_key {
        return Ok(LiveTranscriptResponse {
            text,
            is_hallucination: false,
            matched_key: Some(matched.key),
            executed_label: None,
            remainder: matched.remainder,
            immediate: matched.immediate,
            agent_cmd: None,
            error: None,
        });
    }

    // If it's an agent control command, execute immediately through app handles.
    let (executed_label, agent_cmd, error) = match &matched.action {
        instant::InstantAction::Agent(cmd) => {
            match cmd {
                AgentCmd::Stop => stop_active_run(&app),
                AgentCmd::Pause => {
                    if let Some(run) = current_run(&app) {
                        run.pause("Paused by voice");
                    }
                }
                AgentCmd::Resume => {
                    if let Some(run) = current_run(&app) {
                        control::give_back_focus();
                        run.resume();
                    }
                }
                AgentCmd::OpenApp => overlay::show_app(&app),
                AgentCmd::ShowPill => overlay::summon_pill(&app),
                AgentCmd::HidePill => overlay::hide_pill(&app),
                AgentCmd::GuideOn | AgentCmd::GuideOff | AgentCmd::StopListening => {}
            }
            let lbl = matched.action.label();
            push_history(&app, &text, "instant", &lbl);
            (Some(lbl), Some(*cmd), None)
        }
        action => match instant::execute(action) {
            Ok(lbl) => {
                push_history(&app, &text, "instant", &lbl);
                (Some(lbl), None, None)
            }
            Err(err) => (None, None, Some(err)),
        },
    };

    Ok(LiveTranscriptResponse {
        text,
        is_hallucination: false,
        matched_key: Some(matched.key),
        executed_label,
        remainder: matched.remainder,
        immediate: matched.immediate,
        agent_cmd,
        error,
    })
}

/// Handles a trailing clause like "and search for jazz" after "open youtube" already fired mid-sentence.
#[tauri::command(async)]
fn execute_instant_followup(app: AppHandle, already_key: String, remainder: String) -> Option<String> {
    let action = instant::match_followup(&already_key, &remainder)?;
    match instant::execute(&action) {
        Ok(lbl) => {
            push_history(&app, &remainder, "instant", &lbl);
            Some(lbl)
        }
        Err(_) => None,
    }
}

#[tauri::command]
fn open_app_window(app: AppHandle) {
    overlay::show_app(&app);
}

#[tauri::command]
fn show_pill_cmd(app: AppHandle) {
    overlay::summon_pill(&app);
}

#[tauri::command]
fn hide_pill_cmd(app: AppHandle) {
    overlay::hide_pill(&app);
}

#[tauri::command]
fn toggle_pill_cmd(app: AppHandle) {
    overlay::toggle_pill(&app);
}

#[tauri::command(async)]
fn reset_pill_position(app: AppHandle) -> Result<(), String> {
    let mut settings = app.state::<App>().settings.lock().unwrap().clone();
    settings.pill_position = PillPosition::BottomCenter;
    settings.pill_x = None;
    settings.pill_y = None;
    overlay::position_pill(settings.pill_position, None, None);
    persist_settings(&app, &settings)?;
    *app.state::<App>().settings.lock().unwrap() = settings.clone();
    let _ = app.emit("settings-updated", &settings);
    Ok(())
}

#[tauri::command(async)]
fn save_pill_position(app: AppHandle) {
    if let Some((x, y)) = overlay::pill_coords() {
        let mut settings = app.state::<App>().settings.lock().unwrap().clone();
        if settings.pill_position == PillPosition::Custom {
            settings.pill_x = Some(x);
            settings.pill_y = Some(y);
            let _ = persist_settings(&app, &settings);
            *app.state::<App>().settings.lock().unwrap() = settings;
        }
    }
}

#[tauri::command]
fn set_voice_mode(app: AppHandle, enabled: bool) {
    let _ = app.emit_to("pill", "set-voice-mode", enabled);
}

#[tauri::command]
fn broadcast_voice_state(app: AppHandle, payload: serde_json::Value) {
    let _ = app.emit_to("main", "voice-state", payload);
}

#[tauri::command]
fn clear_history(app: AppHandle) {
    app.state::<App>().history.lock().unwrap().clear();
    let _ = app.emit("history-updated", Vec::<HistoryEntry>::new());
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

fn setup_tray(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let open = MenuItem::with_id(app, "open", "Open Skydive RE", true, None::<&str>)?;
    let toggle_pill = MenuItem::with_id(app, "pill", "Show / Hide Floating Pill", true, None::<&str>)?;
    let toggle_voice = MenuItem::with_id(app, "voice", "Toggle Voice Mode", true, None::<&str>)?;
    let stop_task = MenuItem::with_id(app, "stop", "Stop Current Task", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Skydive RE", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &toggle_pill, &toggle_voice, &stop_task, &sep, &quit_item])?;

    let mut builder = TrayIconBuilder::with_id("skydive-tray")
        .menu(&menu)
        .tooltip("Skydive RE")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => overlay::show_app(app),
            "pill" => overlay::toggle_pill(app),
            "voice" => {
                overlay::show_pill();
                let _ = app.emit_to("pill", "hotkey-voice", ());
            }
            "stop" => stop_active_run(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                overlay::show_app(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    let _ = builder.build(app)?;
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(App {
            last_status: Mutex::new((Phase::Over, String::new())),
            ..Default::default()
        })
        .invoke_handler(tauri::generate_handler![
            load,
            setup_problem,
            save_settings,
            validate_shortcut,
            submit,
            stop,
            pause_run,
            resume,
            answer,
            voice_ready,
            get_voice,
            preload_voice,
            transcribe,
            transcribe_live,
            execute_instant_followup,
            open_app_window,
            show_pill_cmd,
            hide_pill_cmd,
            toggle_pill_cmd,
            reset_pill_position,
            save_pill_position,
            set_voice_mode,
            broadcast_voice_state,
            clear_history,
            quit,
            overlay::fit_pill,
        ])
        // Only our own pages load here, and only microphone access is allowed.
        .on_permission_request(|_, kind| match kind {
            PermissionKind::Microphone => PermissionResponse::Allow,
            _ => PermissionResponse::Deny,
        })
        .on_window_event(|window, event| match event {
            WindowEvent::Focused(true) if window.label() == "pill" => {
                if let Some(run) = current_run(window.app_handle()) {
                    // Not from here: what the main thread tells the pill overtakes what the task has just told it.
                    thread::spawn(move || run.pause("Paused"));
                }
            }
            WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                let to_tray = window.app_handle().state::<App>().settings.lock().unwrap().minimize_to_tray;
                if to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                } else {
                    window.app_handle().exit(0);
                }
            }
            WindowEvent::CloseRequested { .. } => window.app_handle().exit(0),
            _ => {}
        })
        .setup(|app| {
            let saved = fs::read(data_dir(app.handle())?.join("settings.json")).ok();
            let settings: Settings = saved.and_then(|json| serde_json::from_slice(&json).ok()).unwrap_or_default();
            *app.state::<App>().settings.lock().unwrap() = settings.clone();

            hotkey::follow_focus();
            apply_hotkeys(app.handle(), &settings);
            let _ = setup_tray(app.handle());

            // Preload Whisper in background if model is already downloaded so voice mode responds instantly.
            if let Ok(dir) = data_dir(app.handle()) {
                let model = voice::model(&dir);
                if model.is_file() {
                    thread::spawn(move || {
                        let _ = voice::preload(&model);
                    });
                }
            }

            overlay::prepare(
                app.handle(),
                settings.pill_position,
                settings.pill_x,
                settings.pill_y,
                settings.start_with_pill,
            )
        })
        .run(tauri::generate_context!())
        .expect("the app could not start");
}
