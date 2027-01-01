const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = id => document.getElementById(id);

let settings = null;
let hotkeyErrors = {};
let recordingSlot = null;
let voiceState = { active: false, listening: false, transcript: '', lastAction: '', level: 0, error: null, downloading: false, modelReady: false };
let currentPhase = 'over';
let currentStatus = '';
let toastTimer = null;

const HOTKEY_META = [
  { slot: 'hotkey', label: 'Toggle floating pill', hint: 'Show or hide the floating bar from anywhere.', def: 'Ctrl+Space', optional: false },
  { slot: 'voice_hotkey', label: 'Toggle voice mode', hint: 'Start or stop continuous live voice recognition.', def: 'Ctrl+Shift+Space', optional: true },
  { slot: 'app_hotkey', label: 'Open Skydive RE app', hint: 'Bring this window to the front.', def: 'Ctrl+Shift+O', optional: true },
  { slot: 'guide_hotkey', label: 'Summon in Guide mode', hint: 'Open the pill with Guide mode enabled.', def: 'Ctrl+Shift+G', optional: true },
  { slot: 'stop_hotkey', label: 'Global stop shortcut', hint: 'Optional backup to Escape ×2.', def: '', optional: true },
];

function toast(text, isError = false) {
  const el = $('toast');
  el.textContent = text;
  el.classList.toggle('error', isError);
  el.classList.add('visible');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove('visible'), isError ? 3600 : 2100);
}

function resolveTheme(mode) {
  if (mode === 'system') {
    return matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  }
  return mode === 'dark' ? 'dark' : 'light';
}

function applyTheme(mode) {
  document.documentElement.dataset.theme = resolveTheme(mode);
}

matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => {
  if (settings?.theme === 'system') applyTheme('system');
});

// --- Navigation ---
function switchTab(tab) {
  document.querySelectorAll('.nav-item').forEach(btn => {
    btn.setAttribute('aria-current', btn.dataset.tab === tab ? 'page' : 'false');
  });
  document.querySelectorAll('main .view').forEach(sec => {
    sec.hidden = sec.id !== `tab-${tab}`;
  });
  if (tab === 'voice') refreshMics();
}

document.querySelectorAll('.nav-item').forEach(btn => {
  btn.onclick = () => switchTab(btn.dataset.tab);
});
document.querySelectorAll('[data-goto]').forEach(btn => {
  btn.onclick = () => switchTab(btn.dataset.goto);
});

// --- Save / Render ---
async function saveSettings(patch, showSaved = true) {
  const next = { ...settings, ...patch };
  try {
    hotkeyErrors = await invoke('save_settings', { settings: next });
    settings = next;
    renderAll();
    const firstErr = Object.values(hotkeyErrors)[0];
    if (firstErr) toast(firstErr, true);
    else if (showSaved) toast('Saved');
    return true;
  } catch (e) {
    toast(String(e), true);
    renderAll();
    return false;
  }
}

function renderKeyCaps(combo) {
  const wrap = document.createElement('div');
  wrap.className = 'key-combo';
  if (!combo) {
    const empty = document.createElement('span');
    empty.className = 'empty';
    empty.textContent = 'Not set';
    wrap.append(empty);
    return wrap;
  }
  for (const part of combo.split('+')) {
    const kbd = document.createElement('kbd');
    kbd.textContent = part;
    wrap.append(kbd);
  }
  return wrap;
}

