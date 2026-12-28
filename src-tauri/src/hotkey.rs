//! What the user does on the real keyboard and mouse: global hotkeys, Escape twice, a hand on the mouse.

use crate::{
    control::{self, LAST_APP, MARK, Phase, Run},
    overlay,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{self, Sender},
    },
    thread,
};
use tauri::{AppHandle, Emitter};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL},
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook},
        Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_ESCAPE, VK_PACKET, VK_RETURN},
        WindowsAndMessaging::*,
    },
};

/// Whether the last key pressed was the agent's. If it presses a summon hotkey, that must not trigger it.
static AGENT_KEY: AtomicBool = AtomicBool::new(false);

/// Currently registered shortcuts mapped by slot name ("hotkey", "voice_hotkey", "app_hotkey", "guide_hotkey", "stop_hotkey").
static REGISTERED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

#[derive(Clone, Copy)]
pub enum HotkeyAction {
    TogglePill,
    ToggleVoice,
    OpenApp,
    GuideMode,
    StopTask,
}

impl HotkeyAction {
    pub fn slot(self) -> &'static str {
        match self {
            HotkeyAction::TogglePill => "hotkey",
            HotkeyAction::ToggleVoice => "voice_hotkey",
            HotkeyAction::OpenApp => "app_hotkey",
            HotkeyAction::GuideMode => "guide_hotkey",
            HotkeyAction::StopTask => "stop_hotkey",
        }
    }

    fn label(self) -> &'static str {
        match self {
            HotkeyAction::TogglePill => "Toggle floating pill",
            HotkeyAction::ToggleVoice => "Voice mode",
            HotkeyAction::OpenApp => "Open Skydive RE",
            HotkeyAction::GuideMode => "Guide mode",
            HotkeyAction::StopTask => "Emergency stop",
        }
    }
}

pub struct HotkeyBinding {
    pub action: HotkeyAction,
    pub combo: String,
}

/// Registers all configured global hotkeys and returns per-slot error messages (empty when all succeeded).
pub fn bind_all(
    app: &AppHandle,
    bindings: &[HotkeyBinding],
    on_stop: impl Fn(&AppHandle) + Send + Sync + 'static,
) -> HashMap<String, String> {
    let shortcuts = app.global_shortcut();
    let mut errors = HashMap::new();
    let mut seen: HashMap<String, &'static str> = HashMap::new();
    let mut guard = REGISTERED.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let on_stop = Arc::new(on_stop);

    // Build desired map and detect duplicates within our own app first.
    let mut desired: Vec<(HotkeyAction, String)> = Vec::new();
    for binding in bindings {
        let slot = binding.action.slot();
        let combo = binding.combo.trim().to_owned();
        if combo.is_empty() {
            desired.push((binding.action, String::new()));
            continue;
        }
        let norm = combo.to_ascii_lowercase();
        if let Some(other) = seen.insert(norm, binding.action.label()) {
            errors.insert(slot.into(), format!("{combo} is already used for {other}."));
            continue;
        }
        desired.push((binding.action, combo));
    }

    // Unregister any old shortcuts whose slot changed or became empty (allows swapping two hotkeys cleanly).
    let wanted_norm: std::collections::HashSet<String> = desired
        .iter()
        .filter(|(_, c)| !c.is_empty())
        .map(|(_, c)| c.to_ascii_lowercase())
        .collect();
    let old_entries: Vec<(String, String)> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    for (slot, old_combo) in old_entries {
        let still_same = desired
            .iter()
            .any(|(a, c)| a.slot() == slot && c.eq_ignore_ascii_case(&old_combo));
        if !still_same && !wanted_norm.contains(&old_combo.to_ascii_lowercase()) {
            let _ = shortcuts.unregister(old_combo.as_str());
            map.remove(&slot);
        } else if !still_same {
            // Releasing slot mapping so it can be rebound to the new action handler below.
            let _ = shortcuts.unregister(old_combo.as_str());
            map.remove(&slot);
        }
    }

    // Register desired shortcuts.
    for (action, combo) in desired {
        let slot = action.slot();
        if combo.is_empty() {
            map.remove(slot);
            continue;
        }
        if map.get(slot).is_some_and(|existing| existing.eq_ignore_ascii_case(&combo)) && shortcuts.is_registered(combo.as_str()) {
            continue;
        }
        let stop_cb = on_stop.clone();
        let handler = move |app: &AppHandle, _: &_, event: tauri_plugin_global_shortcut::ShortcutEvent| {
            if event.state != ShortcutState::Pressed || AGENT_KEY.load(Relaxed) {
                return;
            }
            match action {
                HotkeyAction::TogglePill => overlay::toggle_pill(app),
                HotkeyAction::ToggleVoice => {
                    overlay::show_pill();
                    let _ = app.emit_to("pill", "hotkey-voice", ());
                }
                HotkeyAction::OpenApp => overlay::show_app(app),
                HotkeyAction::GuideMode => {
                    overlay::summon_pill(app);
                    let _ = app.emit_to("pill", "hotkey-guide", ());
                }
                HotkeyAction::StopTask => stop_cb(app),
            }
        };
        match shortcuts.on_shortcut(combo.as_str(), handler) {
            Ok(()) => {
                map.insert(slot.into(), combo);
            }
            Err(e) => {
                let msg = e.to_string();
                let friendly = if msg.contains("already registered") {
                    format!("{combo} is used by another app. Pick another hotkey.")
                } else {
                    format!("{combo} can't be used: {msg}")
                };
                errors.insert(slot.into(), friendly);
            }
        }
    }
    errors
}

