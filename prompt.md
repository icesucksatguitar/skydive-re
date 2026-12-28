Build a lightweight, local-first Windows desktop computer-use agent modeled after OpenAI's Skydive, using Rust, Tauri v2, and a minimal HTML/CSS/JS frontend.

CORE CONSTRAINT — NO API KEY:
- Do NOT use the Anthropic HTTP API or ask for an ANTHROPIC_API_KEY.
- Instead, invoke the locally installed and authenticated `claude` CLI (Claude Code) as a subprocess using headless/streaming mode (`claude -p --output-format stream-json ...`) so it runs entirely on the user's existing Claude Pro subscription.
- Include a startup check that verifies `claude` is installed and authenticated, and shows a clear one-line setup status if not.

ARCHITECTURE & FEATURES:
1. Screen Capture & Loop (`src-tauri/src/capture.rs`):
   - Capture the primary monitor (handle 1800p / high-DPI scaling accurately so click coordinates match logical vs. physical pixels).
   - Compress captures to fast JPEG/WebP in memory before passing them to the agent loop.
   - Maintain a continuous loop while a task is active: capture -> send screen + user intent + recent action history to `claude` CLI -> parse structured JSON action -> execute -> re-capture.
   - Never save screenshots or audio to disk unless explicitly debugging.

2. Input & OS Control (`src-tauri/src/control.rs`):
   - Implement Windows mouse movement (smooth interpolated cursor path with configurable speed: Deliberate, Normal, Fast), left/right/double click, drag, scroll, typing, and hotkey combos using `enigo` or native Win32 `SendInput`.
   - Before executing high-risk actions (file deletion, sending messages, terminal commands that modify system files, or clicking submit/pay buttons), pause execution and show a quick inline confirmation bar.

3. Transparent Screen Overlay (`overlay` Tauri window):
   - A click-through, always-on-top, frameless transparent window spanning the entire screen.
   - Allows the agent to draw temporary annotations: highlight circles around UI elements, arrows, bounding boxes, and crisp floating text labels (e.g., for "Guide Mode" where it points instead of clicking).
   - Includes a subtle corner status pill showing what the agent is currently doing.

4. Floating Control Pill & Minimalist UI:
   - Global hotkey (`Ctrl+Space` by default, configurable) summons/hides a compact floating pill from anywhere.
   - Design system: ultra-minimalist, distraction-free. Warm off-white (`#F5F2EB`) background, pure black (`#000000`) text and borders, zero gradients, zero neon glows, zero clutter.
   - Supports both typed commands and push-to-talk / toggle voice input (using local Whisper / Web Speech API so no external voice API key is needed).
   - Allow mid-task steering: typing or speaking a new instruction while the agent is working immediately interrupts the current plan and redirects it.

5. Hard Safety & Override:
   - Pressing `Escape` twice within 1 second immediately kills the active `claude` subprocess, clears all overlay drawings, and stops all mouse/keyboard input.
   - Moving the physical mouse significantly while the agent is acting pauses control immediately and yields priority to the user.
   - Clicking the Stop button on the floating pill halts everything immediately.

6. Action Protocol:
   - Instruct the `claude` CLI subprocess via system prompt to respond strictly in valid JSON with one of:
     - `{"type": "click", "x": int, "y": int, "button": "left|right|double", "reason": "..."}`
     - `{"type": "type", "text": "...", "reason": "..."}`
     - `{"type": "hotkey", "keys": ["ctrl", "c"], "reason": "..."}`
     - `{"type": "annotate", "shape": "circle|box|arrow|text", "x": int, "y": int, "w": int, "h": int, "label": "...", "reason": "..."}`
     - `{"type": "confirm", "action": "...", "message": "..."}`
     - `{"type": "done", "summary": "..."}`
   - Parse and validate strictly with `serde_json`. If the CLI returns malformed output, retry once with a repair prompt.

DELIVERABLES:
- Set up the complete Tauri v2 + Rust workspace cleanly with modular files (`capture.rs`, `control.rs`, `cli_bridge.rs`, `hotkey.rs`, `overlay.rs`, `main.rs`).
- Build the frontend floating pill and transparent annotation overlay.
- Ensure `cargo tauri dev` compiles cleanly on Windows.
- Finish with a brief note explaining how to verify `claude` CLI auth and launch the app.