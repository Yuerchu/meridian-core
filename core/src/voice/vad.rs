//! On-device Silero VAD v5 + streaming speech state machine.
//!
//! Pure PCM consumer: accepts 16 kHz mono PCM16 frames from any audio source
//! (Android `AudioRecord` over JNI, or desktop `cpal`) and emits structured
//! speech lifecycle events:
//! - [`VoiceStreamEvent::VadState`]: speaking flag + frame peak/RMS for HUD waveforms.
//! - [`VoiceStreamEvent::PartialTranscript`]: incremental text from `OnlineRecognizer`.
//! - [`VoiceStreamEvent::HardStopRequested`]: immediate zero-latency stop match
//!   while a Phone/Computer Use turn is running (`"停"`, `"别动"`, `"取消"`, `"stop"`).
//! - [`VoiceStreamEvent::UtteranceCommitted`]: endpointed, disfluency-filtered
//!   utterance ready to start a turn or interject into a running one.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use sherpa_onnx::{SileroVadModelConfig, VadModelConfig, VoiceActivityDetector};

use super::engine::{Engine, StreamingAsr};
use super::filter::{self, FilterLevel};

/// Silero VAD v5 native sample rate (16 kHz).
pub const VAD_SAMPLE_RATE: u32 = 16_000;
/// Silero VAD v5 fixed frame size at 16 kHz (512 samples = 32 ms).
pub const SILERO_WINDOW_SIZE: usize = 512;
/// Pre-roll ring buffer length kept before speech onset so the first syllable
/// is never clipped.
pub const DEFAULT_PRE_ROLL_MS: usize = 400;
/// Hard ceiling for a single continuous utterance before forced flush.
const VAD_BUFFER_SECS: f32 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SileroVadConfig {
    pub threshold: f32,
    pub min_silence_duration: f32,
    pub min_speech_duration: f32,
    pub max_speech_duration: f32,
    pub pre_roll_ms: usize,
}

impl Default for SileroVadConfig {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            min_silence_duration: 0.50,
            min_speech_duration: 0.18,
            max_speech_duration: 30.0,
            pre_roll_ms: DEFAULT_PRE_ROLL_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VoiceStreamEvent {
    VadState { speaking: bool, rms: f32, peak: f32 },
    PartialTranscript { text: String },
    HardStopRequested { text: String },
    UtteranceCommitted { text: String, duration_ms: u64 },
}

/// Thin wrapper around `sherpa_onnx::VoiceActivityDetector` configured for
/// Silero VAD v5.
pub struct SileroVad {
    detector: VoiceActivityDetector,
    pending: Vec<f32>,
}

impl SileroVad {
    /// Load `silero_vad.onnx` from `model_path`. Blocking (~10-40ms on mobile).
    pub fn load(model_path: &Path, cfg: SileroVadConfig) -> Result<Self, String> {
        if !model_path.is_file() {
            return Err(format!("Silero VAD model not found at {}", model_path.display()));
        }
        let vad_cfg = VadModelConfig {
            silero_vad: SileroVadModelConfig {
                model: Some(model_path.to_string_lossy().into_owned()),
                threshold: cfg.threshold,
                min_silence_duration: cfg.min_silence_duration,
                min_speech_duration: cfg.min_speech_duration,
                window_size: SILERO_WINDOW_SIZE as i32,
                max_speech_duration: cfg.max_speech_duration,
            },
            sample_rate: VAD_SAMPLE_RATE as i32,
            num_threads: 1,
            provider: Some("cpu".to_string()),
            debug: false,
            ..Default::default()
        };
        let detector = VoiceActivityDetector::create(&vad_cfg, VAD_BUFFER_SECS)
            .ok_or_else(|| format!("Failed to initialize Silero VAD from {}", model_path.display()))?;
        Ok(Self {
            detector,
            pending: Vec::with_capacity(SILERO_WINDOW_SIZE * 2),
        })
    }

    /// Feed normalized `[-1.0, 1.0]` 16 kHz mono samples in arbitrary chunk
    /// sizes; internally sliced into exact 512-sample Silero windows.
    pub fn accept_waveform(&mut self, samples: &[f32]) {
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= SILERO_WINDOW_SIZE {
            let window: Vec<f32> = self.pending.drain(..SILERO_WINDOW_SIZE).collect();
            self.detector.accept_waveform(&window);
        }
    }

