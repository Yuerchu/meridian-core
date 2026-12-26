//! Microphone capture via cpal.
//!
//! `cpal::Stream` is `!Send`, so it must never cross an await point or sit in
//! tauri state. The stream lives and dies on a dedicated OS thread; commands
//! hold only the control sender and the result receiver.
//!
//! Capture runs in two stages. Opening an input device costs anywhere from tens
//! to hundreds of milliseconds, and a user who clicks and immediately starts
//! talking loses however long that takes — "你是谁啊" came back as "谁啊". So the
//! device is opened early (on hover), discarding samples until the recording
//! actually starts, at which point collection begins with no device latency at
//! all.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::oneshot;

pub struct Captured {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
}

enum CaptureCmd {
    /// Begin keeping samples. Until this arrives the device runs and its audio
    /// is thrown away.
    Collect,
    /// Stop and hand back what was collected.
    Stop,
    /// Stop and discard.
    Cancel,
}

pub struct RecordingSession {
    ctrl: mpsc::Sender<CaptureCmd>,
    done: Option<oneshot::Receiver<Result<Captured, String>>>,
    collecting: Arc<AtomicBool>,
    /// Set when collection begins, not when the device opened — the duration
    /// check and the on-screen timer must both describe real audio.
    pub started_at: Instant,
}

impl RecordingSession {
    /// Open the input device without recording yet. Returns once the stream is
    /// confirmed running, so a permission or device error surfaces here rather
    /// than at release time.
    pub fn open() -> Result<Self, String> {
        let (ctrl_tx, ctrl_rx) = mpsc::channel::<CaptureCmd>();
        let (done_tx, done_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let collecting = Arc::new(AtomicBool::new(false));
        let collecting_thread = collecting.clone();

        std::thread::Builder::new()
            .name("voice-capture".into())
            .spawn(move || capture_thread(ctrl_rx, done_tx, ready_tx, collecting_thread))
            .map_err(|e| format!("Failed to spawn capture thread: {e}"))?;

        ready_rx
            .recv()
            .map_err(|_| "Capture thread died before starting".to_string())??;

        Ok(RecordingSession {
            ctrl: ctrl_tx,
            done: Some(done_rx),
            collecting,
            started_at: Instant::now(),
        })
    }

    /// Start keeping audio. The device is already running, so this is immediate.
    pub fn begin_collecting(&mut self) -> Result<(), String> {
        self.ctrl
            .send(CaptureCmd::Collect)
            .map_err(|_| "Capture thread is gone".to_string())?;
        self.started_at = Instant::now();
        Ok(())
    }

    /// Whether this session is still idling on hover rather than recording.
    pub fn is_idle(&self) -> bool {
        !self.collecting.load(Ordering::Relaxed)
    }

    /// Stop and retrieve the recording.
    pub async fn stop(mut self) -> Result<Captured, String> {
        self.ctrl
            .send(CaptureCmd::Stop)
            .map_err(|_| "Capture thread is gone".to_string())?;
        let done = self.done.take().expect("stop consumes the session");
        done.await
            .map_err(|_| "Capture thread dropped without a result".to_string())?
    }

    /// Stop and discard. Best-effort: if the thread is already gone there is
    /// nothing to clean up.
    pub fn cancel(self) {
        let _ = self.ctrl.send(CaptureCmd::Cancel);
    }
}

fn capture_thread(
    ctrl: mpsc::Receiver<CaptureCmd>,
    done: oneshot::Sender<Result<Captured, String>>,
    ready: mpsc::Sender<Result<(), String>>,
    collecting: Arc<AtomicBool>,
) {
    let collecting_cb = collecting.clone();
    let stream_setup = (|| {
        let host = cpal::default_host();
        let device = host.default_input_device().ok_or("No microphone found".to_string())?;
        let config = device
            .default_input_config()
            .map_err(|e| format!("Cannot read microphone config: {e}"))?;

        let sample_rate = config.sample_rate();
        let channels = config.channels() as usize;
        let (samples_tx, samples_rx) = mpsc::channel::<Vec<f32>>();

        let stream = device
            .build_input_stream(
                config.into(),
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    // Pre-roll: the device is warm but the user has not started
                    // recording, so this audio is deliberately dropped.
                    if !collecting_cb.load(Ordering::Relaxed) {
                        return;
                    }
                    // Mono for the recognizer: take the first channel only.
                    let mono: Vec<f32> = data.iter().step_by(channels).copied().collect();
                    let _ = samples_tx.send(mono);
                },
                |err| tracing::warn!("voice capture error: {err}"),
                None,
            )
            .map_err(|e| format!("Cannot open microphone: {e}"))?;
        stream.play().map_err(|e| format!("Cannot start recording: {e}"))?;

        Ok::<_, String>((stream, samples_rx, sample_rate))
    })();