/// Keeps `LAST_APP` current. The calling thread has to pump messages.
pub fn follow_focus() {
    unsafe extern "system" fn switched(_: HWINEVENTHOOK, _: u32, app: HWND, _: i32, _: i32, _: u32, _: u32) {
        LAST_APP.store(app.0 as isize, Relaxed);
    }
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    unsafe {
        LAST_APP.store(GetForegroundWindow().0 as isize, Relaxed);
        SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(switched), 0, 0, flags);
    }
}

enum Sign {
    Stop,
    Mouse,
    /// A click or Enter outside the pill, which in guide mode means the user did the step.
    Step,
}

struct Senses {
    signs: Sender<Sign>,
    escape: Option<u32>,
    hand: Hand,
}

thread_local! {
    static SENSES: RefCell<Option<Senses>> = const { RefCell::new(None) };
}

/// Hooks that let the user stop or pause a task at any moment. Dropping it removes them.
pub struct Watch(u32);

impl Watch {
    pub fn start(app: &AppHandle, run: Arc<Run>, pause_on_mouse: impl Fn() -> bool + Send + 'static) -> Result<Self, String> {
        let (signs, seen) = mpsc::channel();
        let (ready, hooked) = mpsc::channel();
        thread::spawn(move || hold_hooks(signs, ready));
        let app = app.clone();
        // On another thread, because a hook that waits for a lock stalls every key and mouse event in Windows.
        thread::spawn(move || {
            for sign in seen {
                match sign {
                    Sign::Stop => {
                        run.end("Stopped");
                        overlay::close(&app);
                    }
                    Sign::Mouse => {
                        if pause_on_mouse() {
                            run.mouse_moved();
                        }
                    }
                    Sign::Step => run.answer(Phase::Waiting, true),
                }
            }
        });
        hooked.recv().map_err(|e| e.to_string()).flatten().map(Watch).map_err(|e| {
            format!("I didn't start, because Escape and the mouse couldn't have stopped me: {e}")
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.0, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
}

fn hold_hooks(signs: Sender<Sign>, ready: Sender<Result<u32, String>>) {
    SENSES.set(Some(Senses { signs, escape: None, hand: Hand::default() }));
    unsafe {
        // Windows drops hooks that answer late, so this thread goes first and does nothing else.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let module = GetModuleHandleW(None).unwrap_or_default().into();
        let keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), Some(module), 0);
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), Some(module), 0);
        let (Ok(keys), Ok(mouse)) = (keys, mouse) else {
            let _ = ready.send(Err(windows::core::Error::from_thread().message()));
            return; // Windows removes a thread's hooks when it ends
        };
        let _ = ready.send(Ok(GetCurrentThreadId()));
        while GetMessageW(&mut MSG::default(), None, 0, 0).as_bool() {}
        let _ = UnhookWindowsHookEx(keys);
        let _ = UnhookWindowsHookEx(mouse);
    }
    AGENT_KEY.store(false, Relaxed);
}