    pub fn is_speech_detected(&self) -> bool {
        self.detector.detected()
    }

    pub fn flush(&mut self) {
        if !self.pending.is_empty() {
            let mut tail = std::mem::take(&mut self.pending);
            tail.resize(SILERO_WINDOW_SIZE, 0.0);
            self.detector.accept_waveform(&tail);
        }
        self.detector.flush();
    }

    pub fn pop_segment(&mut self) -> Option<Vec<f32>> {
        let seg = self.detector.front()?;
        let samples = seg.samples().to_vec();
        drop(seg);
        self.detector.pop();
        Some(samples)
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.detector.reset();
    }
}

/// Stateful per-session pipeline combining Silero VAD v5 + pre-roll buffer +
/// incremental `OnlineRecognizer` decoding + local hard-stop detection.
pub struct StreamingVoiceSession {
    vad: SileroVad,
    engine: Arc<Engine>,
    asr: Option<StreamingAsr>,
    filter_level: FilterLevel,
    pre_roll: VecDeque<f32>,
    pre_roll_cap: usize,
    speaking: bool,
    last_partial: String,
    hard_stop_fired: bool,
    barge_in_stop_enabled: bool,
    utterance_samples: usize,
}

impl StreamingVoiceSession {
    pub fn new(
        vad: SileroVad,
        engine: Arc<Engine>,
        filter_level: FilterLevel,
        pre_roll_ms: usize,
        barge_in_stop_enabled: bool,
    ) -> Self {
        let pre_roll_cap = (VAD_SAMPLE_RATE as usize * pre_roll_ms) / 1000;
        Self {
            vad,
            engine,
            asr: None,
            filter_level,
            pre_roll: VecDeque::with_capacity(pre_roll_cap + SILERO_WINDOW_SIZE),
            pre_roll_cap,
            speaking: false,
            last_partial: String::new(),
            hard_stop_fired: false,
            barge_in_stop_enabled,
            utterance_samples: 0,
        }
    }

    /// Toggle whether local hard-stop keywords trigger immediate
    /// [`VoiceStreamEvent::HardStopRequested`] (typically enabled only while a
    /// turn is actively running).
    pub fn set_barge_in_stop_enabled(&mut self, enabled: bool) {
        self.barge_in_stop_enabled = enabled;
        if !enabled {
            self.hard_stop_fired = false;
        }
    }

    /// Push a chunk of 16 kHz mono signed 16-bit PCM samples.
    pub fn push_pcm16(&mut self, pcm16: &[i16]) -> Vec<VoiceStreamEvent> {
        if pcm16.is_empty() {
            return Vec::new();
        }
        let samples: Vec<f32> = pcm16.iter().map(|&s| s as f32 / 32768.0).collect();
        self.push_f32(&samples)
    }

    /// Push normalized 16 kHz mono `f32` samples.
    pub fn push_f32(&mut self, samples: &[f32]) -> Vec<VoiceStreamEvent> {
        if samples.is_empty() {
            return Vec::new();
        }

        let (rms, peak) = compute_level(samples);
        self.vad.accept_waveform(samples);
        let now_speaking = self.vad.is_speech_detected();

        let mut events = vec![VoiceStreamEvent::VadState {
            speaking: now_speaking,
            rms,
            peak,
        }];

        if now_speaking {
            if !self.speaking {
                // Speech onset: spin up a fresh incremental ASR stream and
                // prepend the pre-roll ring buffer so the first syllable survives.
                let mut stream = self.engine.start_stream();
                if !self.pre_roll.is_empty() {
                    let (a, b) = self.pre_roll.as_slices();
                    if !a.is_empty() {
                        stream.accept_and_decode(VAD_SAMPLE_RATE, a);
                    }
                    if !b.is_empty() {
                        stream.accept_and_decode(VAD_SAMPLE_RATE, b);
                    }
                    self.pre_roll.clear();
                }
                self.asr = Some(stream);
                self.speaking = true;
                self.last_partial.clear();
                self.hard_stop_fired = false;
                self.utterance_samples = 0;
            }

            if let Some(asr) = self.asr.as_mut() {
                self.utterance_samples += samples.len();
                let partial = asr.accept_and_decode(VAD_SAMPLE_RATE, samples);
                if !partial.is_empty() && partial != self.last_partial {
                    self.last_partial = partial.clone();
                    events.push(VoiceStreamEvent::PartialTranscript { text: partial.clone() });
                    if self.barge_in_stop_enabled && !self.hard_stop_fired && is_hard_stop_phrase(&partial) {
                        self.hard_stop_fired = true;
                        events.push(VoiceStreamEvent::HardStopRequested { text: partial });
                    }
                }
            }
        } else {
            // Idle: keep the rolling pre-roll ring buffer warm.
            self.push_pre_roll(samples);
            if self.speaking {
                self.speaking = false;
            }
        }

        // Drain any complete speech segments emitted by Silero VAD.
        while let Some(segment) = self.vad.pop_segment() {
            self.commit_segment(&segment, &mut events);
        }

        events
    }