    let (stream, samples_rx, sample_rate) = match stream_setup {
        Ok(parts) => {
            let _ = ready.send(Ok(()));
            parts
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };

    // Idle here while the device warms; the cpal callback discards audio until
    // `Collect` flips the flag.
    let outcome = loop {
        match ctrl.recv() {
            Ok(CaptureCmd::Collect) => collecting.store(true, Ordering::Relaxed),
            Ok(CaptureCmd::Stop) => break CaptureCmd::Stop,
            // A dead channel means the session was dropped without a decision:
            // treat it as a cancel so the device is released.
            Ok(CaptureCmd::Cancel) | Err(_) => break CaptureCmd::Cancel,
        }
    };

    collecting.store(false, Ordering::Relaxed);
    drop(stream); // closes the device and hangs up samples_tx

    if matches!(outcome, CaptureCmd::Stop) {
        let mut samples = Vec::new();
        while let Ok(chunk) = samples_rx.try_recv() {
            samples.extend_from_slice(&chunk);
        }
        let _ = done.send(Ok(Captured { samples, sample_rate }));
    }
}

// ============================================================================
// Live 16 kHz streaming capture for desktop Voice Assist (Silero VAD + ASR)
// ============================================================================

/// Target sample rate required by Silero VAD v5 and streaming Zipformer ASR.
pub const STREAMING_SAMPLE_RATE: u32 = super::vad::VAD_SAMPLE_RATE;
/// Frame size matching Silero VAD v5's 32 ms window at 16 kHz.
pub const STREAMING_FRAME_SAMPLES: usize = super::vad::SILERO_WINDOW_SIZE;

/// Stateful linear resampler converting arbitrary mono input sample rates
/// (e.g. 48 kHz or 44.1 kHz WASAPI) to 16 kHz mono frames in real time.
pub struct StreamingResampler {
    src_rate: u32,
    dst_rate: u32,
    step: f64,
    phase: f64,
    prev_sample: Option<f32>,
    out_buf: Vec<f32>,
}

impl StreamingResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let src = src_rate.max(1);
        let dst = dst_rate.max(1);
        Self {
            src_rate: src,
            dst_rate: dst,
            step: src as f64 / dst as f64,
            phase: 0.0,
            prev_sample: None,
            out_buf: Vec::with_capacity(STREAMING_FRAME_SAMPLES * 2),
        }
    }

    /// Push mono input samples at `src_rate` and invoke `on_frame` for every
    /// complete `frame_size`-sample chunk at `dst_rate`.
    pub fn push_mono(&mut self, input: &[f32], frame_size: usize, mut on_frame: impl FnMut(&[f32])) {
        if input.is_empty() {
            return;
        }
        if self.src_rate == self.dst_rate {
            self.out_buf.extend_from_slice(input);
        } else {
            // Build a continuous virtual index space where index -1 is `prev_sample`
            // and 0..input.len() is `input`.
            let len = input.len();
            let first = self.prev_sample.unwrap_or(input[0]);
            while self.phase < len as f64 {
                let idx = self.phase.floor() as isize;
                let frac = (self.phase - idx as f64) as f32;
                let s0 = if idx < 0 { first } else { input[idx as usize] };
                let s1 = if idx + 1 < len as isize {
                    input[(idx + 1).max(0) as usize]
                } else {
                    input[len - 1]
                };
                self.out_buf.push(s0 + (s1 - s0) * frac);
                self.phase += self.step;
            }
            self.phase -= len as f64;
            self.prev_sample = Some(input[len - 1]);
        }

        let chunk = frame_size.max(1);
        while self.out_buf.len() >= chunk {
            let frame: Vec<f32> = self.out_buf.drain(..chunk).collect();
            on_frame(&frame);
        }
    }
}

