//! Everything that touches the mouse and keyboard: who has the controls right now, how input is injected,
//! and which actions need a yes from the user first.

use crate::cli_bridge::{self, Action, Button, Direction, Leash};
use serde::{Deserialize, Serialize};
use std::{
    mem,
    sync::{
        Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicIsize, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, POINT},
    System::{
        Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
        Threading::GetCurrentProcessId,
    },
    UI::{
        Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationValuePattern, UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID,
            UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
            UIA_SplitButtonControlTypeId, UIA_TabItemControlTypeId, UIA_ValuePatternId,
        },
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::{
            GA_ROOT, GA_ROOTOWNER, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
            GetWindowThreadProcessId, SM_CXSCREEN, SM_CYSCREEN, SM_SWAPBUTTON, SetForegroundWindow, WHEEL_DELTA, WindowFromPoint,
        },
    },
};

/// Stamped on every event we inject, so the hooks can tell the agent's input from anyone else's.
pub const MARK: usize = 0x51D1;

/// The app the user was last in. The hook thread keeps it up to date; our own windows never count.
pub static LAST_APP: AtomicIsize = AtomicIsize::new(0);

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Running,
    /// The user took the controls: they moved the mouse or went to the pill.
    Paused,
    /// A yes or no question is on the pill.
    Asking,
    /// Guide mode: the user is doing the step we pointed at.
    Waiting,
    #[default]
    Over,
}

#[derive(Debug, PartialEq)]
pub enum Halt {
    /// Paused, redirected or stopped, so whatever was under way is stale.
    Changed,
    /// Typing stopped before an Enter that needs the user's yes.
    Enter,
    Failed(String),
}

/// One task, and the one lock that decides whether its input may reach the PC. Injecting holds the lock, and
/// pausing, redirecting and stopping take it, so once any of those returns nothing more goes out.
pub struct Run {
    state: Mutex<State>,
    changed: Condvar,
    /// Called under the lock, so the pill can never show an older state after a newer one.
    show: Box<dyn Fn(Phase, &str) + Send + Sync>,
    pub guide: bool,
}

struct State {
    phase: Phase,
    /// Goes up whenever the user steps in, so that work begun before then can tell it is stale.
    epoch: u32,
    /// When the user last set the agent going.
    go: Instant,
    redirects: Vec<String>,
    answer: bool,
    leash: Option<Leash>,
    /// The button-up event we owe Windows while a drag is in progress.
    held: Option<MOUSE_EVENT_FLAGS>,
}

impl Run {
    pub fn new(guide: bool, show: Box<dyn Fn(Phase, &str) + Send + Sync>) -> Self {
        let (phase, go, redirects) = (Phase::Running, Instant::now(), vec![]);
        let state = State { phase, epoch: 0, go, redirects, answer: false, leash: None, held: None };
        Run { state: Mutex::new(state), changed: Condvar::new(), show, guide }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Stop has to work even after a panic on another thread.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock, but only if nothing has changed since `epoch`.
    fn current(&self, epoch: u32) -> Result<MutexGuard<'_, State>, Halt> {
        let state = self.lock();
        if state.phase == Phase::Running && state.epoch == epoch { Ok(state) } else { Err(Halt::Changed) }
    }

    /// Takes the controls away from the agent, whatever it is in the middle of.
    fn step_in(&self, mut state: MutexGuard<'_, State>, phase: Phase, text: &str) {
        state.epoch += 1;
        state.phase = phase;
        if let Some(release) = state.held.take() {
            // Escape calls a drag off. Just letting go would drop the thing wherever it is by now.
            let _ = inject(&[key(VK_ESCAPE, false), key(VK_ESCAPE, true), mouse(release, 0)]);
        }
        if phase == Phase::Over {
            state.leash = None; // kills the claude process
        } else if let Some(pipe) = state.leash.as_ref().map(|leash| leash.pipe.clone()) {
            // On its own thread: if the CLI ever stops reading, this write must not hold up a later stop.
            thread::spawn(move || cli_bridge::interrupt(&pipe));
        }
        (self.show)(phase, text);
        self.changed.notify_all();
    }

    /// The hand that just clicked Go or Allow is often still moving, so the first second does not count.
    pub fn mouse_moved(&self) {
        if self.lock().go.elapsed() > Duration::from_secs(1) {
            self.pause("Paused, because you moved the mouse");
        }
    }

    pub fn pause(&self, why: &str) {
        let state = self.lock();
        // Guide mode never touches the mouse, so there is nothing to take back.
        if state.phase == Phase::Running && !self.guide {
            self.step_in(state, Phase::Paused, why);
        }
    }

    pub fn resume(&self) {
        let mut state = self.lock();
        if state.phase == Phase::Paused {
            (state.phase, state.go) = (Phase::Running, Instant::now());
            (self.show)(Phase::Running, "Picking up again");
            self.changed.notify_all();
        }
    }

    /// Drops the current plan for a new instruction. False if the task is already over.
    pub fn redirect(&self, instruction: &str) -> bool {
        let mut state = self.lock();
        if state.phase == Phase::Over {
            return false;
        }
        state.go = Instant::now();
        state.redirects.push(instruction.into());
        self.step_in(state, Phase::Running, "Changing course");
        true
    }

    /// Ends the task and kills its claude process. Later calls do nothing, so the first reason is the one shown.
    pub fn end(&self, text: &str) {
        let state = self.lock();
        if state.phase != Phase::Over {
            self.step_in(state, Phase::Over, text);
        }
    }

    /// The user's answer to a question (`Asking`), or word that they did the step we pointed at (`Waiting`).
    pub fn answer(&self, asked: Phase, yes: bool) {
        let mut state = self.lock();
        if state.phase == asked && matches!(asked, Phase::Asking | Phase::Waiting) {
            state.answer = yes;
            (state.phase, state.go) = (Phase::Running, Instant::now());
            (self.show)(Phase::Running, "Thinking");
            self.changed.notify_all();
        }
    }

    /// Hands over the claude process. If the task was stopped while it was starting, it is killed here.
    pub fn hold_leash(&self, leash: Leash) {
        let mut state = self.lock();
        if state.phase != Phase::Over {
            state.leash = Some(leash);
        }
    }

    /// Blocks while paused. Then the epoch to act under and any new instructions, or None once the task is over.
    pub fn ready(&self) -> Option<(u32, Vec<String>)> {
        let wait = self.changed.wait_while(self.lock(), |state| state.phase == Phase::Paused);
        let mut state = wait.unwrap_or_else(PoisonError::into_inner);
        (state.phase != Phase::Over).then(|| (state.epoch, mem::take(&mut state.redirects)))
    }

    pub fn check(&self, epoch: u32) -> Result<(), Halt> {
        self.current(epoch).map(drop)
    }

    /// Shows what the agent is doing, unless that is no longer true.
    pub fn say(&self, epoch: u32, text: &str) -> Result<(), Halt> {
        let _state = self.current(epoch)?;
        (self.show)(Phase::Running, text);
        Ok(())
    }

