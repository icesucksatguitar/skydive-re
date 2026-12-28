//! Speech to text with Whisper on this PC. The model stays warm in memory for instant streaming
//! recognition; recordings stay in memory and never touch disk.

use sha2::{Digest, Sha256};
use std::{
    env, fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    thread,
};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const MODEL: &str = "ggml-base.en-q5_1.bin";
const FROM: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1";
const SHA256: &str = "4baf70dd0d7c4247ba2b81fafd9c01005ac77c2f9ef064e00dcf195d0e2fdd2f";

/// Cached Whisper model so live streaming chunks decode in ~100-250ms instead of reloading 57 MB every time.
static WARM: Mutex<Option<(PathBuf, WhisperContext)>> = Mutex::new(None);

pub fn model(dir: &Path) -> PathBuf {
    dir.join(MODEL)
}

/// Gets the 57 MB speech model, once. It is only put in place after its checksum matches.
pub fn download(dir: &Path) -> Result<(), String> {
    let failed = |e: String| format!("Couldn't get the speech model: {}", e.trim());
    let part = dir.join("model.part");
    fs::create_dir_all(dir).map_err(|e| failed(e.to_string()))?;
    // curl comes with Windows, which saves this app an HTTP stack for one file.
    let curl = PathBuf::from(env::var_os("SystemRoot").unwrap_or("C:\\Windows".into())).join("System32\\curl.exe");
    let get = Command::new(curl)
        .args(["--fail", "--location", "--silent", "--show-error", "--connect-timeout", "20"])
        .args(["--speed-limit", "1000", "--speed-time", "30", "--output"]) // gives up if the connection stalls
        .arg(&part)
        .arg(format!("{FROM}/{MODEL}"))
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .map_err(|e| failed(e.to_string()))?;
    if !get.status.success() {
        return Err(failed(String::from_utf8_lossy(&get.stderr).into_owned()));
    }
    let bytes = fs::read(&part).map_err(|e| failed(e.to_string()))?;
    let digest: String = Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect();
    if digest != SHA256 {
        let _ = fs::remove_file(&part);
        return Err(failed("the download was damaged. Try again.".into()));
    }
    fs::rename(&part, model(dir)).map_err(|e| failed(e.to_string()))?;
    if let Ok(mut guard) = WARM.lock() {
        *guard = None;
    }
    Ok(())
}

/// Loads the Whisper model into memory ahead of time so the first spoken word decodes immediately.
pub fn preload(model_path: &Path) -> Result<(), String> {
    let mut guard = WARM.lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut guard, model_path)
}

fn ensure_loaded(slot: &mut Option<(PathBuf, WhisperContext)>, model_path: &Path) -> Result<(), String> {
    if slot.as_ref().is_some_and(|(p, _)| p == model_path) {
        return Ok(());
    }
    whisper_rs::install_logging_hooks(); // without a logger behind them, these silence whisper.cpp
    let ctx = WhisperContext::new_with_params(model_path, WhisperContextParameters::default()).map_err(|e| e.to_string())?;
    *slot = Some((model_path.to_path_buf(), ctx));
    Ok(())
}

fn peak_rms(pcm: &[f32]) -> f32 {
    let loudness = |frame: &[f32]| (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
    pcm.chunks(480).map(loudness).fold(0.0, f32::max)
}

/// `pcm` is mono at 16 kHz. Empty if nobody spoke: on silence Whisper makes up words, which would then run as a task.
pub fn transcribe(model_path: &Path, pcm: Vec<f32>) -> Result<String, String> {
    transcribe_inner(model_path, pcm, 0.003, false)
}

/// Low-latency transcription for live streaming voice mode (reuses warm model, single-segment fast path).
pub fn transcribe_live(model_path: &Path, pcm: Vec<f32>, min_rms: f32) -> Result<String, String> {
    transcribe_inner(model_path, pcm, min_rms, true)
}

fn transcribe_inner(model_path: &Path, mut pcm: Vec<f32>, min_rms: f32, fast_live: bool) -> Result<String, String> {
    if peak_rms(&pcm) < min_rms {
        return Ok(String::new());
    }
    pcm.resize(pcm.len().max(20_000), 0.0); // unreliable on clips under ~1.25s

    let mut guard = WARM.lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut guard, model_path)?;
    let (_, context) = guard.as_ref().expect("just loaded");
    let mut state = context.create_state().map_err(|e| e.to_string())?;

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    let threads = thread::available_parallelism().map_or(4, |n| n.get().div_ceil(2).clamp(2, 6)) as i32;
    params.set_n_threads(threads);
    params.set_no_timestamps(true);
    params.set_no_context(true);
    params.set_single_segment(fast_live);
    params.set_suppress_nst(true);
    params.set_temperature_inc(0.0);
    params.set_print_progress(false);
    params.set_print_special(false);
    params.set_print_timestamps(false);
    state.full(params, &pcm).map_err(|e| e.to_string())?;

    let spoken = state.as_iter().filter(|part| part.no_speech_probability() < 0.6);
    let text = spoken
        .map(|part| part.to_str_lossy().map(String::from))
        .collect::<Result<String, _>>()
        .map_err(|e| e.to_string())?;
    Ok(text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_is_not_an_instruction() {
        // The model file does not exist, so this also proves that silence never reaches Whisper.
        assert_eq!(transcribe(Path::new("missing"), vec![0.0001; 16_000]), Ok(String::new()));
        assert_eq!(transcribe(Path::new("missing"), vec![]), Ok(String::new()));
        assert!(transcribe(Path::new("missing"), vec![0.5; 16_000]).is_err());
    }
}
