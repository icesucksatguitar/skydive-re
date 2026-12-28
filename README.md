# Skydive RE

A lightweight, local-first Windows desktop agent that uses your PC for you. Type or speak what you want — instant commands like **"open youtube"** execute right while you're speaking, and complex multi-step tasks run through your signed-in `claude` CLI with no API key required.

## Check Claude

```
claude auth status
```

You want `"loggedIn": true` and `"authMethod": "claude.ai"`. If not, run `claude auth login`. You also need Claude Code 2.1.352 or newer (`claude update`). Both the dedicated app window and floating pill show live connection status.

## Launch

```
cargo tauri dev
```

For a standalone app, run `cargo tauri build --no-bundle` and open `src-tauri\target\release\skydive-re.exe`.

To build you need [Rust](https://rustup.rs), the Tauri CLI (`cargo install tauri-cli --version "^2" --locked`), and CMake and LLVM for the speech engine (`winget install Kitware.CMake LLVM.LLVM`).

## What's Inside

- **Dedicated App Window & System Tray:** Manage settings, voice & live commands, hotkeys, behavior/safety, appearance, custom voice shortcuts, and session activity from one desktop window. Closing the window keeps Skydive RE running in the tray (configurable).
- **Floating Command Pill:** Always-on-top compact bar with a dedicated drag handle (`⋮⋮`), live streaming transcript bar, Guide toggle, settings button, and instant Stop.
- **Instant Live Voice Mode:** Keeps the local 57 MB Whisper model warm in memory and transcribes continuously as you speak — saying **"open youtube"**, **"open spotify"**, **"open notepad"**, **"new tab"**, **"mute"**, or your own custom voice shortcuts executes immediately in milliseconds, without waiting for Claude. Multi-step continuations (like *"open youtube and search for lo fi beats"*) automatically follow through.
- **Configurable Hotkeys:** Customize shortcuts in **Hotkeys**:
  - **Ctrl+Space** — Toggle floating pill
  - **Ctrl+Shift+Space** — Toggle live voice mode
  - **Ctrl+Shift+O** — Open Skydive RE app window
  - **Ctrl+Shift+G** — Summon pill in Guide mode
  - **Escape twice** (within 1s) — Always-on hardware emergency stop
- **Guide Mode:** Points at each step with click-through screen annotations and waits for you to act.

## Privacy & Safety

- Screenshots and recordings are never saved to disk. Only settings, the speech model, and WebView2 state are stored in `%LOCALAPPDATA%\dev.skydive-re.desktop`.
- Moving the mouse significantly pauses control (configurable).
- Built-in confirmation prompts guard deleting, sending, paying/submitting, and system-changing terminal commands.
- Each agent step sends a screenshot of your main monitor to Claude under your own account: [claude.ai/settings/data-privacy-controls](https://claude.ai/settings/data-privacy-controls).
- Windows shields apps that run as administrator: while one is in front, this app can't click, type, or see Escape there. The Stop button still works.
