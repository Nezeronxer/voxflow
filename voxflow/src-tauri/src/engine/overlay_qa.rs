//! Native test adapter. Only the capture source and the clock are simulated.
//! All VAD, recognition, draft filtering, formatting and deliveries are real.
use super::*;
pub use super::{emit_final_preview, live_partial_payload, show_before_insert};
pub use crate::inject::{dry_log, inject_keep_clipboard};
use anyhow::{ensure, Result};

/// Only touch the operating system clipboard on a disposable GitHub runner.
pub fn ci_clipboard(text: &str) -> Result<String> {
    ensure!(std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted"));
    inject::clipboard_set_retry(text)?;
    Ok(arboard::Clipboard::new()?.get_text()?)
}

pub fn replay(
    app: &AppHandle,
    seq: u64,
    mut on_change: impl FnMut(&str, usize) -> Result<()>,
) -> Result<String> {
    use crate::{gigaam, vad};
    let dir = std::path::PathBuf::from(std::env::var("VOXFLOW_QA_MODELS")?);
    let model = gigaam::GigaAm::load(&dir, 2)?;
    let detector = vad::SileroVad::load(&dir.join("silero_vad.onnx"))?;
    let samples = crate::read_wav_mono_16k("tests/synthetic-ru.wav");
    let vad = Arc::new(Mutex::new(Some(detector)));
    let buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
    let committed_field = Arc::new(Mutex::new(String::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let model_slot = Arc::new(Mutex::new(Some(model)));
    let args = LocalLoopArgs {
        buffer: buffer.clone(),
        rate: 16000,
        app: app.clone(),
        engine: model_slot.clone(),
        vad: vad.clone(),
        inject_lock: Default::default(),
        gate: PreviewGate {
            queue: Default::default(),
            cancelled: Default::default(),
            gen: seq,
        },
        stop: stop.clone(),
        abort: Default::default(),
        injected: Default::default(),
        committed_field: committed_field.clone(),
        // Never consult the current user's focused application.
        start_fp: crate::app_context::AppContext {
            exe: "overlay_qa".into(),
            title: String::new(),
            window_id: String::new(),
            category: "neutral".into(),
            field_role: String::new(),
            field_subrole: String::new(),
            field_id: String::new(),
            field_text: String::new(),
            selected_text: String::new(),
        }
        .target_fingerprint(),
        stream_mode: "never".into(),
        seq,
        tuning: LocalLoopTuning::GIGAAM,
        settings: Settings::default(),
        dict: Vec::new(),
        snippets: Vec::new(),
        corrections: Vec::new(),
    };
    let mut previous = String::new();
    let mut position = 0;
    let mut result = Ok(());
    // Step through source audio independently of inference speed on each CPU.
    // Wait for the DOM to reflect each accepted word before feeding more audio.
    local_partial_loop(args, |_| {
        let next = committed_field.lock().clone();
        if previous != next {
            result = on_change(&next, position / 16);
            previous = next;
        }
        if result.is_err() || position == samples.len() {
            stop.store(true, Ordering::Release);
            return;
        }
        let end = (position + LocalLoopTuning::GIGAAM.tick_ms as usize * 16).min(samples.len());
        buffer
            .lock()
            .unwrap()
            .extend_from_slice(&samples[position..end]);
        position = end;
    });
    result?;
    let mut model = model_slot.lock().take().unwrap();
    let trimmed = audio::trim_silence(&preview_audio(&samples), 16000);
    let compact = compact_speech_for_final_asr(&vad, &trimmed);
    ensure!(!compact.is_empty(), "VAD lost the utterance");
    local_transcribe_long(&vad, &compact, &mut |seg| model.transcribe(seg))
}