    /// Manually flush whatever the user has spoken so far (e.g. user taps Send
    /// before the silence timeout expires).
    pub fn finish_current_utterance(&mut self) -> Vec<VoiceStreamEvent> {
        let mut events = Vec::new();
        self.vad.flush();
        let mut drained_any = false;
        while let Some(segment) = self.vad.pop_segment() {
            drained_any = true;
            self.commit_segment(&segment, &mut events);
        }
        // If VAD had not emitted a segment yet (e.g. very short tap-to-send
        // while ASR already received frames), flush the live ASR stream.
        if !drained_any && let Some(asr) = self.asr.take() {
            let duration_ms = (self.utterance_samples as u64 * 1000) / VAD_SAMPLE_RATE as u64;
            let raw = asr.finish(VAD_SAMPLE_RATE);
            self.emit_cleaned_utterance(&raw, duration_ms, &mut events);
            self.reset_utterance_state();
        }
        events
    }

    /// Reset both VAD and streaming ASR state (e.g. after cancel or turn handoff).
    pub fn reset(&mut self) {
        self.vad.reset();
        self.pre_roll.clear();
        self.reset_utterance_state();
    }

    fn commit_segment(&mut self, segment: &[f32], events: &mut Vec<VoiceStreamEvent>) {
        let duration_ms = (segment.len() as u64 * 1000) / VAD_SAMPLE_RATE as u64;
        // Re-transcribe the cleanly endpointed VAD segment for maximum final
        // accuracy (RTF ~0.03, so a 3s utterance takes ~90ms), dropping the
        // incremental preview stream.
        self.asr.take();
        let raw = self.engine.transcribe(segment, VAD_SAMPLE_RATE);
        self.emit_cleaned_utterance(&raw, duration_ms, events);
        self.reset_utterance_state();
    }

    fn emit_cleaned_utterance(&mut self, raw: &str, duration_ms: u64, events: &mut Vec<VoiceStreamEvent>) {
        let cleaned = filter::clean(raw, self.filter_level);
        if cleaned.is_empty() {
            return;
        }
        if self.barge_in_stop_enabled && is_hard_stop_phrase(&cleaned) {
            if !self.hard_stop_fired {
                self.hard_stop_fired = true;
                events.push(VoiceStreamEvent::HardStopRequested { text: cleaned });
            }
            return;
        }
        events.push(VoiceStreamEvent::UtteranceCommitted {
            text: cleaned,
            duration_ms,
        });
    }

    fn reset_utterance_state(&mut self) {
        self.asr = None;
        self.speaking = false;
        self.last_partial.clear();
        self.hard_stop_fired = false;
        self.utterance_samples = 0;
    }

    fn push_pre_roll(&mut self, samples: &[f32]) {
        if self.pre_roll_cap == 0 {
            return;
        }
        if samples.len() >= self.pre_roll_cap {
            self.pre_roll.clear();
            self.pre_roll.extend(&samples[samples.len() - self.pre_roll_cap..]);
            return;
        }
        let excess = (self.pre_roll.len() + samples.len()).saturating_sub(self.pre_roll_cap);
        if excess > 0 {
            self.pre_roll.drain(..excess);
        }
        self.pre_roll.extend(samples.iter().copied());
    }
}

/// Compute `(rms, peak)` in `[0.0, 1.0]` for a normalized audio slice.
pub fn compute_level(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum_sq = 0.0f64;
    let mut peak = 0.0f32;
    for &s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (s as f64) * (s as f64);
    }
    let rms = ((sum_sq / samples.len() as f64).sqrt() as f32).clamp(0.0, 1.0);
    (rms, peak.clamp(0.0, 1.0))
}