function renderHotkeys() {
  const host = $('hotkey-rows');
  host.replaceChildren();
  for (const meta of HOTKEY_META) {
    const row = document.createElement('div');
    row.className = 'row';

    const info = document.createElement('div');
    info.className = 'row-info';
    const lbl = document.createElement('div');
    lbl.className = 'row-label';
    lbl.textContent = meta.label;
    const hint = document.createElement('div');
    hint.className = 'row-hint';
    hint.textContent = meta.hint;
    info.append(lbl, hint);

    if (hotkeyErrors[meta.slot]) {
      const err = document.createElement('div');
      err.className = 'row-error';
      err.textContent = hotkeyErrors[meta.slot];
      info.append(err);
    }

    const controls = document.createElement('div');
    controls.className = 'hotkey-controls';
    controls.append(renderKeyCaps(settings[meta.slot]));

    const rec = document.createElement('button');
    rec.type = 'button';
    const isRec = recordingSlot === meta.slot;
    rec.className = `btn sm record-btn${isRec ? ' recording' : ''}`;
    rec.textContent = isRec ? 'Press keys…' : 'Record';
    rec.onclick = () => {
      recordingSlot = isRec ? null : meta.slot;
      renderHotkeys();
    };
    controls.append(rec);

    if (meta.optional && settings[meta.slot]) {
      const clr = document.createElement('button');
      clr.type = 'button';
      clr.className = 'btn ghost sm';
      clr.textContent = 'Clear';
      clr.onclick = () => {
        recordingSlot = null;
        saveSettings({ [meta.slot]: '' });
      };
      controls.append(clr);
    }

    row.append(info, controls);
    host.append(row);
  }

  // Overview summary
  const summary = $('overview-hotkeys');
  summary.replaceChildren();
  for (const meta of HOTKEY_META.slice(0, 4)) {
    const item = document.createElement('div');
    item.className = 'summary-hotkey-item';
    const name = document.createElement('span');
    name.textContent = meta.label;
    item.append(name, renderKeyCaps(settings[meta.slot]));
    summary.append(item);
  }
}

addEventListener('keydown', e => {
  if (!recordingSlot) return;
  if (e.key === 'Escape') {
    e.preventDefault();
    recordingSlot = null;
    renderHotkeys();
    return;
  }
  if (/^(Control|Alt|Shift|Meta)/.test(e.code)) return;
  e.preventDefault();
  const held = [e.ctrlKey && 'Ctrl', e.altKey && 'Alt', e.shiftKey && 'Shift', e.metaKey && 'Super'].filter(Boolean);
  if (!held.some(k => k !== 'Shift') && !/^F\d+$/.test(e.code)) {
    toast('Include Ctrl, Alt, or Super (or use an F-key).', true);
    return;
  }
  const key = e.keyCode >= 48 && e.keyCode <= 90 ? String.fromCharCode(e.keyCode) : e.code.replace(/^Key/, '').replace(/^Digit/, '');
  const slot = recordingSlot;
  recordingSlot = null;
  saveSettings({ [slot]: [...held, key].join('+') });
});

function renderShortcuts() {
  const list = $('shortcut-list');
  list.replaceChildren();
  const items = settings.voice_shortcuts || [];
  if (!items.length) {
    const empty = document.createElement('p');
    empty.className = 'card-desc';
    empty.textContent = 'No custom shortcuts yet.';
    list.append(empty);
    return;
  }
  items.forEach((sc, idx) => {
    const row = document.createElement('div');
    row.className = 'shortcut-item';
    const left = document.createElement('div');
    left.style.minWidth = '0';
    const phrase = document.createElement('div');
    phrase.className = 'phrase';
    phrase.textContent = `“${sc.phrase}”`;
    const target = document.createElement('div');
    target.className = 'target';
    target.textContent = sc.target;
    left.append(phrase, target);

    const rm = document.createElement('button');
    rm.type = 'button';
    rm.className = 'btn ghost sm';
    rm.textContent = 'Remove';
    rm.onclick = () => {
      const updated = items.filter((_, i) => i !== idx);
      saveSettings({ voice_shortcuts: updated });
    };
    row.append(left, rm);
    list.append(row);
  });
}

function renderSegmented(id, value) {
  const wrap = $(id);
  wrap.querySelectorAll('button').forEach(btn => {
    btn.setAttribute('aria-pressed', btn.dataset.value === value ? 'true' : 'false');
  });
}

function renderThemePicker(mode) {
  $('theme-picker').querySelectorAll('button').forEach(btn => {
    btn.setAttribute('aria-pressed', btn.dataset.theme === mode ? 'true' : 'false');
  });
}

function renderHistory(items = []) {
  const host = $('history-list');
  host.replaceChildren();
  if (!items.length) {
    const empty = document.createElement('p');
    empty.className = 'card-desc';
    empty.textContent = 'No actions yet in this session.';
    host.append(empty);
    return;
  }
  for (const item of items.slice(0, 12)) {
    const el = document.createElement('div');
    el.className = 'history-item';

    const main = document.createElement('div');
    main.className = 'history-main';
    const text = document.createElement('div');
    text.className = 'history-text';
    text.textContent = item.text;
    const meta = document.createElement('div');
    meta.className = 'history-meta';
    const when = new Date(item.timestamp_ms).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    meta.textContent = `${item.status} · ${when}`;
    main.append(text, meta);

    const chip = document.createElement('span');
    chip.className = `chip${item.kind === 'instant' ? ' ok' : ''}`;
    chip.textContent = item.kind === 'instant' ? 'Instant' : item.kind === 'guide' ? 'Guide' : 'Agent';

    el.append(main, chip);
    host.append(el);
  }
}