    /// Puts a question or a guide step to the user and blocks until they deal with it.
    pub fn ask(&self, epoch: u32, phase: Phase, text: &str) -> Result<bool, Halt> {
        let mut state = self.current(epoch)?;
        state.phase = phase;
        (self.show)(phase, text);
        let wait = self.changed.wait_while(state, |state| state.phase == phase);
        let state = wait.unwrap_or_else(PoisonError::into_inner);
        if state.epoch == epoch { Ok(state.answer) } else { Err(Halt::Changed) }
    }

    /// Sleeps, but wakes at once if the user steps in.
    pub fn rest(&self, epoch: u32, ms: u64) -> Result<(), Halt> {
        let state = self.current(epoch)?;
        let time = Duration::from_millis(ms);
        let wait = self.changed.wait_timeout_while(state, time, |state| state.epoch == epoch);
        let (state, _) = wait.unwrap_or_else(PoisonError::into_inner);
        if state.epoch == epoch { Ok(()) } else { Err(Halt::Changed) }
    }

    /// The only way out to the mouse and keyboard while a task runs.
    fn send(&self, epoch: u32, inputs: &[INPUT]) -> Result<(), Halt> {
        let mut state = self.current(epoch)?;
        if inputs[0].r#type == INPUT_KEYBOARD && focus_is_ours() {
            return Err(Halt::Changed); // the user just went to the pill, and these keys would land in it
        }
        for input in inputs.iter().filter(|input| input.r#type == INPUT_MOUSE) {
            let flags = unsafe { input.Anonymous.mi.dwFlags };
            if flags.contains(MOUSEEVENTF_LEFTDOWN) {
                state.held = Some(MOUSEEVENTF_LEFTUP);
            } else if flags.contains(MOUSEEVENTF_RIGHTDOWN) {
                state.held = Some(MOUSEEVENTF_RIGHTUP);
            } else if flags.contains(MOUSEEVENTF_LEFTUP) || flags.contains(MOUSEEVENTF_RIGHTUP) {
                state.held = None;
            }
        }
        inject(inputs).map_err(Halt::Failed)
    }

    /// Carries out one mouse or keyboard action. `at` turns screenshot pixels into physical ones. If `unsure`, an
    /// Enter may send off more than is typed here.
    pub fn perform(&self, epoch: u32, action: &Action, at: impl Fn(i32, i32) -> POINT, speed: Speed, mut unsure: bool) -> Result<(), Halt> {
        match action {
            Action::Click { x, y, button, .. } => {
                let to = at(*x, *y);
                let (down, up) = buttons(*button == Button::Right);
                self.glide(epoch, to, speed)?;
                // One batch, so a hand resting on the mouse cannot nudge the cursor between arriving and clicking.
                let mut inputs = vec![move_to(to), mouse(down, 0), mouse(up, 0)];
                if *button == Button::Double {
                    inputs.extend([mouse(down, 0), mouse(up, 0)]);
                }
                self.send(epoch, &inputs)
            }
            Action::Drag { x, y, to_x, to_y, .. } => {
                let (from, to) = (at(*x, *y), at(*to_x, *to_y));
                let (down, up) = buttons(false);
                self.glide(epoch, from, speed)?;
                self.send(epoch, &[move_to(from), mouse(down, 0)])?;
                self.rest(epoch, 80)?; // apps need a moment to see a press become a drag
                self.glide(epoch, to, speed)?;
                self.rest(epoch, 80)?;
                self.send(epoch, &[move_to(to), mouse(up, 0)])
            }
            Action::Scroll { x, y, direction, amount, .. } => {
                self.glide(epoch, at(*x, *y), speed)?;
                let (wheel, sign) = match direction {
                    Direction::Up => (MOUSEEVENTF_WHEEL, 1),
                    Direction::Down => (MOUSEEVENTF_WHEEL, -1),
                    Direction::Right => (MOUSEEVENTF_HWHEEL, 1),
                    Direction::Left => (MOUSEEVENTF_HWHEEL, -1),
                };
                for _ in 0..*amount {
                    self.send(epoch, &[mouse(wheel, sign * WHEEL_DELTA as i32)])?;
                    self.rest(epoch, 25)?;
                }
                Ok(())
            }
            Action::Type { text, .. } => {
                for c in text.chars() {
                    if c == '\n' && mem::take(&mut unsure) {
                        self.rest(epoch, 150)?;
                        let enter = Action::Type { text: "\n".into(), reason: String::new() };
                        if risk(&enter, &Target::find(None), "").is_some() {
                            return Err(Halt::Enter);
                        }
                    }
                    unsure |= c == '\t'; // on to something nobody has checked, and Enter might press it
                    let strokes = match c {
                        '\n' => vec![key(VK_RETURN, false), key(VK_RETURN, true)],
                        '\t' => vec![key(VK_TAB, false), key(VK_TAB, true)],
                        // Both halves of an emoji go down before either comes up, or some apps take them for two characters.
                        c => {
                            let units: Vec<u16> = c.encode_utf16(&mut [0; 2]).to_vec();
                            [false, true].iter().flat_map(|&up| units.iter().map(move |&u| unit(u, up))).collect()
                        }
                    };
                    self.send(epoch, &strokes)?;
                    thread::sleep(Duration::from_millis(speed.per_key()));
                }
                Ok(())
            }
            Action::Hotkey { keys, .. } => {
                let keys = chord(keys).ok_or_else(|| Halt::Failed(format!("Unknown keys: {keys:?}")))?;
                // One batch, so a stop can never leave Ctrl or Win stuck down.
                let down = keys.iter().map(|&vk| key(vk, false));
                let up = keys.iter().rev().map(|&vk| key(vk, true));
                self.send(epoch, &down.chain(up).collect::<Vec<_>>())
            }
            Action::Annotate { .. } | Action::Confirm { .. } | Action::Done { .. } => Ok(()),
        }
    }

    /// Moves the cursor along an eased path, checking at every step that the agent still has the controls.
    fn glide(&self, epoch: u32, to: POINT, speed: Speed) -> Result<(), Halt> {
        let from = cursor();
        let (dx, dy) = ((to.x - from.x) as f64, (to.y - from.y) as f64);
        let seconds = speed.sweep() * (0.3 + 0.7 * dx.hypot(dy) / screen().0 as f64);
        let start = Instant::now();
        loop {
            let t = (start.elapsed().as_secs_f64() / seconds).min(1.0);
            let eased = t * t * (3.0 - 2.0 * t);
            let x = from.x + (dx * eased).round() as i32;
            let y = from.y + (dy * eased).round() as i32;
            self.send(epoch, &[move_to(POINT { x, y })])?;
            if t >= 1.0 {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(8));
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speed {
    Deliberate,
    #[default]
    Normal,
    Fast,
}

impl Speed {
    /// Seconds for the cursor to cross the whole screen.
    fn sweep(self) -> f64 {
        match self {
            Speed::Deliberate => 1.6,
            Speed::Normal => 0.7,
            Speed::Fast => 0.2,
        }
    }

    /// Milliseconds between typed characters.
    fn per_key(self) -> u64 {
        match self {
            Speed::Deliberate => 40,
            Speed::Normal => 12,
            Speed::Fast => 3,
        }
    }
}

/// The primary monitor in physical pixels. True only because Tauri makes the process per-monitor DPI aware.
pub fn screen() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

pub fn cursor() -> POINT {
    let mut at = POINT::default();
    // Fails only on the secure desktop, where nothing we inject arrives either.
    let _ = unsafe { GetCursorPos(&mut at) };
    at
}

fn inject(inputs: &[INPUT]) -> Result<(), String> {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() { Ok(()) } else { Err("Windows blocked the input. An admin prompt may be open.".into()) }
}

fn mouse_event(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    let mi = MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: MARK };
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    mouse_event(flags, 0, 0, data)
}

fn move_to(to: POINT) -> INPUT {
    let (w, h) = screen();
    mouse_event(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, absolute(to.x, w), absolute(to.y, h), 0)
}

/// Absolute moves run from 0 to 65536 across the monitor and Windows rounds down, so round up to hit the exact pixel.
fn absolute(pixel: i32, size: i32) -> i32 {
    (pixel * 65536 + size - 1) / size
}

/// Down and up events for a button. A left-handed mouse setting swaps what the flags mean.
fn buttons(right: bool) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    if right != swapped { (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP) } else { (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP) }
}