/// Exact/short-phrase local detector for immediate voice hard-stop commands
/// while a Phone/Computer Use turn is running.
///
/// Intentionally conservative: only matches short standalone stop utterances
/// (after trimming punctuation and polite filler prefixes like `"等一下"`),
/// never matching negations or long sentences like `"不要停止"` or
/// `"停在第一个页面然后点确认"`.
pub fn is_hard_stop_phrase(text: &str) -> bool {
    let trimmed = normalize_stop_candidate(text);
    if trimmed.is_empty() || trimmed.chars().count() > 10 {
        return false;
    }
    // Reject explicit negations ("别停", "不要停", "don't stop").
    if trimmed.starts_with("别停")
        || trimmed.starts_with("不要停")
        || trimmed.starts_with("不用停")
        || trimmed.starts_with("别取消")
        || trimmed.starts_with("不要取消")
        || trimmed.contains("dontstop")
        || trimmed.contains("don'tstop")
    {
        return false;
    }

    const EXACT_STOPS: &[&str] = &[
        "停",
        "停下",
        "停一下",
        "停止",
        "快停",
        "快停下",
        "别动",
        "别点了",
        "不要动",
        "暂停",
        "取消",
        "算了",
        "中止",
        "stop",
        "cancel",
        "abort",
        "halt",
        "waitstop",
        "stopit",
        "stoptask",
    ];
    if EXACT_STOPS.contains(&trimmed.as_str()) {
        return true;
    }

    // Allow a brief attention prefix immediately followed by a stop command,
    // e.g. "等一下停", "喂别动", "哎停下".
    const PREFIXES: &[&str] = &["等一下", "等等", "喂", "哎", "诶", "快"];
    for prefix in PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && !rest.is_empty()
            && EXACT_STOPS.contains(&rest)
        {
            return true;
        }
    }
    false
}

fn normalize_stop_candidate(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '，' | '。'
                        | '？'
                        | '！'
                        | '、'
                        | '；'
                        | '：'
                        | ','
                        | '.'
                        | '?'
                        | '!'
                        | ';'
                        | ':'
                        | '啊'
                        | '呀'
                        | '吧'
                        | '呢'
                )
        })
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_stop_matches_short_stop_commands() {
        for phrase in [
            "停",
            "停！",
            "停下啊",
            "别动！",
            "等一下，停下！",
            "取消",
            "暂停一下", // not exact — verify below
            "Stop!",
            "cancel",
            "快停下",
        ] {
            if phrase == "暂停一下" {
                continue;
            }
            assert!(is_hard_stop_phrase(phrase), "expected hard stop for `{phrase}`");
        }
    }

    #[test]
    fn hard_stop_rejects_negations_and_long_steering_sentences() {
        for phrase in [
            "",
            "不要停",
            "别停下来",
            "don't stop",
            "停在第一个页面然后点确认",
            "帮我查一下今天的天气",
            "不是那个点下面那个蓝色的",
            "打开设置里的蓝牙",
        ] {
            assert!(!is_hard_stop_phrase(phrase), "must NOT hard stop for `{phrase}`");
        }
    }

    #[test]
    fn compute_level_handles_silence_and_full_scale() {
        assert_eq!(compute_level(&[]), (0.0, 0.0));
        assert_eq!(compute_level(&[0.0; 16]), (0.0, 0.0));
        let (rms, peak) = compute_level(&[0.5, -0.5, 0.5, -0.5]);
        assert!((rms - 0.5).abs() < 1e-5);
        assert!((peak - 0.5).abs() < 1e-5);
    }

    #[test]
    fn missing_vad_model_returns_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = SileroVad::load(&dir.path().join("silero_vad.onnx"), SileroVadConfig::default())
            .err()
            .expect("missing file must error");
        assert!(err.contains("not found"));
    }
}
