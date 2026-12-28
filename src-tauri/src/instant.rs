//! Instant local commands executed as the user speaks, without waiting for a Claude round-trip.
//! Only uses ShellExecuteW with validated URLs / allowlisted apps and Win32 SendInput hotkeys.

use crate::control;
use serde::{Deserialize, Serialize};
use std::{env, path::Path};
use windows::{
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{PCWSTR, w},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceShortcut {
    pub phrase: String,
    pub target: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCmd {
    Stop,
    Pause,
    Resume,
    GuideOn,
    GuideOff,
    OpenApp,
    ShowPill,
    HidePill,
    StopListening,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstantAction {
    OpenUrl { label: String, url: String },
    OpenApp { label: String, target: String, args: String },
    Hotkey { label: String, keys: Vec<String>, repeat: u8 },
    Agent(AgentCmd),
}

impl InstantAction {
    pub fn label(&self) -> String {
        match self {
            InstantAction::OpenUrl { label, .. } => format!("Opened {label}"),
            InstantAction::OpenApp { label, .. } => format!("Opened {label}"),
            InstantAction::Hotkey { label, .. } => label.clone(),
            InstantAction::Agent(cmd) => match cmd {
                AgentCmd::Stop => "Stopped task".into(),
                AgentCmd::Pause => "Paused task".into(),
                AgentCmd::Resume => "Resumed task".into(),
                AgentCmd::GuideOn => "Guide mode on".into(),
                AgentCmd::GuideOff => "Guide mode off".into(),
                AgentCmd::OpenApp => "Opened Skydive RE".into(),
                AgentCmd::ShowPill => "Showing floating pill".into(),
                AgentCmd::HidePill => "Hid floating pill".into(),
                AgentCmd::StopListening => "Voice mode off".into(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedCommand {
    /// Stable deduplication key so streaming partial transcripts never fire the same action twice.
    pub key: String,
    pub action: InstantAction,
    /// Trailing clause spoken after the matched command (e.g. "and search for jazz").
    pub remainder: Option<String>,
    /// True when safe to execute immediately while the user is still speaking.
    pub immediate: bool,
}

/// Cleans Whisper output (bracketed tags, punctuation, phonetic splits) for matching.
pub fn normalize(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut in_bracket = false;
    let mut in_paren = false;
    for ch in raw.chars() {
        match ch {
            '[' => { in_bracket = true; continue; }
            ']' => { in_bracket = false; cleaned.push(' '); continue; }
            '(' => { in_paren = true; continue; }
            ')' => { in_paren = false; cleaned.push(' '); continue; }
            _ if in_bracket || in_paren => continue,
            _ => cleaned.push(ch),
        }
    }

    let mut flat = String::with_capacity(cleaned.len());
    let chars: Vec<char> = cleaned.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_alphanumeric() || ch == ' ' || ch == '\'' || ch == '-' {
            flat.push(ch.to_ascii_lowercase());
        } else if ch == '.' {
            // Preserve dots inside domain names like youtube.com.
            let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
            let next_alnum = i + 1 < chars.len() && chars[i + 1].is_alphanumeric();
            if prev_alnum && next_alnum {
                flat.push('.');
            } else {
                flat.push(' ');
            }
        } else {
            flat.push(' ');
        }
    }

    let mut out = format!(" {} ", flat.split_whitespace().collect::<Vec<_>>().join(" "));
    // Common Whisper splits and homophones.
    for (from, to) in [
        (" you tube ", " youtube "),
        (" u tube ", " youtube "),
        (" youtube dot com ", " youtube.com "),
        (" git hub ", " github "),
        (" chat gpt ", " chatgpt "),
        (" what's app ", " whatsapp "),
        (" whats app ", " whatsapp "),
        (" vs code ", " vscode "),
        (" visual studio code ", " vscode "),
        (" file explorer ", " explorer "),
        (" task manager ", " taskmgr "),
        (" snipping tool ", " snippingtool "),
        (" control panel ", " controlpanel "),
        (" stack overflow ", " stackoverflow "),
        (" new tap ", " new tab "),
        (" close tap ", " close tab "),
        (" next tap ", " next tab "),
        (" previous tap ", " previous tab "),
        (" hey skydive ", " "),
        (" ok skydive ", " "),
        (" okay skydive ", " "),
        (" skydive ", " "),
        (" please ", " "),
    ] {
        while out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Filters common Whisper hallucinations produced on quiet room audio.
pub fn is_hallucination(raw: &str) -> bool {
    let norm = normalize(raw);
    if norm.is_empty() {
        return true;
    }
    matches!(
        norm.as_str(),
        "you"
            | "bye"
            | "bye bye"
            | "thank you"
            | "thanks"
            | "thanks for watching"
            | "thank you for watching"
            | "please subscribe"
            | "subscribe"
            | "like and subscribe"
            | "uh"
            | "um"
            | "hmm"
            | "hm"
            | "oh"
            | "ah"
            | "er"
            | "mbc news"
            | "amara"
            | "music"
            | "applause"
            | "laughter"
            | "blank audio"
            | "silence"
    ) || norm.starts_with("subtitles by ")
        || norm.starts_with("transcribed by ")
}

const SITES: &[(&str, &str, &str)] = &[
    ("youtube music", "YouTube Music", "https://music.youtube.com"),
    ("youtube", "YouTube", "https://www.youtube.com"),
    ("youtube.com", "YouTube", "https://www.youtube.com"),
    ("yt", "YouTube", "https://www.youtube.com"),
    ("gmail", "Gmail", "https://mail.google.com"),
    ("google mail", "Gmail", "https://mail.google.com"),
    ("google maps", "Google Maps", "https://maps.google.com"),
    ("maps", "Google Maps", "https://maps.google.com"),
    ("google calendar", "Google Calendar", "https://calendar.google.com"),
    ("google drive", "Google Drive", "https://drive.google.com"),
    ("drive", "Google Drive", "https://drive.google.com"),
    ("google docs", "Google Docs", "https://docs.google.com"),
    ("google sheets", "Google Sheets", "https://sheets.google.com"),
    ("google translate", "Google Translate", "https://translate.google.com"),
    ("translate", "Google Translate", "https://translate.google.com"),
    ("google news", "Google News", "https://news.google.com"),
    ("news", "Google News", "https://news.google.com"),
    ("google", "Google", "https://www.google.com"),
    ("google.com", "Google", "https://www.google.com"),
    ("github", "GitHub", "https://github.com"),
    ("github.com", "GitHub", "https://github.com"),
    ("reddit", "Reddit", "https://www.reddit.com"),
    ("reddit.com", "Reddit", "https://www.reddit.com"),
    ("twitter", "X", "https://x.com"),
    ("x.com", "X", "https://x.com"),
    ("chatgpt", "ChatGPT", "https://chatgpt.com"),
    ("claude", "Claude", "https://claude.ai"),
    ("netflix", "Netflix", "https://www.netflix.com"),
    ("whatsapp", "WhatsApp", "https://web.whatsapp.com"),
    ("instagram", "Instagram", "https://www.instagram.com"),
    ("linkedin", "LinkedIn", "https://www.linkedin.com"),
    ("twitch", "Twitch", "https://www.twitch.tv"),
    ("wikipedia", "Wikipedia", "https://www.wikipedia.org"),
    ("stackoverflow", "Stack Overflow", "https://stackoverflow.com"),
    ("notion", "Notion", "https://www.notion.so"),
    ("figma", "Figma", "https://www.figma.com"),
    ("amazon", "Amazon", "https://www.amazon.com"),
    ("outlook", "Outlook", "https://outlook.live.com"),
    ("weather", "Weather", "https://weather.com"),
    ("facebook", "Facebook", "https://www.facebook.com"),
    ("spotify", "Spotify", "https://open.spotify.com"),
    ("discord", "Discord", "https://discord.com/app"),
];

const APPS: &[(&str, &str, &str)] = &[
    ("notepad", "Notepad", "notepad.exe"),
    ("notes", "Notepad", "notepad.exe"),
    ("calculator", "Calculator", "calc.exe"),
    ("calc", "Calculator", "calc.exe"),
    ("paint", "Paint", "mspaint.exe"),
    ("explorer", "File Explorer", "explorer.exe"),
    ("files", "File Explorer", "explorer.exe"),
    ("downloads", "Downloads", "shell:Downloads"),
    ("documents", "Documents", "shell:Personal"),
    ("desktop", "Desktop", "shell:Desktop"),
    ("settings", "Settings", "ms-settings:"),
    ("windows settings", "Settings", "ms-settings:"),
    ("system settings", "Settings", "ms-settings:"),
    ("taskmgr", "Task Manager", "taskmgr.exe"),
    ("terminal", "Terminal", "wt.exe"),
    ("windows terminal", "Terminal", "wt.exe"),
    ("command prompt", "Command Prompt", "cmd.exe"),
    ("cmd", "Command Prompt", "cmd.exe"),
    ("powershell", "PowerShell", "powershell.exe"),
    ("snippingtool", "Snipping Tool", "ms-screenclip:"),
    ("controlpanel", "Control Panel", "control.exe"),
    ("clock", "Clock", "ms-clock:"),
    ("camera", "Camera", "microsoft.windows.camera:"),
    ("store", "Microsoft Store", "ms-windows-store:"),
    ("microsoft store", "Microsoft Store", "ms-windows-store:"),
    ("photos", "Photos", "ms-photos:"),
    ("mail", "Mail", "mailto:"),
    ("edge", "Edge", "msedge.exe"),
    ("microsoft edge", "Edge", "msedge.exe"),
    ("chrome", "Chrome", "chrome.exe"),
    ("google chrome", "Chrome", "chrome.exe"),
    ("browser", "Browser", "https://www.google.com"),
    ("firefox", "Firefox", "firefox.exe"),
    ("brave", "Brave", "brave.exe"),
    ("vscode", "VS Code", "code"),
    ("code", "VS Code", "code"),
];

const OPEN_VERBS: &[&str] = &["open", "go to", "launch", "start", "pull up", "bring up", "visit", "navigate to"];

/// Splits off a trailing continuation clause like "and search for cats" or "then click the first result".
fn split_conjunction(s: &str) -> (&str, Option<String>) {
    for sep in [" and then ", " and ", " then "] {
        if let Some((head, tail)) = s.split_once(sep) {
            let tail = tail.trim();
            if !tail.is_empty() {
                return (head.trim(), Some(tail.to_owned()));
            }
        }
    }
    (s.trim(), None)
}

/// Validates and normalizes a user-configured voice shortcut target.
pub fn validate_shortcut_target(raw: &str) -> Result<String, String> {
    let target = raw.trim();
    if target.is_empty() {
        return Err("Enter a URL, Windows app, or path.".into());
    }
    let lower = target.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return Ok(target.to_owned());
    }
    if ["ms-settings:", "ms-screenclip:", "ms-clock:", "ms-photos:", "ms-windows-store:", "microsoft.windows.camera:", "spotify:", "mailto:", "outlookcal:", "shell:"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Ok(target.to_owned());
    }
    if APPS.iter().any(|(_, _, exec)| exec.eq_ignore_ascii_case(target))
        || ["notepad", "calc", "mspaint", "explorer", "taskmgr", "wt", "cmd", "powershell", "pwsh", "chrome", "msedge", "firefox", "brave", "code", "control"]
            .contains(&lower.as_str())
    {
        return Ok(target.to_owned());
    }
    if looks_like_domain(&lower) {
        return Ok(format!("https://{target}"));
    }
    let path = Path::new(target);
    if path.is_absolute() && path.exists() {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if matches!(ext.as_str(), "exe" | "lnk" | "url" | "appref-ms") {
            return Ok(target.to_owned());
        }
        return Err("Custom paths must be an existing .exe, .lnk, or .url file.".into());
    }
    Err("Use an https:// URL, domain (like docs.rs), safe app name (like notepad), or existing .exe/.lnk path.".into())
}

fn looks_like_domain(s: &str) -> bool {
    const TLDS: &[&str] = &[".com", ".org", ".net", ".io", ".dev", ".ai", ".tv", ".co", ".app", ".gg", ".me", ".edu", ".gov", ".so"];
    !s.contains(' ')
        && !s.contains('/')
        && !s.contains('\\')
        && s.len() >= 4
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && !s.starts_with('.')
        && !s.starts_with('-')
        && TLDS.iter().any(|tld| s.ends_with(tld))
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

/// Checks if a transcript matches an instant command.
/// `is_final` allows open-ended queries (like "search youtube for ...") to wait until the user stops speaking.
pub fn match_command(
    raw: &str,
    is_final: bool,
    task_active: bool,
    custom: &[VoiceShortcut],
) -> Option<MatchedCommand> {
    let norm = normalize(raw);
    if norm.is_empty() || is_hallucination(&norm) {
        return None;
    }

    let (head, remainder) = split_conjunction(&norm);

    // 1. User-defined custom shortcuts take priority.
    for shortcut in custom {
        let phrase = normalize(&shortcut.phrase);
        if !phrase.is_empty() && head == phrase {
            if let Ok(target) = validate_shortcut_target(&shortcut.target) {
                let label = if shortcut.label.trim().is_empty() {
                    shortcut.phrase.trim().to_owned()
                } else {
                    shortcut.label.trim().to_owned()
                };
                let is_url = target.contains("://") || target.contains(':');
                let action = if is_url {
                    InstantAction::OpenUrl { label, url: target }
                } else {
                    InstantAction::OpenApp { label, target, args: String::new() }
                };
                return Some(MatchedCommand {
                    key: format!("custom:{phrase}"),
                    action,
                    remainder,
                    immediate: true,
                });
            }
        }
    }

    // 2. Agent control commands (immediate).
    if remainder.is_none() {
        let agent = match head {
            "stop" | "stop task" | "cancel" | "cancel task" | "abort" | "never mind" | "nevermind" if task_active => {
                Some(AgentCmd::Stop)
            }
            "pause" | "pause task" | "hold on" | "wait" if task_active => Some(AgentCmd::Pause),
            "resume" | "resume task" | "continue" | "keep going" if task_active => Some(AgentCmd::Resume),
            "stop listening" | "voice mode off" | "turn off voice" | "turn off voice mode" | "disable voice mode" => {
                Some(AgentCmd::StopListening)
            }
            "guide mode on" | "enable guide mode" | "turn on guide mode" => Some(AgentCmd::GuideOn),
            "guide mode off" | "disable guide mode" | "turn off guide mode" => Some(AgentCmd::GuideOff),
            "open skydive" | "open skydive app" | "open app" | "open preferences" | "skydive settings" | "app settings" => {
                Some(AgentCmd::OpenApp)
            }
            "hide pill" | "hide the pill" | "hide bar" => Some(AgentCmd::HidePill),
            "show pill" | "show the pill" | "show bar" => Some(AgentCmd::ShowPill),
            _ => None,
        };
        if let Some(cmd) = agent {
            return Some(MatchedCommand {
                key: format!("agent:{cmd:?}"),
                action: InstantAction::Agent(cmd),
                remainder: None,
                immediate: true,
            });
        }
    }

    // 3. Direct media / browser / window hotkeys (immediate).
    if remainder.is_none() {
        let hk = match head {
            "new tab" | "open new tab" => Some(("Opened new tab", vec!["ctrl", "t"], 1)),
            "close tab" | "close this tab" => Some(("Closed tab", vec!["ctrl", "w"], 1)),
            "reopen tab" | "restore tab" => Some(("Reopened tab", vec!["ctrl", "shift", "t"], 1)),
            "next tab" => Some(("Switched tab", vec!["ctrl", "tab"], 1)),
            "previous tab" | "prev tab" => Some(("Switched tab", vec!["ctrl", "shift", "tab"], 1)),
            "refresh" | "refresh page" | "reload" | "reload page" => Some(("Refreshed page", vec!["ctrl", "r"], 1)),
            "go back" => Some(("Went back", vec!["alt", "left"], 1)),
            "go forward" => Some(("Went forward", vec!["alt", "right"], 1)),
            "show desktop" | "minimize all" => Some(("Toggled desktop", vec!["win", "d"], 1)),
            "take screenshot" | "screenshot" | "snip screen" => Some(("Opened snipping overlay", vec!["win", "shift", "s"], 1)),
            "mute" | "unmute" | "mute volume" | "mute audio" | "toggle mute" => Some(("Toggled mute", vec!["volumemute"], 1)),
            "volume up" | "louder" | "turn it up" => Some(("Volume up", vec!["volumeup"], 4)),
            "volume down" | "quieter" | "turn it down" => Some(("Volume down", vec!["volumedown"], 4)),
            "play pause" | "pause music" | "play music" | "resume music" | "pause video" | "play video" => {
                Some(("Toggled playback", vec!["mediaplaypause"], 1))
            }
            "next track" | "next song" | "skip song" | "skip track" => Some(("Next track", vec!["medianext"], 1)),
            "previous track" | "previous song" | "last song" => Some(("Previous track", vec!["mediaprev"], 1)),
            _ => None,
        };
        if let Some((label, keys, repeat)) = hk {
            return Some(MatchedCommand {
                key: format!("hotkey:{label}"),
                action: InstantAction::Hotkey {
                    label: label.into(),
                    keys: keys.into_iter().map(String::from).collect(),
                    repeat,
                },
                remainder: None,
                immediate: true,
            });
        }
    }

    // 4. "open <site or app or domain>" (immediate as soon as the noun matches!).
    if let Some(target) = strip_any_prefix(head, OPEN_VERBS) {
        let target = target.trim().trim_start_matches("the ").trim_start_matches("my ").trim();
        if !target.is_empty() {
            // Check exact site match first.
            if let Some(&(site_key, label, url)) = SITES.iter().find(|&&(k, _, _)| target == k) {
                return Some(MatchedCommand {
                    key: format!("open:{site_key}"),
                    action: InstantAction::OpenUrl { label: label.into(), url: url.into() },
                    remainder,
                    immediate: true,
                });
            }
            // Check exact app match.
            if let Some(&(app_key, label, exec)) = APPS.iter().find(|&&(k, _, _)| target == k) {
                let action = if exec.contains(':') {
                    InstantAction::OpenUrl { label: label.into(), url: exec.into() }
                } else {
                    InstantAction::OpenApp { label: label.into(), target: exec.into(), args: String::new() }
                };
                return Some(MatchedCommand {
                    key: format!("open:{app_key}"),
                    action,
                    remainder,
                    immediate: true,
                });
            }
            // Check explicit domain like "open hackernews.com" or "open docs.rs".
            if looks_like_domain(target) {
                return Some(MatchedCommand {
                    key: format!("open:{target}"),
                    action: InstantAction::OpenUrl {
                        label: target.into(),
                        url: format!("https://{target}"),
                    },
                    remainder,
                    immediate: true,
                });
            }
        }
    }

    // 5. Open-ended searches — wait until utterance completes so we capture the full query.
    if is_final {
        let search = parse_search(&norm);
        if let Some((key, label, url)) = search {
            return Some(MatchedCommand {
                key,
                action: InstantAction::OpenUrl { label, url },
                remainder: None,
                immediate: false,
            });
        }
    }

    None
}

/// If `open:youtube` already fired mid-sentence and the user kept saying "and search for cats",
/// returns a direct search URL when obvious so we don't spin up Claude unnecessarily.
pub fn match_followup(already_key: &str, remainder: &str) -> Option<InstantAction> {
    let norm = normalize(remainder);
    if already_key == "open:youtube" {
        if let Some(q) = strip_any_prefix(&norm, &["search for", "search", "look up", "find", "play"]) {
            let q = q.trim();
            if !q.is_empty() {
                return Some(InstantAction::OpenUrl {
                    label: format!("YouTube search: {q}"),
                    url: format!("https://www.youtube.com/results?search_query={}", percent_encode(q)),
                });
            }
        }
    }
    if already_key == "open:google" {
        if let Some(q) = strip_any_prefix(&norm, &["search for", "search", "look up", "find"]) {
            let q = q.trim();
            if !q.is_empty() {
                return Some(InstantAction::OpenUrl {
                    label: format!("Google search: {q}"),
                    url: format!("https://www.google.com/search?q={}", percent_encode(q)),
                });
            }
        }
    }
    None
}

fn parse_search(norm: &str) -> Option<(String, String, String)> {
    if let Some(q) = strip_any_prefix(norm, &["search youtube for", "youtube search for", "search on youtube for", "youtube search"]) {
        let q = q.trim();
        if !q.is_empty() {
            return Some((
                format!("search:yt:{q}"),
                format!("YouTube: {q}"),
                format!("https://www.youtube.com/results?search_query={}", percent_encode(q)),
            ));
        }
    }
    if let Some(rest) = norm.strip_prefix("play ") {
        if let Some(q) = rest.strip_suffix(" on youtube") {
            let q = q.trim();
            if !q.is_empty() {
                return Some((
                    format!("search:yt:{q}"),
                    format!("YouTube: {q}"),
                    format!("https://www.youtube.com/results?search_query={}", percent_encode(q)),
                ));
            }
        }
    }
    if let Some(q) = strip_any_prefix(norm, &["search google for", "google search for", "google search", "google", "search for"]) {
        let q = q.trim();
        if !q.is_empty() && q != "for" {
            return Some((
                format!("search:google:{q}"),
                format!("Google: {q}"),
                format!("https://www.google.com/search?q={}", percent_encode(q)),
            ));
        }
    }
    if let Some(q) = strip_any_prefix(norm, &["search reddit for", "reddit search for"]) {
        let q = q.trim();
        if !q.is_empty() {
            return Some((
                format!("search:reddit:{q}"),
                format!("Reddit: {q}"),
                format!("https://www.reddit.com/search/?q={}", percent_encode(q)),
            ));
        }
    }
    if let Some(q) = strip_any_prefix(norm, &["search github for", "github search for"]) {
        let q = q.trim();
        if !q.is_empty() {
            return Some((
                format!("search:github:{q}"),
                format!("GitHub: {q}"),
                format!("https://github.com/search?q={}", percent_encode(q)),
            ));
        }
    }
    None
}

fn strip_any_prefix<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for p in prefixes {
        if let Some(rest) = s.strip_prefix(p) {
            if rest.is_empty() || rest.starts_with(' ') {
                return Some(rest.trim_start());
            }
        }
    }
    None
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn resolve_vscode() -> String {
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        let candidate = Path::new(&local).join("Programs\\Microsoft VS Code\\Code.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "code.cmd".into()
}

/// Launches a validated URL, URI scheme, allowlisted app, or sends a media/browser hotkey.
pub fn execute(action: &InstantAction) -> Result<String, String> {
    match action {
        InstantAction::OpenUrl { url, .. } => {
            shell_open(url, "")?;
            Ok(action.label())
        }
        InstantAction::OpenApp { target, args, .. } => {
            let resolved = if target.eq_ignore_ascii_case("code") {
                resolve_vscode()
            } else {
                target.clone()
            };
            shell_open(&resolved, args)?;
            Ok(action.label())
        }
        InstantAction::Hotkey { keys, repeat, .. } => {
            control::give_back_focus();
            control::send_hotkey_now(keys, *repeat)?;
            Ok(action.label())
        }
        InstantAction::Agent(_) => Ok(action.label()),
    }
}

fn shell_open(target: &str, args: &str) -> Result<(), String> {
    let target_w = to_wide(target);
    let args_w = to_wide(args);
    let args_ptr = if args.is_empty() { PCWSTR::null() } else { PCWSTR(args_w.as_ptr()) };
    let code = unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(target_w.as_ptr()), args_ptr, None, SW_SHOWNORMAL).0 as isize
    };
    if code > 32 {
        Ok(())
    } else {
        Err(format!("Couldn't open {target} (Windows code {code})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_open_youtube_immediately_while_speaking() {
        let m = match_command("Open YouTube", false, false, &[]).unwrap();
        assert_eq!(m.key, "open:youtube");
        assert!(m.immediate);
        assert_eq!(
            m.action,
            InstantAction::OpenUrl { label: "YouTube".into(), url: "https://www.youtube.com".into() }
        );
        assert_eq!(m.remainder, None);

        // Whisper phonetic split
        let m2 = match_command("open you tube.", false, false, &[]).unwrap();
        assert_eq!(m2.key, "open:youtube");
    }

    #[test]
    fn does_not_fire_on_incomplete_prefix() {
        assert!(match_command("open", false, false, &[]).is_none());
        assert!(match_command("open you", false, false, &[]).is_none());
        assert!(match_command("search youtube for lo fi", false, false, &[]).is_none());
    }

    #[test]
    fn splits_continuation_for_followup() {
        let m = match_command("open youtube and search for lo fi beats", false, false, &[]).unwrap();
        assert_eq!(m.key, "open:youtube");
        assert_eq!(m.remainder.as_deref(), Some("search for lo fi beats"));
        let follow = match_followup(&m.key, m.remainder.as_deref().unwrap()).unwrap();
        assert_eq!(
            follow,
            InstantAction::OpenUrl {
                label: "YouTube search: lo fi beats".into(),
                url: "https://www.youtube.com/results?search_query=lo+fi+beats".into(),
            }
        );
    }

    #[test]
    fn handles_final_searches_and_domains_and_apps() {
        let s = match_command("Search YouTube for rust tutorials", true, false, &[]).unwrap();
        assert!(!s.immediate);
        assert_eq!(
            s.action,
            InstantAction::OpenUrl {
                label: "YouTube: rust tutorials".into(),
                url: "https://www.youtube.com/results?search_query=rust+tutorials".into(),
            }
        );
        let d = match_command("open docs.rs", false, false, &[]);
        // .rs isn't in TLDS; check .dev
        assert!(d.is_none());
        let d2 = match_command("open example.dev", false, false, &[]).unwrap();
        assert_eq!(
            d2.action,
            InstantAction::OpenUrl { label: "example.dev".into(), url: "https://example.dev".into() }
        );
        let a = match_command("open notepad", false, false, &[]).unwrap();
        assert_eq!(
            a.action,
            InstantAction::OpenApp { label: "Notepad".into(), target: "notepad.exe".into(), args: String::new() }
        );
    }

    #[test]
    fn respects_custom_shortcuts_and_validation() {
        let custom = vec![VoiceShortcut {
            phrase: "open dashboard".into(),
            target: "https://localhost:3000".into(),
            label: "Dashboard".into(),
        }];
        let m = match_command("Open dashboard", false, false, &custom).unwrap();
        assert_eq!(m.key, "custom:open dashboard");
        assert_eq!(
            m.action,
            InstantAction::OpenUrl { label: "Dashboard".into(), url: "https://localhost:3000".into() }
        );
        assert!(validate_shortcut_target("javascript:alert(1)").is_err());
        assert!(validate_shortcut_target("powershell -c del x").is_err());
        assert!(validate_shortcut_target("https://github.com").is_ok());
        assert!(validate_shortcut_target("notepad.exe").is_ok());
    }

    #[test]
    fn filters_whisper_hallucinations() {
        assert!(is_hallucination("[BLANK_AUDIO]"));
        assert!(is_hallucination("(music)"));
        assert!(is_hallucination("Thank you for watching."));
        assert!(is_hallucination("you"));
        assert!(!is_hallucination("open youtube"));
        assert!(!is_hallucination("stop"));
    }

    #[test]
    fn guards_agent_commands_by_task_state() {
        assert!(match_command("stop", false, false, &[]).is_none());
        assert_eq!(
            match_command("stop", false, true, &[]).unwrap().action,
            InstantAction::Agent(AgentCmd::Stop)
        );
        assert_eq!(
            match_command("stop listening", false, false, &[]).unwrap().action,
            InstantAction::Agent(AgentCmd::StopListening)
        );
    }
}