unsafe extern "system" fn on_key(code: i32, message: WPARAM, event: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && matches!(message.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
        let event = unsafe { *(event.0 as *const KBDLLHOOKSTRUCT) };
        let (key, agent) = (VIRTUAL_KEY(event.vkCode as u16), event.dwExtraInfo == MARK);
        // Text the agent types arrives as VK_PACKET. It cannot trigger a hotkey, and must not mask the user pressing one.
        if key != VK_PACKET {
            AGENT_KEY.store(agent, Relaxed);
        }
        // This still reads the state before the event, so a key held down is not pressed again.
        let held = unsafe { GetAsyncKeyState(event.vkCode as i32) } < 0;
        if !agent && !held {
            SENSES.with_borrow_mut(|senses| {
                let Some(s) = senses else { return };
                if key == VK_ESCAPE && twice(&mut s.escape, event.time) {
                    let _ = s.signs.send(Sign::Stop);
                } else if key == VK_RETURN && !control::focus_is_ours() {
                    let _ = s.signs.send(Sign::Step);
                }
            });
        }
    }
    unsafe { CallNextHookEx(None, code, message, event) }
}

unsafe extern "system" fn on_mouse(code: i32, message: WPARAM, event: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let event = unsafe { *(event.0 as *const MSLLHOOKSTRUCT) };
        SENSES.with_borrow_mut(|senses| match (senses, message.0 as u32) {
            _ if event.dwExtraInfo == MARK => {}
            (Some(s), WM_MOUSEMOVE) => {
                let from = control::cursor(); // where it was before this event
                let moved = s.hand.moved(event.pt.x - from.x, event.pt.y - from.y, event.time);
                if moved > control::screen().0 as f64 / 40.0 {
                    s.hand = Hand::default();
                    let _ = s.signs.send(Sign::Mouse);
                }
            }
            (Some(s), WM_LBUTTONUP | WM_RBUTTONUP) if !control::is_ours(unsafe { WindowFromPoint(event.pt) }) => {
                let _ = s.signs.send(Sign::Step);
            }
            _ => {}
        });
    }
    unsafe { CallNextHookEx(None, code, message, event) }
}

/// True on the second of two presses within a second. Times are in milliseconds and wrap around.
fn twice(last: &mut Option<u32>, now: u32) -> bool {
    let soon = last.is_some_and(|last| now.wrapping_sub(last) <= 1000);
    *last = if soon { None } else { Some(now) };
    soon
}

/// How far one unbroken movement has got from where it began, so that jitter and small knocks add up to nothing.
#[derive(Default)]
struct Hand {
    x: i32,
    y: i32,
    last: u32,
}

impl Hand {
    fn moved(&mut self, dx: i32, dy: i32, now: u32) -> f64 {
        if now.wrapping_sub(self.last) > 250 {
            (self.x, self.y) = (0, 0);
        }
        (self.x, self.y, self.last) = (self.x + dx, self.y + dy, now);
        f64::from(self.x).hypot(f64::from(self.y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_counts_only_twice_within_a_second() {
        let mut last = None;
        assert!(!twice(&mut last, 5000));
        assert!(!twice(&mut last, 6001), "too slow, but it starts a new pair");
        assert!(twice(&mut last, 7001));
        assert!(!twice(&mut last, 7100), "a third press starts over");
        let mut last = Some(u32::MAX - 100);
        assert!(twice(&mut last, 200), "the clock wrapping round is not a long gap");
    }

    #[test]
    fn a_hand_is_told_from_jitter_and_knocks() {
        let mut hand = Hand::default();
        let steps = |hand: &mut Hand, dx: i32, from: u32| (0..30).map(|i| hand.moved(dx, 0, from + i * 8)).fold(0.0, f64::max);
        assert_eq!(steps(&mut hand, 3, 1000), 90.0);
        assert_eq!(hand.moved(20, 0, 2000), 20.0, "a pause ends the movement");
        let jitter = (0..200).map(|i| hand.moved(if i % 2 == 0 { 2 } else { -2 }, 0, 9000 + i * 8)).fold(0.0, f64::max);
        assert!(jitter <= 2.0);
    }
}