/// Live microphone capture session that streams 16 kHz mono 512-sample `f32`
/// frames directly into a caller-supplied sink (e.g. `StreamingVoiceSession`).
pub struct StreamingCaptureSession {
    stop_tx: Option<mpsc::Sender<()>>,
    running: Arc<AtomicBool>,
}

/// Callback invoked for each 16 kHz mono audio frame.
pub type AudioFrameSink = Box<dyn FnMut(&[f32]) + Send + 'static>;

impl StreamingCaptureSession {
    /// Open the default input device and begin streaming 16 kHz mono 32 ms
    /// frames into `on_frame`. Returns once the audio stream is confirmed active.
    pub fn start(mut on_frame: AudioFrameSink) -> Result<Self, String> {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let running = Arc::new(AtomicBool::new(true));
        let running_thread = running.clone();

        std::thread::Builder::new()
            .name("voice-stream-capture".into())
            .spawn(move || {
                let setup = (|| {
                    let host = cpal::default_host();
                    let device = host.default_input_device().ok_or("No microphone found".to_string())?;
                    let config = device
                        .default_input_config()
                        .map_err(|e| format!("Cannot read microphone config: {e}"))?;

                    let sample_rate = config.sample_rate();
                    let channels = (config.channels() as usize).max(1);
                    let mut resampler = StreamingResampler::new(sample_rate, STREAMING_SAMPLE_RATE);
                    let running_cb = running_thread.clone();

                    let stream = device
                        .build_input_stream(
                            config.into(),
                            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                                if !running_cb.load(Ordering::Relaxed) {
                                    return;
                                }
                                let mono: Vec<f32> = if channels == 1 {
                                    data.to_vec()
                                } else {
                                    data.chunks_exact(channels)
                                        .map(|frame| frame.iter().copied().sum::<f32>() / channels as f32)
                                        .collect()
                                };
                                resampler.push_mono(&mono, STREAMING_FRAME_SAMPLES, |frame| {
                                    on_frame(frame);
                                });
                            },
                            |err| tracing::warn!("streaming voice capture error: {err}"),
                            None,
                        )
                        .map_err(|e| format!("Cannot open microphone: {e}"))?;
                    stream
                        .play()
                        .map_err(|e| format!("Cannot start streaming recording: {e}"))?;
                    Ok::<_, String>(stream)
                })();

                let stream = match setup {
                    Ok(s) => {
                        let _ = ready_tx.send(Ok(()));
                        s
                    }
                    Err(e) => {
                        running_thread.store(false, Ordering::Relaxed);
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                let _ = stop_rx.recv();
                running_thread.store(false, Ordering::Relaxed);
                drop(stream);
            })
            .map_err(|e| format!("Failed to spawn streaming capture thread: {e}"))?;

        ready_rx
            .recv()
            .map_err(|_| "Streaming capture thread died before starting".to_string())??;

        Ok(Self {
            stop_tx: Some(stop_tx),
            running,
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn stop(mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for StreamingCaptureSession {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_48khz_to_16khz_decimates_accurately() {
        let mut resampler = StreamingResampler::new(48_000, 16_000);
        // 4800 samples at 48 kHz = 100 ms = 1600 samples at 16 kHz -> 3 full 512-sample frames.
        let input: Vec<f32> = (0..4800).map(|i| (i as f32 / 4800.0).sin()).collect();
        let mut frames = Vec::new();
        resampler.push_mono(&input, STREAMING_FRAME_SAMPLES, |frame| {
            frames.push(frame.to_vec());
        });
        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|f| f.len() == STREAMING_FRAME_SAMPLES));
        // Sample 0 matches input[0], sample 1 matches input[3].
        assert!((frames[0][0] - input[0]).abs() < 1e-5);
        assert!((frames[0][1] - input[3]).abs() < 1e-5);
    }

    #[test]
    fn resampler_passthrough_at_16khz_preserves_exact_samples() {
        let mut resampler = StreamingResampler::new(16_000, 16_000);
        let input: Vec<f32> = (0..1024).map(|i| i as f32 * 0.001).collect();
        let mut total = Vec::new();
        resampler.push_mono(&input, STREAMING_FRAME_SAMPLES, |frame| {
            total.extend_from_slice(frame);
        });
        assert_eq!(total, input);
    }
}
