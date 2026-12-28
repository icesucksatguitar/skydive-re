const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = id => document.getElementById(id);

let phase = 'over'; // running, paused, asking, waiting, or over
let said = '';
let message = null;
let problem = null;
let hotkeyProblem = null;
let settings = {
  theme: 'light',
  live_voice: true,
  instant_commands: true,
  voice_hold_mode: false,
  mic_device_id: '',
  vad_sensitivity: 50,
  silence_ms: 750,
};
let stops = 0;
let instantFlashTimer = null;

function resolveTheme(mode) {
  if (mode === 'system') return matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  return mode === 'dark' ? 'dark' : 'light';
}

function applyTheme(mode) {
  document.documentElement.dataset.theme = resolveTheme(mode);
}

matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => {
  if (settings?.theme === 'system') applyTheme('system');
});

function show(text, now = phase) {
  phase = now;
  message = text;
  const words = message ?? problem ?? hotkeyProblem;
  $('text').textContent = words ?? '';
  $('news').hidden = !words;

  const dot = $('news-dot');
  dot.className = 'dot';
  if (phase === 'running') dot.classList.add('ok', 'pulse');
  else if (phase === 'asking' || phase === 'paused' || phase === 'waiting') dot.classList.add('warn');
  else if (problem || hotkeyProblem) dot.classList.add('danger');
  else if (words) dot.classList.add('ok');

  $('yes').hidden = $('no').hidden = phase !== 'asking';
  $('resume').hidden = phase !== 'paused';
  $('next').hidden = phase !== 'waiting';
  $('stop').hidden = phase === 'over';
  $('guide').hidden = phase !== 'over';
  showGo();
}

const remark = text => show(phase === 'asking' || phase === 'waiting' ? `${said} (${text})` : text);
const showGo = () => ($('go').hidden = phase !== 'over' && !$('task').value);

async function check() {
  problem = await invoke('setup_problem');
  show(message);
  return problem;
}

// Save dragged position on release.
$('drag-grip').addEventListener('pointerup', () => {
  if (settings?.pill_position === 'custom') invoke('save_pill_position');
});
$('text').addEventListener('pointerup', () => {
  if (settings?.pill_position === 'custom') invoke('save_pill_position');
});

// Form & buttons
$('ask').onsubmit = async e => {
  e.preventDefault();
  if (problem && (await check())) return show(null);
  const text = $('task').value.trim();
  $('task').value = '';
  showGo();
  if (text) invoke('submit', { text, guide: $('guide').ariaPressed === 'true' });
};
$('task').oninput = showGo;
$('guide').onclick = () => ($('guide').ariaPressed = $('guide').ariaPressed !== 'true');
$('open-app').onclick = () => invoke('open_app_window');
$('stop').onclick = () => invoke('stop');
$('resume').onclick = () => invoke('resume');
$('yes').onclick = () => invoke('answer', { asked: 'asking', yes: true });
$('no').onclick = () => invoke('answer', { asked: 'asking', yes: false });
$('next').onclick = () => invoke('answer', { asked: 'waiting', yes: true });