fn key_event(vk: VIRTUAL_KEY, scan: u16, mut flags: KEYBD_EVENT_FLAGS, up: bool) -> INPUT {
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    let ki = KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: MARK };
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }
}

fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    // Without the extended flag these arrive as numpad keys, and Shift+arrow stops selecting.
    const EXTENDED: [VIRTUAL_KEY; 13] = [
        VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN, VK_HOME, VK_END, VK_PRIOR, VK_NEXT, VK_INSERT, VK_DELETE, VK_LWIN, VK_APPS, VK_SNAPSHOT,
    ];
    let flags = if EXTENDED.contains(&vk) { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
    let scan = unsafe { MapVirtualKeyW(vk.0.into(), MAPVK_VK_TO_VSC) } as u16;
    key_event(vk, scan, flags, up)
}

/// One UTF-16 unit typed as itself, whatever the keyboard layout.
fn unit(u: u16, up: bool) -> INPUT {
    key_event(VIRTUAL_KEY(0), u, KEYEVENTF_UNICODE, up)
}

/// The keys to press, modifiers first, for names as Claude writes them: "ctrl", "enter", "f5", "a", "+".
pub fn chord(names: &[String]) -> Option<Vec<VIRTUAL_KEY>> {
    const MODIFIERS: [VIRTUAL_KEY; 4] = [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN];
    let mut keys = vec![];
    for name in names {
        let vk = match name.to_lowercase().as_str() {
            "ctrl" | "control" => VK_CONTROL,
            "alt" => VK_MENU,
            "shift" => VK_SHIFT,
            "win" | "windows" | "super" | "meta" | "cmd" => VK_LWIN,
            "enter" | "return" => VK_RETURN,
            "tab" => VK_TAB,
            "esc" | "escape" => VK_ESCAPE,
            "space" | " " => VK_SPACE,
            "backspace" => VK_BACK,
            "delete" | "del" => VK_DELETE,
            "insert" | "ins" => VK_INSERT,
            "home" => VK_HOME,
            "end" => VK_END,
            "pageup" | "pgup" | "page_up" => VK_PRIOR,
            "pagedown" | "pgdn" | "page_down" => VK_NEXT,
            "up" | "arrowup" => VK_UP,
            "down" | "arrowdown" => VK_DOWN,
            "left" | "arrowleft" => VK_LEFT,
            "right" | "arrowright" => VK_RIGHT,
            "menu" | "apps" => VK_APPS,
            "printscreen" | "prtsc" => VK_SNAPSHOT,
            "volumeup" | "vol_up" => VK_VOLUME_UP,
            "volumedown" | "vol_down" => VK_VOLUME_DOWN,
            "volumemute" | "mute" => VK_VOLUME_MUTE,
            "mediaplaypause" | "playpause" => VK_MEDIA_PLAY_PAUSE,
            "medianext" | "nexttrack" => VK_MEDIA_NEXT_TRACK,
            "mediaprev" | "prevtrack" => VK_MEDIA_PREV_TRACK,
            name => match name.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
                Some(n @ 1..=24) => VIRTUAL_KEY(VK_F1.0 + n - 1),
                _ => {
                    let mut units = name.encode_utf16();
                    let (Some(unit), None) = (units.next(), units.next()) else { return None };
                    // Low byte is the key on this layout, bit 8 means it needs Shift, -1 means it has none.
                    let scan = unsafe { VkKeyScanW(unit) };
                    if scan == -1 {
                        return None;
                    }
                    if scan & 0x100 != 0 {
                        keys.push(VK_SHIFT);
                    }
                    VIRTUAL_KEY(scan as u16 & 0xff)
                }
            },
        };
        keys.push(vk);
    }
    keys.sort_by_key(|vk| !MODIFIERS.contains(vk));
    keys.dedup();
    // One combination, not a sequence: with Tab and then Enter, nobody would have checked what the Enter presses.
    let others = keys.iter().filter(|vk| !MODIFIERS.contains(vk)).count();
    (!keys.is_empty() && others <= 1).then_some(keys)
}

/// Immediately injects a safe local hotkey chord (used by instant voice commands like mute / new tab).
pub fn send_hotkey_now(names: &[String], repeat: u8) -> Result<(), String> {
    let keys = chord(names).ok_or_else(|| format!("Unknown keys: {names:?}"))?;
    let down = keys.iter().map(|&vk| key(vk, false));
    let up = keys.iter().rev().map(|&vk| key(vk, true));
    let single: Vec<INPUT> = down.chain(up).collect();
    for _ in 0..repeat.max(1) {
        inject(&single)?;
    }
    Ok(())
}

/// Whether keys pressed now would land in our own pill.
pub fn focus_is_ours() -> bool {
    is_ours(unsafe { GetForegroundWindow() })
}

pub fn is_ours(window: HWND) -> bool {
    let mut pid = 0;
    unsafe {
        // The one behind it all, because the page inside our windows and the menus it opens belong to a WebView2 process.
        GetWindowThreadProcessId(GetAncestor(window, GA_ROOTOWNER), Some(&mut pid));
        pid == GetCurrentProcessId()
    }
}