function renderRunState() {
  const active = currentPhase !== 'over';
  const dot = $('sidebar-dot');
  const txt = $('sidebar-status-text');
  dot.className = 'status-dot';
  if (active) {
    dot.classList.add(currentPhase === 'running' ? 'ok' : 'warn');
    if (currentPhase === 'running') dot.classList.add('pulse');
    txt.textContent = currentPhase[0].toUpperCase() + currentPhase.slice(1);
  } else if (voiceState.active) {
    dot.classList.add('ok', 'pulse');
    txt.textContent = voiceState.listening ? 'Hearing you…' : 'Voice live';
  } else {
    txt.textContent = 'Ready';
  }

  $('active-run-card').hidden = !active;
  $('app-stop').hidden = !active;
  if (active) {
    $('active-run-phase').textContent = currentPhase[0].toUpperCase() + currentPhase.slice(1);
    $('active-run-text').textContent = currentStatus || 'Working…';
    $('app-yes').hidden = $('app-no').hidden = currentPhase !== 'asking';
    $('app-resume').hidden = currentPhase !== 'paused';
    $('app-next').hidden = currentPhase !== 'waiting';
    $('app-pause').hidden = currentPhase !== 'running';
  }
}

function renderVoiceState() {
  const { active, listening, transcript, lastAction, level, error, downloading, modelReady } = voiceState;
  const hero = $('voice-hero');
  hero.classList.toggle('active', active);

  const chip = $('voice-hero-chip');
  const overviewChip = $('voice-chip');
  if (downloading) {
    chip.className = overviewChip.className = 'chip warn';
    chip.textContent = overviewChip.textContent = 'Downloading…';
  } else if (active) {
    chip.className = overviewChip.className = 'chip ok';
    chip.textContent = overviewChip.textContent = listening ? 'Listening' : 'Live';
  } else if (modelReady) {
    chip.className = overviewChip.className = 'chip';
    chip.textContent = overviewChip.textContent = 'Ready';
  } else {
    chip.className = overviewChip.className = 'chip warn';
    chip.textContent = overviewChip.textContent = 'Model needed';
  }

  $('btn-voice-toggle').textContent = active ? 'Stop Voice Mode' : 'Enable Voice Mode';
  $('btn-voice-toggle').classList.toggle('danger', active);
  $('btn-voice-toggle').classList.toggle('primary', !active);
  $('btn-overview-voice').textContent = active ? 'Stop Voice Mode' : 'Start Voice Mode';
  $('btn-overview-voice').classList.toggle('danger', active);
  $('btn-overview-voice').classList.toggle('primary', !active);
  $('btn-overview-download').hidden = modelReady || downloading;
  $('btn-model-action').textContent = downloading ? 'Downloading…' : modelReady ? 'Ready' : 'Download (57 MB)';
  $('btn-model-action').disabled = downloading || modelReady;
  $('model-status-hint').textContent = modelReady
    ? 'Downloaded and kept warm in memory for instant streaming recognition.'
    : '57 MB quantized English Whisper model (one-time download).';

  if (error) {
    $('voice-hero-desc').textContent = error;
  } else if (active) {
    $('voice-hero-desc').textContent = listening
      ? 'Hearing speech — matching instant commands live…'
      : 'Listening silently in the background. Say “open youtube” anytime.';
  } else {
    $('voice-hero-desc').textContent = 'Hands-free continuous listening. Commands trigger as you speak.';
  }

  $('voice-meter').style.width = `${Math.min(100, Math.round((level || 0) * 100))}%`;
  const tx = $('live-transcript-text');
  if (transcript) {
    tx.textContent = transcript;
    tx.classList.remove('muted');
  } else {
    tx.textContent = active ? 'Listening for speech…' : 'Live transcript will appear here when you speak…';
    tx.classList.add('muted');
  }

  const last = $('live-last-action');
  if (lastAction) {
    last.textContent = lastAction;
    last.hidden = false;
  } else {
    last.hidden = true;
  }

  renderRunState();
}