listen('state', ({ payload: [now, text] }) => {
  said = text;
  show(text, now);
  if (now === 'over' && /^Claude Code (is|didn't)/.test(text)) {
    problem = text;
    show(null);
  }
  if (text === 'Stopped') {
    stops++;
    if (singleRec) stopSingleRecording(true);
  }
});

addEventListener('focus', () => {
  $('task').focus();
  if (problem) check();
});
addEventListener('contextmenu', e => e.target.id === 'task' || e.preventDefault());

// --- Live Streaming Voice Engine (works both in continuous Voice Mode & push-to-talk) ---

const SAMPLE_RATE = 16000;
const CHUNK_SIZE = 1024;
const PRE_ROLL_CHUNKS = 6; // ~384ms kept before speech onset so "open..." is never clipped
const PARTIAL_INTERVAL_MS = 400;
const MIN_PARTIAL_CHUNKS = 8; // ~512ms before first live decode
const MAX_UTTERANCE_CHUNKS = 180; // ~11.5s cap for one live utterance

let modelReady = false;
let downloading = false;
let voiceActive = false; // continuous live voice mode
let singleRec = false; // hold-to-talk / one-shot recording
let audioCtx = null;
let micStream = null;
let tapNode = null;

// Rolling utterance buffers
let preRoll = [];
let utterance = [];
let inSpeech = false;
let silenceSince = 0;
let lastPartialAt = 0;
let partialInFlight = false;
let firedKey = '';
let firedLabel = '';
let liveTranscript = '';
let lastAction = '';
let lastBroadcastLevel = 0;
let lastLevelAt = 0;
let voiceError = null;
let currentRms = 0;

function rmsThreshold() {
  const t = Math.max(0, Math.min(1, (settings.vad_sensitivity ?? 50) / 100));
  return 0.022 * (1 - t) + 0.004 * t;
}

function broadcastVoice(force = false) {
  const now = performance.now();
  if (!force && now - lastLevelAt < 90) return;
  lastLevelAt = now;
  const level = Math.min(1, currentRms / 0.06);
  lastBroadcastLevel = level;
  invoke('broadcast_voice_state', {
    payload: {
      active: voiceActive || singleRec,
      listening: inSpeech,
      transcript: liveTranscript,
      lastAction,
      level,
      error: voiceError,
      downloading,
      modelReady,
    },
  }).catch(() => {});

  // Update mini equalizer bars inside the pill.
  const h = v => `${Math.max(4, Math.min(12, Math.round(4 + v * 8)))}px`;
  $('eq1').style.height = h(level * 0.75);
  $('eq2').style.height = h(level * 1.15);
  $('eq3').style.height = h(level * 0.85);
}

function updateLiveBar() {
  const bar = $('live-bar');
  const txt = $('live-text');
  const tag = $('live-tag');
  const showBar = voiceActive || singleRec || !!lastAction;
  bar.hidden = !showBar;
  if (!showBar) return;

  bar.classList.toggle('ok', !!lastAction);
  if (liveTranscript) {
    txt.textContent = liveTranscript;
    txt.classList.remove('muted');
  } else if (lastAction) {
    txt.textContent = lastAction;
    txt.classList.remove('muted');
  } else if (voiceActive || singleRec) {
    txt.textContent = inSpeech ? 'Hearing you…' : 'Voice mode live — say “open youtube”…';
    txt.classList.add('muted');
  }

  if (lastAction) {
    tag.textContent = 'Instant';
    tag.hidden = false;
  } else {
    tag.hidden = true;
  }
}

function flashInstant(label) {
  lastAction = label;
  updateLiveBar();
  broadcastVoice(true);
  clearTimeout(instantFlashTimer);
  instantFlashTimer = setTimeout(() => {
    lastAction = '';
    updateLiveBar();
    broadcastVoice(true);
  }, 2600);
}

function updateMicButton() {
  const btn = $('mic');
  btn.ariaPressed = voiceActive ? 'true' : 'false';
  btn.classList.toggle('single-rec', singleRec && !voiceActive);
  btn.title = voiceActive
    ? 'Live Voice Mode is ON (click to stop)'
    : settings.voice_hold_mode
      ? 'Hold while speaking'
      : 'Click to toggle live voice mode';
}

function concatChunks(chunks) {
  const pcm = new Float32Array(chunks.length * CHUNK_SIZE);
  for (let i = 0; i < chunks.length; i++) pcm.set(chunks[i], i * CHUNK_SIZE);
  return new Uint8Array(pcm.buffer);
}

async function ensureModel() {
  modelReady = await invoke('voice_ready').catch(() => false);
  if (modelReady) return true;
  downloading = true;
  remark('Getting the speech model (57 MB, one time)…');
  broadcastVoice(true);
  try {
    await invoke('get_voice');
    modelReady = true;
    remark('Voice is ready.');
    return true;
  } catch (e) {
    voiceError = String(e);
    remark(voiceError);
    return false;
  } finally {
    downloading = false;
    broadcastVoice(true);
  }
}

async function openAudio() {
  if (audioCtx) return true;
  voiceError = null;
  const constraints = { audio: true };
  if (settings.mic_device_id) {
    constraints.audio = { deviceId: { ideal: settings.mic_device_id } };
  }
  try {
    micStream = await navigator.mediaDevices.getUserMedia(constraints);
  } catch (e) {
    // Fallback to default mic if preferred device was unplugged.
    if (settings.mic_device_id && e.name === 'OverconstrainedError') {
      micStream = await navigator.mediaDevices.getUserMedia({ audio: true });
    } else {
      throw e;
    }
  }
  audioCtx = new AudioContext({ sampleRate: SAMPLE_RATE });
  tapNode = audioCtx.createScriptProcessor(CHUNK_SIZE, 1, 1);
  tapNode.onaudioprocess = onAudioChunk;
  audioCtx.createMediaStreamSource(micStream).connect(tapNode).connect(audioCtx.destination);
  return true;
}

function closeAudio() {
  if (micStream) {
    micStream.getTracks().forEach(t => t.stop());
    micStream = null;
  }
  if (tapNode) {
    tapNode.disconnect();
    tapNode.onaudioprocess = null;
    tapNode = null;
  }
  if (audioCtx) {
    audioCtx.close().catch(() => {});
    audioCtx = null;
  }
  preRoll = [];
  utterance = [];
  inSpeech = false;
  silenceSince = 0;
  currentRms = 0;
  firedKey = '';
  firedLabel = '';
  liveTranscript = '';
}

function applyAgentCmd(cmd) {
  if (!cmd) return;
  if (cmd === 'guide_on') $('guide').ariaPressed = 'true';
  else if (cmd === 'guide_off') $('guide').ariaPressed = 'false';
  else if (cmd === 'stop_listening') stopVoiceMode();
}

async function runLiveDecode(chunks, isFinal) {
  if (!chunks.length) return;
  const pcmBytes = concatChunks(chunks);
  const beforeStops = stops;
  try {
    const res = await invoke('transcribe_live', pcmBytes, {
      headers: {
        'x-final': isFinal ? '1' : '0',
        'x-fired-key': encodeURIComponent(firedKey),
      },
    });
    if (stops !== beforeStops) return;

    if (res.text && !res.is_hallucination) {
      liveTranscript = res.text;
      updateLiveBar();
      broadcastVoice(true);
    }

    if (res.error) {
      remark(res.error);
    }

    if (res.executed_label) {
      firedKey = res.matched_key || firedKey;
      firedLabel = res.executed_label;
      flashInstant(res.executed_label);
      if (res.agent_cmd) applyAgentCmd(res.agent_cmd);
    } else if (res.matched_key && !firedKey) {
      firedKey = res.matched_key;
    }

    if (isFinal) {
      const rem = res.remainder?.trim() || '';
      if (firedKey && rem) {
        // User continued after an instant command (e.g. "open youtube and search for lo fi beats").
        const follow = await invoke('execute_instant_followup', { alreadyKey: firedKey, remainder: rem });
        if (follow) {
          flashInstant(follow);
        } else {
          const prompt = firedLabel
            ? `I already did this for the user (${firedLabel}). Now continue with: ${rem}`
            : res.text;
          invoke('submit', { text: prompt, guide: $('guide').ariaPressed === 'true' });
        }
      } else if (!firedKey && !res.is_hallucination && res.text && res.text.trim()) {
        // No instant command matched: hand off the task to Claude immediately!
        if (phase === 'over' && problem && (await check())) {
          show(null);
        } else {
          invoke('submit', { text: res.text.trim(), guide: $('guide').ariaPressed === 'true' });
        }
      }
    }
  } catch (e) {
    voiceError = String(e);
    remark(voiceError);
  }
}

function finishUtterance() {
  const snapshot = utterance.slice();
  const capturedKey = firedKey;
  inSpeech = false;
  silenceSince = 0;
  utterance = [];

  if (snapshot.length < 5) {
    firedKey = '';
    firedLabel = '';
    liveTranscript = '';
    updateLiveBar();
    return;
  }

  // Wait if a partial decode is still finishing so we don't lose a firedKey update or overlap Whisper.
  const runFinal = async () => {
    while (partialInFlight) await new Promise(r => setTimeout(r, 30));
    partialInFlight = true;
    firedKey = capturedKey || firedKey;
    try {
      await runLiveDecode(snapshot, true);
    } finally {
      partialInFlight = false;
      firedKey = '';
      firedLabel = '';
      if (voiceActive) {
        setTimeout(() => {
          if (!inSpeech) {
            liveTranscript = '';
            updateLiveBar();
            broadcastVoice(true);
          }
        }, 1200);
      }
    }
  };
  runFinal();
}

function onAudioChunk(e) {
  const data = e.inputBuffer.getChannelData(0).slice();
  let sum = 0;
  for (let i = 0; i < data.length; i++) sum += data[i] * data[i];
  currentRms = Math.sqrt(sum / data.length);
  const now = performance.now();
  const thresh = rmsThreshold();

  if (singleRec && !voiceActive) {
    // One-shot / hold-to-talk still streams live when `live_voice` is enabled!
    utterance.push(data);
    if (settings.live_voice && utterance.length >= MIN_PARTIAL_CHUNKS && !partialInFlight && now - lastPartialAt >= PARTIAL_INTERVAL_MS) {
      lastPartialAt = now;
      partialInFlight = true;
      const snap = utterance.slice();
      runLiveDecode(snap, false).finally(() => (partialInFlight = false));
    }
    if (utterance.length >= 940) stopSingleRecording(false);
    broadcastVoice();
    return;
  }

  // Continuous Voice Mode with pre-roll VAD.
  if (!inSpeech) {
    preRoll.push(data);
    if (preRoll.length > PRE_ROLL_CHUNKS) preRoll.shift();
    if (currentRms >= thresh) {
      inSpeech = true;
      silenceSince = 0;
      firedKey = '';
      firedLabel = '';
      liveTranscript = '';
      utterance = preRoll.slice();
      preRoll = [];
      lastPartialAt = now;
      updateLiveBar();
      broadcastVoice(true);
    } else {
      broadcastVoice();
    }
    return;
  }

  // Currently speaking.
  utterance.push(data);
  if (currentRms >= thresh * 0.72) {
    silenceSince = 0;
  } else if (!silenceSince) {
    silenceSince = now;
  }

  const silenceElapsed = silenceSince ? now - silenceSince : 0;
  const maxHit = utterance.length >= MAX_UTTERANCE_CHUNKS;

  // Fire live partial transcription while speaking (when act-as-you-speak is enabled).
  if (
    settings.live_voice &&
    !partialInFlight &&
    utterance.length >= MIN_PARTIAL_CHUNKS &&
    now - lastPartialAt >= PARTIAL_INTERVAL_MS &&
    silenceElapsed < (settings.silence_ms ?? 750)
  ) {
    lastPartialAt = now;
    partialInFlight = true;
    const snap = utterance.slice();
    runLiveDecode(snap, false).finally(() => (partialInFlight = false));
  }

  if (silenceElapsed >= (settings.silence_ms ?? 750) || maxHit) {
    finishUtterance();
  }
  broadcastVoice();
}

async function startVoiceMode() {
  if (voiceActive) return;
  if (!(await ensureModel())) return;
  invoke('preload_voice').catch(() => {});
  try {
    await openAudio();
  } catch (e) {
    const known = {
      NotFoundError: 'No microphone found.',
      NotAllowedError: 'Windows is blocking the microphone. Allow it in Settings → Privacy.',
    };
    voiceError = known[e.name] ?? e.message ?? String(e);
    remark(voiceError);
    broadcastVoice(true);
    return;
  }
  voiceActive = true;
  singleRec = false;
  liveTranscript = '';
  updateMicButton();
  updateLiveBar();
  broadcastVoice(true);
}

function stopVoiceMode() {
  if (!voiceActive && !singleRec) return;
  voiceActive = false;
  singleRec = false;
  closeAudio();
  updateMicButton();
  updateLiveBar();
  broadcastVoice(true);
}

async function startSingleRecording() {
  if (singleRec || voiceActive) return;
  if (!(await ensureModel())) return;
  invoke('preload_voice').catch(() => {});
  try {
    await openAudio();
  } catch (e) {
    const known = {
      NotFoundError: 'No microphone found.',
      NotAllowedError: 'Windows is blocking the microphone. Allow it in Settings → Privacy.',
    };
    voiceError = known[e.name] ?? e.message ?? String(e);
    remark(voiceError);
    broadcastVoice(true);
    return;
  }
  singleRec = true;
  inSpeech = true;
  utterance = [];
  firedKey = '';
  firedLabel = '';
  liveTranscript = '';
  updateMicButton();
  updateLiveBar();
  broadcastVoice(true);
}

async function stopSingleRecording(cancel = false) {
  if (!singleRec) return;
  const snap = utterance.slice();
  const capturedKey = firedKey;
  singleRec = false;
  closeAudio();
  updateMicButton();
  updateLiveBar();
  if (cancel || snap.length < 4) {
    broadcastVoice(true);
    return;
  }
  while (partialInFlight) await new Promise(r => setTimeout(r, 30));
  partialInFlight = true;
  firedKey = capturedKey;
  try {
    await runLiveDecode(snap, true);
  } finally {
    partialInFlight = false;
    firedKey = '';
    firedLabel = '';
    liveTranscript = '';
    updateLiveBar();
    broadcastVoice(true);
  }
}

let pressedAt = 0;
$('mic').onpointerdown = e => {
  if (e.button !== 0) return;
  $('mic').setPointerCapture(e.pointerId);
  pressedAt = e.timeStamp;
  if (voiceActive) {
    stopVoiceMode();
  } else if (singleRec) {
    stopSingleRecording(false);
  } else if (settings.voice_hold_mode) {
    startSingleRecording();
  } else {
    startVoiceMode();
  }
};
$('mic').onpointerup = e => {
  if (singleRec && !voiceActive && (settings.voice_hold_mode || e.timeStamp - pressedAt > 400)) {
    stopSingleRecording(false);
  }
};
$('mic').onclick = e => {
  if (e.detail !== 0) return;
  if (voiceActive) stopVoiceMode();
  else startVoiceMode();
};

// Keep continuous Voice Mode running even when pill is hidden; only cancel one-shot recording.
listen('hidden', () => {
  if (singleRec && !voiceActive) stopSingleRecording(true);
});

listen('hotkey-voice', () => {
  if (voiceActive) stopVoiceMode();
  else startVoiceMode();
});

listen('hotkey-guide', () => {
  $('guide').ariaPressed = 'true';
  $('task').focus();
});

listen('set-voice-mode', ({ payload }) => {
  if (payload) startVoiceMode();
  else stopVoiceMode();
});

listen('settings-updated', ({ payload }) => {
  const micChanged = payload.mic_device_id !== settings.mic_device_id;
  settings = payload;
  applyTheme(settings.theme);
  if (micChanged && voiceActive) {
    closeAudio();
    openAudio().catch(e => {
      voiceError = String(e);
      remark(voiceError);
    });
  }
});

listen('voice-model-ready', () => {
  modelReady = true;
  broadcastVoice(true);
});

// --- Load & Start ---
async function init() {
  const data = await invoke('load');
  settings = data.settings;
  hotkeyProblem = data.hotkey_problem;
  applyTheme(settings.theme);
  if (data.phase !== 'over' || data.status_text) {
    said = data.status_text;
    show(data.status_text || null, data.phase);
  } else {
    show(null, 'over');
  }
  modelReady = await invoke('voice_ready').catch(() => false);
  broadcastVoice(true);
  check();
}

new ResizeObserver(([entry]) => {
  const h = entry.borderBoxSize?.[0]?.blockSize ?? entry.contentRect.height;
  if (h > 0) invoke('fit_pill', { height: h });
}).observe($('pill-shell'));

init();