/// Returns keyboard focus to the app behind the pill. Only call this in answer to something the user did on the pill.
pub fn give_back_focus() {
    if focus_is_ours() {
        // If that app has closed this fails, and `focus_is_ours` keeps the agent from typing into the pill.
        let _ = unsafe { SetForegroundWindow(HWND(LAST_APP.load(Relaxed) as _)) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Risk { Delete, Send, Submit, Command, Paste }

/// Names of buttons, links and menu items that do something hard to take back.
const RISKY_NAMES: [(Risk, &[&str]); 3] = [
    (
        Risk::Delete,
        &[
            "delete", "remove", "erase", "discard", "uninstall", "recycle bin", "empty trash", "empty bin", "move to trash", "move to bin",
        ],
    ),
    (Risk::Send, &["send", "reply", "post", "repost", "publish", "tweet", "comment"]),
    (
        Risk::Submit,
        &[
            "submit", "pay", "buy", "purchase", "checkout", "check out", "make payment", "make a payment", "complete payment",
            "place order", "place your order", "order now", "complete order", "complete your order", "complete my order",
            "complete booking", "book now", "subscribe", "donate", "transfer", "confirm",
        ],
    ),
];

/// The same in Claude's own words. Narrower, because "Is this the right post?" and "Confirm the address" are harmless.
const RISKY_REASONS: [(Risk, &[&str]); 3] = [
    (
        Risk::Delete,
        &[
            "delete", "deleting", "erase", "erasing", "discard", "discarding", "uninstall", "uninstalling", "remove", "removing",
            "emptying the trash", "emptying the bin", "emptying the recycle bin", "formatting the drive", "formatting the disk",
        ],
    ),
    (Risk::Send, &["send", "sending", "publish", "publishing", "posting", "post this", "post your", "reply to"]),
    (
        Risk::Submit,
        &[
            "submit", "submitting", "pay", "paying", "buy", "buying", "purchase", "purchasing", "checkout", "ordering", "place the order",
            "place your order", "placing the order", "placing your order", "completing the order", "completing your order",
            "confirming the order", "completing the payment", "confirming the payment", "making the payment",
        ],
    ),
];

/// Terminal commands that only look. Everything else in a terminal asks first.
const LOOKS: [&str; 24] = [
    "cat", "cd", "clear", "cls", "dir", "echo", "exit", "findstr", "git diff", "git log", "git status", "grep", "head", "help",
    "hostname", "ipconfig", "ls", "ping", "pwd", "tail", "tree", "type", "where", "whoami",
];

/// First words that make a line a system-changing command even outside a terminal, such as in the Run box.
const COMMANDS: [&str; 36] = [
    "bash", "bcdedit", "certutil", "cmd", "conhost", "cscript", "curl", "del", "diskpart", "erase", "forfiles", "format", "icacls",
    "mshta", "msiexec", "net", "powershell", "pwsh", "rd", "reg", "regsvr32", "remove-item", "rm", "rmdir", "rundll32", "sc",
    "schtasks", "shutdown", "ssh", "takeown", "vssadmin", "winget", "wmic", "wscript", "wsl", "wt",
];

/// Window classes where a line is only text, even if it starts like a command: "Net income by region".
const BROWSERS: [&str; 2] = ["Chrome_WidgetWin_1", "MozillaWindowClass"];
const EDITORS: [&str; 4] = ["Notepad", "OpusApp", "XLMAIN", "PPTFrameClass"];

/// Lowercase words with single spaces, so phrases can be matched whole.
fn words(text: &str) -> String {
    let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect();
    format!(" {} ", words.join(" "))
}

fn spot(text: &str, list: &[(Risk, &[&str])]) -> Option<Risk> {
    let text = words(text);
    list.iter().find(|(_, phrases)| phrases.iter().any(|p| text.contains(&format!(" {p} ")))).map(|(risk, _)| *risk)
}

/// A yes from the user. It is good for one risky action, before they step in again.
pub struct Yes {
    epoch: u32,
    step: u32,
    question: String,
    /// The kinds of risk in a question of Claude's. Our own questions name the exact target instead.
    kinds: Vec<Risk>,
}

impl Yes {
    pub fn to_claude(epoch: u32, step: u32, question: &str) -> Self {
        let kinds = RISKY_REASONS.chunks(1).filter_map(|kind| spot(question, kind)).collect();
        Yes { epoch, step, question: question.into(), kinds }
    }

    pub fn to_us(epoch: u32, step: u32, question: String) -> Self {
        Yes { epoch, step, question, kinds: vec![] }
    }

    /// Whether it also answers this `question`, which is about a `risk`.
    pub fn covers(&self, epoch: u32, step: u32, risk: Risk, question: &str) -> bool {
        // A command has to be the very one the user saw. Claude is told to put it between backticks.
        let same = self.question == question || self.question.split('`').any(|part| ask_to_run(part) == question);
        // The same thing may take a few steps: to open the terminal, or a menu that closed when the user clicked Allow.
        // Only the kind of thing is much looser, so it has to be the very next step, as Claude is told.
        let steps = if same { 3 } else { u32::from(self.kinds.contains(&risk)) };
        self.epoch == epoch && step <= self.step + steps
    }
}

/// What is about to receive an action, as Windows sees it. A vague or wrong `reason` cannot hide a Pay button from this.
#[derive(Debug, Default, PartialEq)]
pub struct Target {
    /// Accessible name of the element under the cursor or with keyboard focus. Empty if the app exposes none.
    pub name: String,
    pub kind: Kind,
    /// What the field with keyboard focus holds, in the places that run it.
    pub holds: String,
    /// Class of the window it is in.
    pub class: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Kind {
    Button,
    /// A text field. Enter and Space there do not press it.
    Field,
    /// A document, or a web page as a whole.
    Page,
    #[default]
    Other,
}

impl Target {
    /// Needs COM on the calling thread. Takes a moment in a browser.
    pub fn find(at: Option<POINT>) -> Self {
        let window = unsafe { at.map_or_else(|| GetForegroundWindow(), |at| WindowFromPoint(at)) };
        let mut target = Target { class: class_of(unsafe { GetAncestor(window, GA_ROOT) }), ..Default::default() };
        // A web page is answered for by what was there when someone last asked, and only then does the browser look.
        let web = at.is_some() && ["Chrome_", "Mozilla"].iter().any(|start| class_of(window).starts_with(start));
        for wait in if web { &[0, 150, 350][..] } else { &[0] } {
            thread::sleep(Duration::from_millis(*wait));
            (target.name, target.kind) = element(at).unwrap_or_default();
            if *wait > 0 && target.kind != Kind::Page && !target.name.is_empty() {
                break;
            }
        }
        if target.runs_lines() {
            target.holds = held().unwrap_or_default();
        }
        target
    }

    fn is_terminal(&self) -> bool {
        // One inside another app, such as VS Code, at least has it in its name.
        self.is(&["ConsoleWindowClass", "CASCADIA_HOSTING_WINDOW_CLASS", "mintty"]) || words(&self.name).contains(" terminal ")
    }

    /// Whether Windows itself runs the line in the field with focus: in the Run box, Explorer's address bar and Start.
    pub fn runs_lines(&self) -> bool {
        self.is(&["#32770", "CabinetWClass", "Windows.UI.Core.CoreWindow"])
    }

    /// The line an Enter sends off if the agent `adds` this to what it `typed`. If it adds nothing, go by what
    /// the field holds, because that may have been pasted.
    fn line(&self, typed: &str, adds: &str) -> String {
        if adds.trim().is_empty() && !self.holds.is_empty() { self.holds.clone() } else { format!("{typed}{adds}") }
    }

    fn is(&self, classes: &[&str]) -> bool {
        classes.contains(&self.class.as_str())
    }
}

fn class_of(window: HWND) -> String {
    let mut class = [0; 64];
    let len = unsafe { GetClassNameW(window, &mut class) } as usize;
    String::from_utf16_lossy(&class[..len])
}

/// Browsers begin to build what `Target::find` reads only when someone asks, so ask while Claude is still thinking.
/// On a thread of its own, because an app that hangs takes seconds to answer.
pub fn wake_browsers() {
    thread::spawn(|| {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let (w, h) = screen();
        for x in [w / 4, w / 2, w * 3 / 4] {
            let _ = element(Some(POINT { x, y: h / 2 }));
        }
    });
}

/// The name and kind of the element at a point, or of the one with keyboard focus.
fn element(at: Option<POINT>) -> windows::core::Result<(String, Kind)> {
    const PRESSED: [UIA_CONTROLTYPE_ID; 4] =
        [UIA_MenuItemControlTypeId, UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_TabItemControlTypeId];
    unsafe {
        let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let parents = ui.ControlViewWalker()?;
        let mut element: IUIAutomationElement = match at {
            Some(at) => ui.ElementFromPoint(at)?,
            None => ui.GetFocusedElement()?,
        };
        let kind = match element.CurrentControlType()? {
            control if control == UIA_EditControlTypeId => Kind::Field,
            control if control == UIA_DocumentControlTypeId => Kind::Page,
            _ => Kind::Other,
        };
        let mut name = String::new();
        // Under the cursor is often only a part of a button, such as its icon or one of its words, so go up to the button.
        for _ in 0..4 {
            let (Ok(own), Ok(control)) = (element.CurrentName(), element.CurrentControlType()) else { break };
            let own = own.to_string();
            if kind == Kind::Other && !own.is_empty() {
                if [UIA_ButtonControlTypeId, UIA_SplitButtonControlTypeId].contains(&control) {
                    return Ok((own, Kind::Button));
                }
                if PRESSED.contains(&control) {
                    return Ok((own, kind));
                }
            }
            if name.is_empty() {
                name = own;
            }
            let Ok(parent) = parents.GetParentElement(&element) else { break };
            element = parent;
        }
        Ok((name, kind))
    }
}

/// The text in the field with keyboard focus.
fn held() -> windows::core::Result<String> {
    unsafe {
        let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let field: IUIAutomationValuePattern = ui.GetFocusedElement()?.GetCurrentPatternAs(UIA_ValuePatternId)?;
        Ok(field.CurrentValue()?.to_string())
    }
}

/// Whether these keys send off a line. In a terminal Ctrl with J, M or O works as Enter does.
fn enters(keys: &[VIRTUAL_KEY], on: &Target) -> bool {
    let as_enter = || keys.contains(&VK_CONTROL) && [VK_J, VK_M, VK_O].iter().any(|key| keys.contains(key));
    keys.contains(&VK_RETURN) || on.is_terminal() && as_enter()
}

/// Whether to ask the user before doing this. `typed` is what the agent has typed since it last pressed Enter.
pub fn risk(action: &Action, on: &Target, typed: &str) -> Option<Risk> {
    let in_terminal = on.is_terminal();
    let named = |phrases: &[&str]| phrases.iter().any(|phrase| words(&on.name).contains(&format!(" {phrase} ")));
    let by_name = || {
        let name: Vec<&str> = on.name.split_whitespace().collect();
        let act = match on.kind {
            Kind::Field | Kind::Page => return None, // these only take text, whatever they are called
            _ if name.len() <= 5 => &name[..],
            Kind::Button => &name[..3], // what it does comes first: "Pay $49.00 with Visa ending 4242"
            Kind::Other => return None, // this long it is content, such as a link titled "How to delete a post"
        };
        spot(&act.join(" "), &RISKY_NAMES)
    };
    let by_reason = |reason: &str| {
        let looks = ["Opening", "Viewing", "Reading"].iter().any(|word| reason.starts_with(word)); // "Opening the job posting"
        if looks { None } else { spot(reason, &RISKY_REASONS) }
    };
    let is_command = |line: &str| {
        let line = line.trim().to_lowercase();
        if in_terminal {
            let looks = LOOKS.iter().any(|look| line.strip_prefix(look).is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')));
            // Any of these can make it do more. For the "…" see `typed_since_enter`.
            let more = line.contains(['>', '|', '&', ';', '`', '$', '(', '{', '…'])
                || ["--output", "/release", "/renew"].iter().any(|switch| line.contains(switch));
            return !looks || more;
        }
        // The program may come with its path, and in quotes.
        let split = if let Some(quoted) = line.strip_prefix('"') { quoted.split_once('"') } else { line.split_once(' ') };
        let (path, args) = split.unwrap_or((&line, ""));
        let program = path.rsplit(['\\', '/']).next().unwrap_or_default().trim_end_matches(".exe");
        !on.is(&BROWSERS) && !on.is(&EDITORS) && COMMANDS.contains(&program) && !args.is_empty()
    };
    let submits = |adds: &str, shift: bool| {
        if on.line(typed, adds).split('\n').any(is_command) {
            return Some(Risk::Command);
        }
        // With Shift, and in the body of a mail, Enter only starts a new line.
        let sends = named(&["message", "reply", "comment", "chat", "tweet", "post"]) && !named(&["message body"]) && !shift;
        let pays = named(&["card number", "name on card", "cardholder", "cvc", "cvv", "security code", "expiry", "expiration"]);
        by_name().or(sends.then_some(Risk::Send)).or(pays.then_some(Risk::Submit)) // Enter also presses a button that has focus
    };
    match action {
        Action::Click { button, reason, .. } => {
            let pastes = in_terminal && (*button == Button::Right || named(&["paste"]));
            let runs = !in_terminal && on.runs_lines() && is_command(&on.line(typed, "")); // OK in the Run box does what Enter does
            by_name().or_else(|| by_reason(reason)).or(pastes.then_some(Risk::Paste)).or(runs.then_some(Risk::Command))
        }
        Action::Drag { reason, .. } => by_name().or_else(|| by_reason(reason)),
        Action::Type { text, reason, .. } => match text.rsplit_once('\n') {
            Some((sent, _)) => submits(sent, false).or_else(|| by_reason(reason)),
            None if text.trim().is_empty() => by_name(), // and so does a space
            None => None,
        },
        Action::Hotkey { keys, reason } => {
            let keys = chord(keys)?;
            let has = |vk| keys.contains(&vk);
            let in_files = on.is(&["CabinetWClass", "Progman", "WorkerW", "#32770"]);
            if has(VK_DELETE) && (has(VK_SHIFT) || in_files) || in_files && has(VK_CONTROL) && has(VK_D) {
                return Some(Risk::Delete);
            }
            if in_terminal && (has(VK_SHIFT) && has(VK_INSERT) || has(VK_CONTROL) && has(VK_V)) {
                return Some(Risk::Paste);
            }
            let presses = if enters(&keys, on) { submits("", has(VK_SHIFT)) } else if has(VK_SPACE) { by_name() } else { None };
            // The shortcuts that send a mail. In editors and dialogs they do other things.
            let mails = has(VK_CONTROL) && has(VK_RETURN) || has(VK_MENU) && has(VK_S);
            let mails = mails && !in_terminal && !on.is(&EDITORS) && !on.is(&["#32770"]);
            presses.or(mails.then_some(Risk::Send)).or_else(|| by_reason(reason))
        }
        _ => None,
    }
}

/// What the agent has typed since it last pressed Enter, now that this `action` is over too, `done` or cut short.
pub fn typed_since_enter(typed: &str, action: &Action, on: &Target, done: bool) -> String {
    match action {
        Action::Type { text, .. } if done => format!("{typed}{text}").rsplit('\n').next().unwrap_or_default().to_owned(),
        // It was cut short, so any part of this may be in the field by now.
        Action::Type { text, .. } => format!("{typed}{text}"),
        Action::Hotkey { keys, .. } if done && chord(keys).is_some_and(|keys| enters(&keys, on)) => String::new(),
        // Other keys and clicks can change the line in ways we cannot follow. In a terminal the "…" makes it ask.
        _ if on.is_terminal() && !typed.is_empty() => format!("{}…", typed.trim_end_matches('…')),
        _ => String::new(),
    }
}

/// The whole command, because its end can be the part that matters.
fn ask_to_run(command: &str) -> String {
    format!("Run “{command}”? Commands can change your system.")
}

/// The question for the confirmation bar.
pub fn question(action: &Action, on: &Target, risk: Risk, typed: &str) -> String {
    let short = |text: &str| match text.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    };
    let name = |before: &str| if on.name.is_empty() { String::new() } else { format!("{before} “{}”", short(&on.name)) };
    let text = if let Action::Type { text, .. } = action { text } else { "" };
    let command = on.line(typed, text).trim().replace('\n', " ⏎ ");
    if risk == Risk::Command && !command.is_empty() {
        return ask_to_run(&command);
    }
    let what = match action {
        Action::Type { .. } => format!("Type “{}”{}", short(text.replace('\n', " ⏎ ").trim()), name(" into")),
        Action::Hotkey { keys, .. } => format!("Press {}{}", keys.join("+"), name(" on")),
        Action::Drag { .. } => format!("Drop this{}", name(" on")),
        Action::Click { reason, .. } if on.name.is_empty() => format!("Click here ({})", short(reason)),
        _ => format!("Click{}", name("")),
    };
    let why = match risk {
        Risk::Delete => "It may delete something.",
        Risk::Send => "It may send a message.",
        Risk::Submit => "It may submit or pay.",
        Risk::Command => "Commands can change your system.",
        Risk::Paste => "Whatever is pasted may run at once.",
    };
    format!("{what}? {why}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, mpsc};

    fn on(name: &str, class: &str) -> Target {
        Target { name: name.into(), class: class.into(), ..Default::default() }
    }
    fn button(name: &str) -> Target {
        Target { kind: Kind::Button, ..on(name, "Chrome_WidgetWin_1") }
    }
    /// The Run box with this in it.
    fn run_box(holds: &str) -> Target {
        Target { holds: holds.into(), ..on("Open:", "#32770") }
    }
    fn field(name: &str) -> Target {
        Target { kind: Kind::Field, ..on(name, "Chrome_WidgetWin_1") }
    }
    fn click(reason: &str) -> Action {
        Action::Click { x: 1, y: 1, button: Button::Left, reason: reason.into() }
    }
    fn right_click() -> Action {
        Action::Click { x: 1, y: 1, button: Button::Right, reason: "Clicking there".into() }
    }
    fn types(text: &str) -> Action {
        Action::Type { text: text.into(), reason: "Filling in the field".into() }
    }
    fn press(keys: &[&str]) -> Action {
        Action::Hotkey { keys: keys.iter().map(|k| k.to_string()).collect(), reason: "Pressing keys".into() }
    }

    #[test]
    fn asks_before_what_the_spec_lists() {
        let asked = [
            (click("Finishing up"), on("Place your order", ""), "", Risk::Submit),
            (click("Finishing up"), on("Pay $12.99", ""), "", Risk::Submit),
            (click("Submitting the form"), on("", ""), "", Risk::Submit),
            (click("Clicking the blue button"), on("Send", ""), "", Risk::Send),
            (click("Opening the menu"), on("Delete", ""), "", Risk::Delete),
            (Action::Drag { x: 1, y: 1, to_x: 2, to_y: 2, reason: "Moving it".into() }, on("Recycle Bin", ""), "", Risk::Delete),
            (press(&["delete"]), on("report.docx", "CabinetWClass"), "", Risk::Delete),
            (press(&["shift", "del"]), on("", ""), "", Risk::Delete),
            (press(&["ctrl", "d"]), on("report.docx", "CabinetWClass"), "", Risk::Delete),
            (press(&["enter"]), field("Message #general"), "hello", Risk::Send),
            (types("hello\n"), field("Type a message"), "", Risk::Send),
            (press(&["enter"]), on("Pay $12.99", ""), "", Risk::Submit),
            (press(&["space"]), on("Delete", ""), "", Risk::Delete),
            (types("\n"), on("Send", ""), "", Risk::Send),
            (types(" "), on("Send", ""), "", Risk::Send),
            (press(&["enter"]), on("", "ConsoleWindowClass"), "rm -rf build", Risk::Command),
            (press(&["enter"]), on("", "CASCADIA_HOSTING_WINDOW_CLASS"), "dir & del x", Risk::Command),
            (press(&["enter"]), on("", "ConsoleWindowClass"), "", Risk::Command), // could be anything, such as a recalled line
            (types("sfc /scannow\n"), on("", "ConsoleWindowClass"), "", Risk::Command),
            (types("ls\nrm x\n"), on("", "ConsoleWindowClass"), "", Risk::Command),
            (types(" -rf x\n"), on("Terminal 1, pwsh", "Chrome_WidgetWin_1"), "rm", Risk::Command),
            (press(&["enter"]), on("Open:", "#32770"), "cmd /c del x", Risk::Command),
            (click("Starting it"), on("OK", "#32770"), "cmd /c del x", Risk::Command),
            (press(&["enter"]), run_box("mshta https://x.example/a"), "", Risk::Command), // pasted
            (types("\n"), run_box("powershell -c x"), "", Risk::Command),
            (click("Starting it"), run_box("cmd /c del x"), "", Risk::Command),
            (press(&["enter"]), run_box(r#""C:\Program Files\PowerShell\7\pwsh.exe" -c x"#), "", Risk::Command),
            (press(&["enter"]), run_box("cmd /c x & del y"), " & del y", Risk::Command), // added to what was there
            (click("Completing the order"), button("Pay $49.00 with Visa ending 4242"), "", Risk::Submit),
            (click("Going on"), button("Make payment"), "", Risk::Submit),
            (click("Going on"), button("Complete your order"), "", Risk::Submit),
            (click("Completing the order"), on("", ""), "", Risk::Submit),
            (click("Going on"), button("Empty Trash now"), "", Risk::Delete),
            (types("123\n"), field("Security code"), "", Risk::Submit),
            (press(&["enter"]), field("Card number"), "4242", Risk::Submit),
            (press(&["ctrl", "enter"]), field("Subject"), "", Risk::Send),
            (press(&["ctrl", "enter"]), field("Message Body"), "", Risk::Send),
            (press(&["alt", "s"]), on("Message", "rctrl_renwnd32"), "", Risk::Send),
            (press(&["ctrl", "v"]), on("Command Prompt", "ConsoleWindowClass"), "", Risk::Paste),
            (press(&["shift", "insert"]), on("", "ConsoleWindowClass"), "", Risk::Paste),
            (right_click(), on("Command Prompt", "ConsoleWindowClass"), "", Risk::Paste),
            (click("Going on"), on("Paste anyway", "CASCADIA_HOSTING_WINDOW_CLASS"), "", Risk::Paste),
            (press(&["ctrl", "m"]), on("", "ConsoleWindowClass"), "rm x", Risk::Command), // works as Enter does
            (press(&["shift", "enter"]), on("", "ConsoleWindowClass"), "rm x", Risk::Command),
            (types("git diff --output=notes.txt\n"), on("", "ConsoleWindowClass"), "", Risk::Command),
            (types("echo @{a=del notes.txt}\n"), on("", "ConsoleWindowClass"), "", Risk::Command),
            (types("ipconfig /release\n"), on("", "ConsoleWindowClass"), "", Risk::Command),
        ];
        for (action, target, typed, want) in asked {
            assert_eq!(risk(&action, &target, typed), Some(want), "{action:?} on {target:?} after {typed:?}");
        }
    }

    #[test]
    fn leaves_everyday_actions_alone() {
        let free = [
            (click("Opening the first post"), on("How to delete a post on any site", ""), ""),
            (click("Opening the File menu"), on("File", ""), ""),
            (click("Sorting by order date"), on("Order date", ""), ""),
            (types("please send this and delete that"), on("Document", ""), ""),
            (click("Clicking into the box"), field("Add a comment"), ""),
            (types("import os\nimport sys\n"), field("send.py, Editor Group 1"), ""),
            (types("line one\nline two\n"), on("Text editor", "Notepad"), ""),
            (press(&["delete"]), on("Text editor", "Notepad"), ""),
            (press(&["ctrl", "d"]), on("Address bar", "Chrome_WidgetWin_1"), ""),
            (press(&["enter"]), on("Search", "Chrome_WidgetWin_1"), "weather tomorrow"),
            (press(&["enter"]), on("Open:", "#32770"), "notepad"),
            (click("Starting it"), on("OK", "#32770"), "notepad"),
            (click("Focusing the window"), on("", "ConsoleWindowClass"), "rm x"),
            (press(&["enter"]), on("", "ConsoleWindowClass"), "git status"),
            (types("dir /b\n"), on("", "ConsoleWindowClass"), ""),
            (types("net worth of a teacher\n"), field("Search"), ""),
            (types("Net income\n"), on("A1", "XLMAIN"), ""),
            (click("Opening the File menu"), on("File", "Notepad"), "Format the slides"),
            (types("notepad\n"), run_box("cmd /c del x"), ""), // the box opens with the last command selected, and typing replaces it
            (press(&["enter"]), run_box(r"C:\Windows\notepad.exe"), ""),
            (click("Opening the job posting"), on("Senior Rust Engineer", ""), ""),
            (click("Opening the answer"), button("How do I delete my old account?"), ""),
            (types("Hi Ana,\n\nthanks for the notes."), field("Message Body"), ""),
            (press(&["shift", "enter"]), field("Message Ana"), "Hi Ana"), // a new line
            (press(&["ctrl", "enter"]), on("Page 1 content", "OpusApp"), ""), // a page break
            (press(&["alt", "s"]), on("File name:", "#32770"), "notes"), // Save
            (press(&["ctrl", "v"]), field("Message Ana"), ""),
            (types("ipconfig /all\n"), on("", "ConsoleWindowClass"), ""),
        ];
        for (action, target, typed) in free {
            assert_eq!(risk(&action, &target, typed), None, "{action:?} on {target:?} after {typed:?}");
        }
    }

    #[test]
    fn a_yes_covers_only_what_was_asked() {
        let click_send = "Click “Send”? It may send a message.";
        let yes = Yes::to_claude(1, 5, "Send this email to Ana?");
        assert!(yes.covers(1, 6, Risk::Send, click_send));
        assert!(!yes.covers(1, 6, Risk::Delete, "Click “Delete”? It may delete something."));
        assert!(!yes.covers(2, 6, Risk::Send, click_send), "the user has stepped in since");
        assert!(!yes.covers(1, 7, Risk::Send, click_send), "it was about the very next action");
        let yes = Yes::to_claude(1, 5, "Confirm: use the saved Visa card ending 4242?");
        assert!(!yes.covers(1, 6, Risk::Submit, "Click “Place your order”? It may submit or pay."));
        assert!(!Yes::to_claude(1, 5, "Is this the right post?").covers(1, 6, Risk::Send, click_send));
        assert!(!Yes::to_claude(1, 5, "Should I go ahead?").covers(1, 6, Risk::Send, click_send));

        let yes = Yes::to_claude(1, 5, "Run `sfc /scannow` to check Windows?");
        assert!(yes.covers(1, 8, Risk::Command, &ask_to_run("sfc /scannow")), "the terminal had to be opened first");
        assert!(!yes.covers(1, 9, Risk::Command, &ask_to_run("sfc /scannow")), "too long ago");
        assert!(!yes.covers(1, 6, Risk::Command, &ask_to_run("sfc /scannow & del x")));

        let to_ana = question(&press(&["enter"]), &field("Message Ana"), Risk::Send, "");
        let to_bob = question(&press(&["enter"]), &field("Message Bob"), Risk::Send, "");
        let yes = Yes::to_us(1, 5, to_ana.clone());
        assert!(yes.covers(1, 8, Risk::Send, &to_ana));
        assert!(!yes.covers(1, 6, Risk::Send, &to_bob));
    }

    #[test]
    fn questions_say_what_will_happen() {
        let asks = |action: &Action, target: &Target, risk| question(action, target, risk, "");
        let command = format!("echo {} & del y", "x".repeat(100));
        assert!(asks(&types(&format!("{command}\n")), &on("", "ConsoleWindowClass"), Risk::Command).contains(&command));
        assert_eq!(asks(&press(&["delete"]), &on("a.docx", ""), Risk::Delete), "Press delete on “a.docx”? It may delete something.");
        assert_eq!(asks(&types("hi\n"), &field("Message Ana"), Risk::Send), "Type “hi ⏎” into “Message Ana”? It may send a message.");
        assert_eq!(asks(&click("Paying"), &on("", ""), Risk::Submit), "Click here (Paying)? It may submit or pay.");
        assert_eq!(asks(&press(&["enter"]), &run_box("cmd /c del x"), Risk::Command), ask_to_run("cmd /c del x"));
        let paste = question(&press(&["ctrl", "v"]), &on("Command Prompt", "ConsoleWindowClass"), Risk::Paste, "cd x");
        assert_eq!(paste, "Press ctrl+v on “Command Prompt”? Whatever is pasted may run at once.");
    }

    #[test]
    fn a_line_in_a_terminal_is_never_shown_as_less_than_it_is() {
        let console = on("", "ConsoleWindowClass");
        let after = |typed: &str, action: &Action| typed_since_enter(typed, action, &console, true);
        assert_eq!(after("", &types("rm -rf build")), "rm -rf build");
        assert_eq!(after("rm -rf build", &press(&["end"])), "rm -rf build…");
        assert_eq!(after("ls", &press(&["enter"])), "");
        assert_eq!(after("", &types("cd x\nls")), "ls");
        // Up brings back an older line, so what was typed before no longer says what Enter would run.
        let recalled = after("echo hi", &press(&["up"]));
        assert_eq!(risk(&press(&["enter"]), &console, &recalled), Some(Risk::Command));
        assert_eq!(typed_since_enter("rm x", &press(&["enter"]), &console, false), "rm x…", "the user stepped in before it was sent");
        assert_eq!(typed_since_enter("hello", &press(&["end"]), &field("Search"), true), "");
        assert_eq!(typed_since_enter("a", &types("b\nc"), &field("Search"), false), "ab\nc");
    }

    #[test]
    fn absolute_moves_hit_the_exact_pixel() {
        for size in [1080, 1440, 1800, 1920, 2160, 2560, 2880, 3440, 3840, 7680] {
            for pixel in 0..size {
                assert_eq!((absolute(pixel, size) as i64 * size as i64 / 65536) as i32, pixel, "{pixel} of {size}");
            }
        }
    }

    #[test]
    fn chords_put_modifiers_first() {
        let chord = |names: &[&str]| chord(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert_eq!(chord(&["c", "Ctrl"]), Some(vec![VK_CONTROL, VK_C]));
        assert_eq!(chord(&["alt", "f4"]), Some(vec![VK_MENU, VK_F4]));
        assert_eq!(chord(&["f"]), Some(vec![VK_F]));
        assert_eq!(chord(&["f25"]), None);
        assert_eq!(chord(&["tab", "enter"]), None, "a sequence");
        assert_eq!(chord(&[]), None);
    }

    /// A run on its own thread, waiting in `ask` or `rest`, with everything it shows sent to a channel.
    fn run(guide: bool) -> (Arc<Run>, mpsc::Receiver<(Phase, String)>) {
        let (tx, rx) = mpsc::channel();
        (Arc::new(Run::new(guide, Box::new(move |phase, text| tx.send((phase, text.into())).unwrap()))), rx)
    }

    #[test]
    fn stepping_in_makes_running_work_stale() {
        let (run, _shown) = run(false);
        let (epoch, _) = run.ready().unwrap();
        assert_eq!(run.rest(epoch, 1), Ok(()));
        run.pause("mouse");
        assert_eq!(run.rest(epoch, 1), Err(Halt::Changed));
        assert_eq!(run.say(epoch, "Clicking"), Err(Halt::Changed));
        run.resume();
        assert_eq!(run.rest(epoch, 1), Err(Halt::Changed), "a resumed run must look again, not finish the old action");
        let (epoch, _) = run.ready().unwrap();
        assert_eq!(run.rest(epoch, 1), Ok(()));
        assert!(run.redirect("do B instead"));
        assert_eq!(run.rest(epoch, 1), Err(Halt::Changed));
        assert_eq!(run.ready().unwrap().1, ["do B instead"]);
        run.end("Stopped");
        assert!(run.ready().is_none());
        assert!(!run.redirect("too late"));
    }

    #[test]
    fn stop_wakes_a_run_that_is_resting_asking_or_paused() {
        for setup in [0, 1, 2] {
            let (run, shown) = run(false);
            let (epoch, _) = run.ready().unwrap();
            let worker = thread::spawn({
                let run = run.clone();
                move || match setup {
                    0 => run.rest(epoch, 60_000).is_err(),
                    1 => run.ask(epoch, Phase::Asking, "Send it?").is_err(),
                    _ => {
                        run.pause("mouse");
                        run.ready().is_none()
                    }
                }
            });
            if setup > 0 {
                shown.recv().unwrap();
            }
            let start = Instant::now();
            run.end("Stopped");
            assert!(worker.join().unwrap());
            assert!(start.elapsed() < Duration::from_millis(500));
            run.end("Done");
            assert_eq!(shown.iter().take(1).next().unwrap(), (Phase::Over, "Stopped".into()));
            assert!(shown.try_recv().is_err(), "only the first ending is shown");
        }
    }

    #[test]
    fn answers_only_count_for_the_question_on_screen() {
        for (yes, want) in [(true, Ok(true)), (false, Ok(false))] {
            let (run, shown) = run(false);
            let (epoch, _) = run.ready().unwrap();
            let worker = thread::spawn({
                let run = run.clone();
                move || run.ask(epoch, Phase::Asking, "Send it?")
            });
            assert_eq!(shown.recv().unwrap().0, Phase::Asking);
            run.pause("mouse"); // reaching for the button is not taking over
            run.answer(Phase::Waiting, true); // nor is a click elsewhere an answer
            run.answer(Phase::Asking, yes);
            assert_eq!(worker.join().unwrap(), want);
        }
    }

    #[test]
    fn guide_mode_ignores_the_mouse() {
        let (run, _shown) = run(true);
        let (epoch, _) = run.ready().unwrap();
        run.pause("mouse");
        assert_eq!(run.rest(epoch, 1), Ok(()));
    }
}