function renderAll() {
  if (!settings) return;
  applyTheme(settings.theme);
  $('opt-live-voice').checked = !!settings.live_voice;
  $('opt-instant-commands').checked = !!settings.instant_commands;
  $('opt-mic').value = settings.mic_device_id || '';
  $('opt-sensitivity').value = settings.vad_sensitivity;
  $('opt-sensitivity-val').textContent = `${settings.vad_sensitivity}%`;
  $('opt-silence').value = settings.silence_ms;
  $('opt-silence-val').textContent = `${settings.silence_ms} ms`;
  $('opt-pause-mouse').checked = !!settings.pause_on_mouse;
  $('opt-step-limit').value = settings.step_limit;
  $('opt-start-pill').checked = !!settings.start_with_pill;
  $('opt-tray').checked = !!settings.minimize_to_tray;
  renderSegmented('seg-voice-hold', settings.voice_hold_mode ? 'hold' : 'toggle');
  renderSegmented('seg-speed', settings.speed);
  renderSegmented('seg-model', settings.model);
  renderSegmented('seg-pill-pos', settings.pill_position);
  renderThemePicker(settings.theme);
  renderHotkeys();
  renderShortcuts();
  renderVoiceState();
}

// --- Claude & Model Checks ---
async function checkClaude() {
  $('claude-chip').className = 'chip';
  $('claude-chip').textContent = 'Checking…';
  const problem = await invoke('setup_problem');
  if (problem) {
    $('claude-chip').className = 'chip danger';
    $('claude-chip').textContent = 'Action needed';
    $('claude-desc').textContent = problem;
  } else {
    $('claude-chip').className = 'chip ok';
    $('claude-chip').textContent = 'Connected';
    $('claude-desc').textContent = 'Using your signed-in Claude plan via the local CLI. No API key needed.';
  }
}

async function checkModel() {
  voiceState.modelReady = await invoke('voice_ready').catch(() => false);
  renderVoiceState();
}

async function downloadModel() {
  voiceState.downloading = true;
  renderVoiceState();
  try {
    await invoke('get_voice');
    voiceState.modelReady = true;
    toast('Speech model ready');
  } catch (e) {
    toast(String(e), true);
  } finally {
    voiceState.downloading = false;
    renderVoiceState();
  }
}

async function refreshMics() {
  try {
    const devices = await navigator.mediaDevices.enumerateDevices();
    const mics = devices.filter(d => d.kind === 'audioinput');
    const sel = $('opt-mic');
    const prev = settings?.mic_device_id || '';
    sel.replaceChildren();
    const def = document.createElement('option');
    def.value = '';
    def.textContent = 'System default';
    sel.append(def);
    for (const m of mics) {
      if (!m.deviceId || m.deviceId === 'default') continue;
      const opt = document.createElement('option');
      opt.value = m.deviceId;
      opt.textContent = m.label || `Microphone ${sel.options.length}`;
      sel.append(opt);
    }
    sel.value = prev;
  } catch {}
}

// --- Wire Events ---
$('app-composer').onsubmit = e => {
  e.preventDefault();
  const text = $('app-task').value.trim();
  if (!text) return;
  $('app-task').value = '';
  invoke('submit', { text, guide: $('app-guide').ariaPressed === 'true' });
};
$('app-guide').onclick = () => {
  $('app-guide').ariaPressed = $('app-guide').ariaPressed !== 'true';
};
$('app-stop').onclick = $('app-stop-inline').onclick = () => invoke('stop');
$('app-pause').onclick = () => invoke('pause_run');
$('app-resume').onclick = () => invoke('resume');
$('app-yes').onclick = () => invoke('answer', { asked: 'asking', yes: true });
$('app-no').onclick = () => invoke('answer', { asked: 'asking', yes: false });
$('app-next').onclick = () => invoke('answer', { asked: 'waiting', yes: true });

$('btn-toggle-pill').onclick = () => invoke('show_pill_cmd');
$('btn-quit').onclick = () => invoke('quit');
$('btn-recheck-claude').onclick = checkClaude;
$('btn-overview-download').onclick = $('btn-model-action').onclick = downloadModel;
$('btn-clear-history').onclick = () => invoke('clear_history');

const toggleVoice = () => invoke('set_voice_mode', { enabled: !voiceState.active });
$('btn-voice-toggle').onclick = $('btn-overview-voice').onclick = toggleVoice;

$('opt-live-voice').onchange = e => saveSettings({ live_voice: e.target.checked });
$('opt-instant-commands').onchange = e => saveSettings({ instant_commands: e.target.checked });
$('opt-mic').onchange = e => saveSettings({ mic_device_id: e.target.value });
$('opt-sensitivity').oninput = e => ($('opt-sensitivity-val').textContent = `${e.target.value}%`);
$('opt-sensitivity').onchange = e => saveSettings({ vad_sensitivity: Number(e.target.value) });
$('opt-silence').oninput = e => ($('opt-silence-val').textContent = `${e.target.value} ms`);
$('opt-silence').onchange = e => saveSettings({ silence_ms: Number(e.target.value) });
$('opt-pause-mouse').onchange = e => saveSettings({ pause_on_mouse: e.target.checked });
$('opt-step-limit').onchange = e => saveSettings({ step_limit: Math.max(5, Math.min(250, Number(e.target.value) || 50)) });
$('opt-start-pill').onchange = e => saveSettings({ start_with_pill: e.target.checked });
$('opt-tray').onchange = e => saveSettings({ minimize_to_tray: e.target.checked });

$('seg-voice-hold').querySelectorAll('button').forEach(btn => {
  btn.onclick = () => saveSettings({ voice_hold_mode: btn.dataset.value === 'hold' });
});
$('seg-speed').querySelectorAll('button').forEach(btn => {
  btn.onclick = () => saveSettings({ speed: btn.dataset.value });
});
$('seg-model').querySelectorAll('button').forEach(btn => {
  btn.onclick = () => saveSettings({ model: btn.dataset.value });
});
$('seg-pill-pos').querySelectorAll('button').forEach(btn => {
  btn.onclick = () => saveSettings({ pill_position: btn.dataset.value });
});
$('theme-picker').querySelectorAll('button').forEach(btn => {
  btn.onclick = () => saveSettings({ theme: btn.dataset.theme });
});

$('btn-reset-pos').onclick = async () => {
  await invoke('reset_pill_position');
  toast('Pill position reset');
};

$('btn-reset-hotkeys').onclick = () => {
  recordingSlot = null;
  saveSettings({
    hotkey: 'Ctrl+Space',
    voice_hotkey: 'Ctrl+Shift+Space',
    app_hotkey: 'Ctrl+Shift+O',
    guide_hotkey: 'Ctrl+Shift+G',
    stop_hotkey: '',
  });
};

$('shortcut-form').onsubmit = async e => {
  e.preventDefault();
  const phrase = $('sc-phrase').value.trim();
  const rawTarget = $('sc-target').value.trim();
  $('sc-error').hidden = true;
  if (!phrase || !rawTarget) {
    $('sc-error').textContent = 'Enter both a spoken phrase and a URL or app target.';
    $('sc-error').hidden = false;
    return;
  }
  try {
    const normalizedTarget = await invoke('validate_shortcut', { target: rawTarget });
    const next = [...(settings.voice_shortcuts || []), { phrase, target: normalizedTarget, label: phrase }];
    const ok = await saveSettings({ voice_shortcuts: next });
    if (ok) {
      $('sc-phrase').value = '';
      $('sc-target').value = '';
    }
  } catch (err) {
    $('sc-error').textContent = String(err);
    $('sc-error').hidden = false;
  }
};

// --- Backend Listeners ---
listen('state', ({ payload: [phase, text] }) => {
  currentPhase = phase;
  currentStatus = text;
  renderRunState();
});
listen('settings-updated', ({ payload }) => {
  settings = payload;
  renderAll();
});
listen('hotkey-errors', ({ payload }) => {
  hotkeyErrors = payload || {};
  renderHotkeys();
});
listen('history-updated', ({ payload }) => renderHistory(payload || []));
listen('voice-state', ({ payload }) => {
  voiceState = { ...voiceState, ...payload };
  renderVoiceState();
});
listen('voice-model-ready', () => {
  voiceState.modelReady = true;
  renderVoiceState();
});

// --- Start ---
(async () => {
  const data = await invoke('load');
  settings = data.settings;
  hotkeyErrors = data.hotkey_errors || {};
  currentPhase = data.phase || 'over';
  currentStatus = data.status_text || '';
  $('data-dir-path').textContent = data.data_dir || '—';
  renderAll();
  renderHistory(data.history || []);
  renderRunState();
  checkClaude();
  checkModel();
  refreshMics();
})();
