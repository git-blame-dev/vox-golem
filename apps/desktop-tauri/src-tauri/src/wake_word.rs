use crate::livekit_wakeword::{WakeWordModel, CHUNK};
use crate::wake_diagnostics::{
    InferenceDiagnostics, WakeDiagnosticMarker, WakeDiagnosticPhase, WakeDiagnostics,
    WakeDiagnosticsSnapshot,
};
use std::hash::{Hash, Hasher};

use std::path::Path;
use std::time::Instant;

// Whole model steps under the existing three-second WAV limit.
pub(crate) const CLIP_SAMPLES: usize = 37 * CHUNK;
const PEAK_STEPS: usize = 6;

const DETECTOR_SAMPLE_RATE_HZ: u64 = 16_000;
const DETECTOR_INPUT_SAMPLE_RATE_HZ: u32 = 16_000;
pub struct WakeWordRuntime {
    inner: BufferedWakeWordRuntime<LiveKitDetector<Box<dyn WakeWordScorer + Send>>>,
    model_revision: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WakeWordDetection {
    pub detected_at_ms: u64,
    // Samples in the capture frame after the exact model decision boundary.
    pub trailing_samples: usize,
    pub confidence: f32,
}

impl WakeWordRuntime {
    pub fn new(wake_word_model_path: &Path, detection_threshold: f32) -> Result<Self, String> {
        let model_bytes = std::fs::read(wake_word_model_path)
            .map_err(|error| format!("failed to load wake word model: {error}"))?;
        Self::from_bytes(&model_bytes, wake_word_model_path, detection_threshold)
    }

    pub(crate) fn from_bytes(
        model_bytes: &[u8],
        path: &Path,
        detection_threshold: f32,
    ) -> Result<Self, String> {
        let model_revision = model_revision(model_bytes);
        let model = WakeWordModel::new(model_bytes)
            .map_err(|e| format!("failed to load wake word model: {e}"))?;
        Ok(Self {
            inner: BufferedWakeWordRuntime::new(LiveKitDetector::new(
                Box::new(model) as Box<dyn WakeWordScorer + Send>,
                CHUNK,
                detection_threshold,
            ))
            .with_diagnostics(WakeDiagnostics::new(
                &path.to_string_lossy(),
                detection_threshold,
                DETECTOR_INPUT_SAMPLE_RATE_HZ,
                CHUNK,
                CHUNK,
            )),
            model_revision,
        })
    }

    pub fn model_revision(&self) -> &str {
        &self.model_revision
    }

    pub fn process_sleeping_frame(
        &mut self,
        frame: &[f32],
    ) -> Result<Option<WakeWordDetection>, String> {
        self.inner.process_sleeping_frame(frame)
    }

    pub fn observe_peak(&mut self, frame: &[f32]) -> Option<f32> {
        self.inner.observe_peak(frame)
    }

    pub fn reset(&mut self) {
        self.inner.reset();
    }

    pub fn latest_confidence(&self) -> Option<f32> {
        self.inner.detector.latest_confidence()
    }

    pub fn set_diagnostics_enabled(&mut self, enabled: bool) {
        let at_ms = self.inner.diagnostics.now_ms();
        self.inner.diagnostics.set_enabled(enabled, at_ms);
        self.inner.detector.set_diagnostics_enabled(enabled);
    }

    pub fn diagnostics_snapshot(&self) -> WakeDiagnosticsSnapshot {
        let at_ms = self.inner.diagnostics.now_ms();
        self.inner
            .diagnostics
            .snapshot(self.inner.warmup_remaining_samples(), at_ms)
    }

    pub fn mark_diagnostics(&mut self, marker: WakeDiagnosticMarker) -> WakeDiagnosticsSnapshot {
        let warmup = self.inner.warmup_remaining_samples();
        let at_ms = self.inner.diagnostics.now_ms();
        let mut snapshot = self.inner.diagnostics.mark(marker, at_ms);
        snapshot.warmup_remaining_samples = warmup;
        snapshot
    }

    pub fn record_diagnostics_phase(&mut self, phase: WakeDiagnosticPhase) {
        let at_ms = self.inner.diagnostics.now_ms();
        self.inner.diagnostics.record_phase(phase, at_ms);
    }

    #[cfg(test)]
    pub(crate) fn new_failing_for_test() -> Self {
        Self {
            inner: BufferedWakeWordRuntime::new(LiveKitDetector::new(
                Box::new(AlwaysFailScorer),
                4,
                0.5,
            )),
            model_revision: model_revision(b"synthetic failing model"),
        }
    }
}

fn model_revision(bytes: &[u8]) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

trait WakeWordDetector {
    fn samples_per_frame(&self) -> usize;
    fn process_samples(&mut self, samples: &[f32]) -> Result<Option<f32>, String>;
    fn reset(&mut self);
    fn set_diagnostics_enabled(&mut self, _enabled: bool) {}
    fn take_inference_diagnostics(
        &mut self,
        _sample_position: u64,
    ) -> Option<InferenceDiagnostics> {
        None
    }
    fn warmup_remaining_samples(&self) -> usize {
        0
    }
    fn latest_score(&self) -> Option<f32> {
        None
    }
}

struct BufferedWakeWordRuntime<D> {
    detector: D,
    pending_samples: Vec<f32>,
    processed_samples: u64,
    peak: Option<(f32, usize)>,
    diagnostics: WakeDiagnostics,
}

impl<D: WakeWordDetector> BufferedWakeWordRuntime<D> {
    fn new(detector: D) -> Self {
        Self {
            detector,
            pending_samples: Vec::new(),
            processed_samples: 0,
            peak: None,
            diagnostics: WakeDiagnostics::new("unknown", 0.0, 16_000, 0, 0),
        }
    }

    fn with_diagnostics(mut self, diagnostics: WakeDiagnostics) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    fn warmup_remaining_samples(&self) -> usize {
        self.detector
            .warmup_remaining_samples()
            .saturating_sub(self.pending_samples.len())
    }

    fn process_sleeping_frame(
        &mut self,
        frame: &[f32],
    ) -> Result<Option<WakeWordDetection>, String> {
        if self.peak.is_some() {
            self.reset();
        }
        self.pending_samples.extend_from_slice(frame);

        let samples_per_frame = self.detector.samples_per_frame();
        let mut consumed_samples = 0;

        while self.pending_samples.len().saturating_sub(consumed_samples) >= samples_per_frame {
            let frame_end = consumed_samples.saturating_add(samples_per_frame);
            let detection_score = match self
                .detector
                .process_samples(&self.pending_samples[consumed_samples..frame_end])
            {
                Ok(detection_score) => detection_score,
                Err(error) => {
                    self.pending_samples.drain(..frame_end);
                    self.diagnostics
                        .record_reset(self.diagnostics.now_ms(), "inference_error");
                    self.detector.reset();
                    return Err(error);
                }
            };

            self.processed_samples = self
                .processed_samples
                .saturating_add(samples_per_frame as u64);
            if let Some(metrics) = self
                .detector
                .take_inference_diagnostics(self.processed_samples)
            {
                if let Some(score) = self.detector.latest_score() {
                    let at_ms = self.diagnostics.now_ms();
                    self.diagnostics.record_score(at_ms, score, metrics);
                }
            }
            consumed_samples = frame_end;

            if let Some(confidence) = detection_score {
                // Admit immediately, retaining the recurrent state and the unused
                // part of this capture frame solely for the bounded peak measurement.
                self.pending_samples.drain(..frame_end);
                self.peak = Some((confidence, PEAK_STEPS));
                return Ok(Some(WakeWordDetection {
                    trailing_samples: self.pending_samples.len(),
                    detected_at_ms: samples_to_ms(self.processed_samples),
                    confidence,
                }));
            }
        }

        if consumed_samples > 0 {
            self.pending_samples.drain(..consumed_samples);
        }

        Ok(None)
    }

    // No admission, VAD, or audio persistence here. A failed measurement
    // discards only the peak, never the already accepted voice turn.
    fn observe_peak(&mut self, frame: &[f32]) -> Option<f32> {
        let (mut peak, mut remaining) = self.peak?;
        let step = self.detector.samples_per_frame();
        let needed = (remaining * step).saturating_sub(self.pending_samples.len());
        self.pending_samples
            .extend_from_slice(&frame[..frame.len().min(needed)]);
        let mut used = 0;
        while self.pending_samples.len() - used >= step {
            let result = self
                .detector
                .process_samples(&self.pending_samples[used..used + step]);
            let Some(score) = result.ok().and_then(|_| self.detector.latest_score()) else {
                self.finish("peak_error");
                return None;
            };
            peak = peak.max(score);
            used += step;
            remaining -= 1;
            if remaining == 0 {
                self.finish("detection");
                return Some(peak);
            }
        }
        self.pending_samples.drain(..used);
        self.peak = Some((peak, remaining));
        None
    }

    fn reset(&mut self) {
        self.finish("manual");
    }

    fn finish(&mut self, reason: &'static str) {
        self.peak = None;
        self.pending_samples.clear();
        self.diagnostics
            .record_reset(self.diagnostics.now_ms(), reason);
        self.detector.reset();
    }
}

trait WakeWordScorer: Send {
    fn score(&mut self, samples: &[f32]) -> Result<f32, String>;
    fn reset(&mut self);
}
impl WakeWordScorer for Box<dyn WakeWordScorer + Send> {
    fn score(&mut self, samples: &[f32]) -> Result<f32, String> {
        self.as_mut().score(samples)
    }
    fn reset(&mut self) {
        self.as_mut().reset();
    }
}
impl WakeWordScorer for WakeWordModel {
    fn score(&mut self, samples: &[f32]) -> Result<f32, String> {
        self.predict(samples)
            .map_err(|e| format!("wake word prediction failed: {e}"))
    }
    fn reset(&mut self) {
        WakeWordModel::reset(self);
    }
}
#[cfg(test)]
struct AlwaysFailScorer;
#[cfg(test)]
impl WakeWordScorer for AlwaysFailScorer {
    fn score(&mut self, _: &[f32]) -> Result<f32, String> {
        Err("synthetic wake word scorer failure".into())
    }
    fn reset(&mut self) {}
}
struct LiveKitDetector<S> {
    scorer: S,
    samples_per_frame: usize,
    detection_threshold: f32,
    latest_confidence: Option<f32>,
    diagnostics_enabled: bool,
    last_inference_ms: Option<f64>,
    last_signal_metrics: Option<(Option<f32>, f32, f32)>,
}

impl<S: WakeWordScorer> LiveKitDetector<S> {
    fn new(scorer: S, samples_per_frame: usize, detection_threshold: f32) -> Self {
        Self {
            scorer,
            samples_per_frame,
            detection_threshold,
            latest_confidence: None,
            diagnostics_enabled: false,
            last_inference_ms: None,
            last_signal_metrics: None,
        }
    }

    fn latest_confidence(&self) -> Option<f32> {
        self.latest_confidence
    }
}

impl<S: WakeWordScorer> WakeWordDetector for LiveKitDetector<S> {
    fn samples_per_frame(&self) -> usize {
        self.samples_per_frame
    }

    fn process_samples(&mut self, samples: &[f32]) -> Result<Option<f32>, String> {
        self.last_inference_ms = None;
        self.last_signal_metrics = None;
        let signal_metrics = self
            .diagnostics_enabled
            .then(|| super::wake_diagnostics::signal_metrics(samples));
        let diagnostics_started = self.diagnostics_enabled.then(Instant::now);
        let score = self.scorer.score(samples)?;
        if let Some(started) = diagnostics_started {
            self.last_inference_ms = Some(started.elapsed().as_secs_f64() * 1_000.0);
            self.last_signal_metrics = signal_metrics;
        }
        if !score.is_finite() || !(0.0..=1.0).contains(&score) {
            self.reset();
            return Err(String::from(
                "wake word classifier returned invalid confidence",
            ));
        }
        self.latest_confidence = Some(score);
        Ok((score >= self.detection_threshold).then_some(score))
    }
    fn reset(&mut self) {
        self.scorer.reset();
        self.latest_confidence = None;
        self.last_inference_ms = None;
        self.last_signal_metrics = None;
    }

    fn set_diagnostics_enabled(&mut self, enabled: bool) {
        self.diagnostics_enabled = enabled;
        if !enabled {
            self.last_inference_ms = None;
            self.last_signal_metrics = None;
        }
    }

    fn take_inference_diagnostics(&mut self, sample_position: u64) -> Option<InferenceDiagnostics> {
        let inference_ms = self.last_inference_ms.take()?;
        let (rms_dbfs, peak, clipped_fraction) = self.last_signal_metrics.take()?;
        Some(InferenceDiagnostics {
            sample_position,
            rms_dbfs,
            peak,
            clipped_fraction,
            inference_ms,
        })
    }

    fn warmup_remaining_samples(&self) -> usize {
        if self.latest_confidence.is_none() {
            self.samples_per_frame
        } else {
            0
        }
    }

    fn latest_score(&self) -> Option<f32> {
        self.latest_confidence
    }
}

fn samples_to_ms(samples: u64) -> u64 {
    samples.saturating_mul(1_000) / DETECTOR_SAMPLE_RATE_HZ
}

#[cfg(test)]
mod tests {
    use super::*;
    struct FakeWakeWordDetector {
        samples_per_frame: usize,
        detect_on_call: Option<usize>,
        error_on_call: Option<usize>,
        call_count: usize,
        reset_count: usize,
    }

    impl WakeWordDetector for FakeWakeWordDetector {
        fn samples_per_frame(&self) -> usize {
            self.samples_per_frame
        }

        fn process_samples(&mut self, _samples: &[f32]) -> Result<Option<f32>, String> {
            self.call_count += 1;
            if self.error_on_call == Some(self.call_count) {
                return Err(String::from("synthetic detector failure"));
            }
            Ok((self.detect_on_call == Some(self.call_count)).then_some(0.91))
        }

        fn reset(&mut self) {
            self.call_count = 0;
            self.reset_count += 1;
        }
    }

    struct FakeScorer {
        scores: Vec<f32>,
        seen_chunks: Vec<Vec<f32>>,
    }

    struct OneShotErrorDetector {
        samples_per_frame: usize,
        call_count: usize,
        reset_count: usize,
        errored: bool,
    }

    impl WakeWordScorer for FakeScorer {
        fn score(&mut self, audio_chunk: &[f32]) -> Result<f32, String> {
            self.seen_chunks.push(audio_chunk.to_vec());
            Ok(self.scores.remove(0))
        }
        fn reset(&mut self) {
            self.seen_chunks.clear();
        }
    }

    impl WakeWordDetector for OneShotErrorDetector {
        fn samples_per_frame(&self) -> usize {
            self.samples_per_frame
        }

        fn process_samples(&mut self, _samples: &[f32]) -> Result<Option<f32>, String> {
            self.call_count += 1;
            if !self.errored && self.call_count == 2 {
                self.errored = true;
                return Err(String::from("synthetic detector failure"));
            }

            Ok(None)
        }

        fn reset(&mut self) {
            self.call_count = 0;
            self.reset_count += 1;
        }
    }

    #[test]
    fn process_sleeping_frame_buffers_until_detector_frame_size() {
        let detector = FakeWakeWordDetector {
            samples_per_frame: 480,
            detect_on_call: None,
            error_on_call: None,
            call_count: 0,
            reset_count: 0,
        };
        let mut runtime = BufferedWakeWordRuntime::new(detector);

        assert_eq!(runtime.process_sleeping_frame(&vec![0.0; 1_600]), Ok(None));
        assert_eq!(runtime.detector.call_count, 3);
        assert_eq!(runtime.pending_samples.len(), 160);
        assert_eq!(runtime.processed_samples, 1_440);
    }

    #[test]
    fn detection_keeps_only_the_unconsumed_tail_until_reset() {
        let detector = FakeWakeWordDetector {
            samples_per_frame: 480,
            detect_on_call: Some(2),
            error_on_call: None,
            call_count: 0,
            reset_count: 0,
        };
        let mut runtime = BufferedWakeWordRuntime::new(detector);

        assert_eq!(
            runtime.process_sleeping_frame(&vec![0.0; 1_600]),
            Ok(Some(WakeWordDetection {
                detected_at_ms: 60,
                trailing_samples: 640,
                confidence: 0.91,
            }))
        );
        assert_eq!(runtime.pending_samples.len(), 640);
        runtime.reset();
        assert_eq!(runtime.processed_samples, 960);
        assert_eq!(runtime.detector.call_count, 0);
        assert_eq!(runtime.detector.reset_count, 1);
    }

    #[test]
    fn reset_clears_pending_samples_without_rewinding_processed_time() {
        let detector = FakeWakeWordDetector {
            samples_per_frame: 480,
            detect_on_call: None,
            error_on_call: None,
            call_count: 0,
            reset_count: 0,
        };
        let mut runtime = BufferedWakeWordRuntime::new(detector);

        assert_eq!(runtime.process_sleeping_frame(&vec![0.0; 1_000]), Ok(None));
        runtime.reset();

        assert!(runtime.pending_samples.is_empty());
        assert_eq!(runtime.processed_samples, 960);
        assert_eq!(runtime.detector.reset_count, 1);
    }

    #[test]
    fn samples_to_ms_uses_detector_sample_rate() {
        assert_eq!(samples_to_ms(480), 30);
        assert_eq!(samples_to_ms(960), 60);
    }

    #[test]
    fn streaming_frames_never_overlap_and_reset_discards_partial_audio() {
        let scorer = FakeScorer {
            scores: vec![0.1, 0.2, 0.9],
            seen_chunks: vec![],
        };
        let mut runtime = BufferedWakeWordRuntime::new(LiveKitDetector::new(scorer, 4, 0.5));
        assert_eq!(runtime.process_sleeping_frame(&[0.1; 3]), Ok(None));
        assert_eq!(runtime.warmup_remaining_samples(), 1);
        runtime.reset();
        assert_eq!(runtime.process_sleeping_frame(&[0.2; 5]), Ok(None));
        assert_eq!(runtime.detector.latest_confidence(), Some(0.1));
        assert_eq!(runtime.process_sleeping_frame(&[0.3; 3]), Ok(None));
        assert_eq!(
            runtime.detector.scorer.seen_chunks,
            vec![vec![0.2; 4], vec![0.2, 0.3, 0.3, 0.3]]
        );
        assert!(runtime.process_sleeping_frame(&[0.4; 5]).unwrap().is_some());
        runtime.reset();
        assert!(runtime.detector.scorer.seen_chunks.is_empty());
        assert_eq!(runtime.warmup_remaining_samples(), 4);
    }
    #[test]
    fn peak_tracks_six_steps_once_and_never_retriggers() {
        let scorer = FakeScorer {
            scores: vec![0.51, 0.6, 0.9, 0.2, 0.5, 0.55, 0.88, 0.99],
            seen_chunks: vec![],
        };
        let mut runtime = BufferedWakeWordRuntime::new(LiveKitDetector::new(scorer, 4, 0.5));
        let wake = runtime.process_sleeping_frame(&[0.1; 5]).unwrap().unwrap();
        assert_eq!((wake.confidence, wake.trailing_samples), (0.51, 1));
        assert_eq!(runtime.observe_peak(&[0.2; 3]), None);
        assert_eq!(
            runtime.detector.scorer.seen_chunks[1],
            vec![0.1, 0.2, 0.2, 0.2]
        );
        assert_eq!(runtime.observe_peak(&[0.3; 19]), None);
        assert_eq!(runtime.observe_peak(&[0.4; 5]), Some(0.9));
        assert_eq!(runtime.observe_peak(&[0.4; 8]), None);
        assert!(runtime.pending_samples.is_empty());
        assert_eq!(
            runtime
                .process_sleeping_frame(&[0.5; 4])
                .unwrap()
                .unwrap()
                .confidence,
            0.99
        );
        runtime.reset();
        assert_eq!(runtime.observe_peak(&[0.1; 24]), None);
    }

    #[test]
    fn invalid_peak_does_not_poison_next_wake() {
        let scorer = FakeScorer {
            scores: vec![0.55, f32::NAN, 0.65],
            seen_chunks: vec![],
        };
        let mut runtime = BufferedWakeWordRuntime::new(LiveKitDetector::new(scorer, 4, 0.5));
        assert!(runtime.process_sleeping_frame(&[0.; 4]).unwrap().is_some());
        assert_eq!(runtime.observe_peak(&[0.; 4]), None);
        assert!(runtime.peak.is_none());
        assert_eq!(
            runtime
                .process_sleeping_frame(&[0.; 4])
                .unwrap()
                .unwrap()
                .confidence,
            0.65
        );
    }

    #[test]
    fn livekit_detector_rejects_invalid_scores_and_resets_state() {
        let scorer = FakeScorer {
            scores: vec![f32::NAN],
            seen_chunks: Vec::new(),
        };
        let mut detector = LiveKitDetector::new(scorer, 4, 0.5);

        assert_eq!(
            detector.process_samples(&[0.0; 8]),
            Err(String::from(
                "wake word classifier returned invalid confidence"
            ))
        );
        assert_eq!(detector.latest_confidence(), None);

        assert!(detector.scorer.seen_chunks.is_empty());
    }

    #[test]
    fn livekit_detector_rejects_scores_above_one_without_triggering() {
        let scorer = FakeScorer {
            scores: vec![1.1],
            seen_chunks: Vec::new(),
        };
        let mut detector = LiveKitDetector::new(scorer, 4, 0.5);

        assert_eq!(
            detector.process_samples(&[0.0; 8]),
            Err(String::from(
                "wake word classifier returned invalid confidence"
            ))
        );
        assert_eq!(detector.latest_confidence(), None);
    }

    #[test]
    fn process_sleeping_frame_propagates_detector_errors() {
        let mut runtime = WakeWordRuntime::new_failing_for_test();

        assert_eq!(
            runtime.process_sleeping_frame(&[0.0; 8]),
            Err(String::from("synthetic wake word scorer failure"))
        );
    }

    #[test]
    fn diagnostics_snapshot_is_safe_without_a_score_and_records_error_reset() {
        let mut runtime = WakeWordRuntime::new_failing_for_test();
        runtime.set_diagnostics_enabled(true);
        assert!(runtime.diagnostics_snapshot().events.is_empty());

        assert!(runtime.process_sleeping_frame(&[0.0; 8]).is_err());
        let snapshot = runtime.diagnostics_snapshot();
        assert_eq!(snapshot.events.len(), 1);
        assert!(matches!(
            snapshot.events[0],
            crate::wake_diagnostics::WakeDiagnosticEvent::Reset { ref reason, .. }
                if reason == "inference_error"
        ));
    }

    #[test]
    fn process_sleeping_frame_does_not_replay_consumed_chunks_after_error() {
        let detector = OneShotErrorDetector {
            samples_per_frame: 480,
            call_count: 0,
            reset_count: 0,
            errored: false,
        };
        let mut runtime = BufferedWakeWordRuntime::new(detector);

        assert_eq!(
            runtime.process_sleeping_frame(&vec![0.0; 1_600]),
            Err(String::from("synthetic detector failure"))
        );
        assert_eq!(runtime.pending_samples.len(), 640);
        assert_eq!(runtime.detector.reset_count, 1);

        assert_eq!(runtime.process_sleeping_frame(&vec![0.0; 320]), Ok(None));
        assert_eq!(runtime.detector.call_count, 2);
    }

    #[test]
    fn invalid_model_fails_before_capture() {
        assert!(WakeWordRuntime::from_bytes(b"invalid", Path::new("invalid.onnx"), 0.5).is_err());
    }

    #[test]
    #[ignore = "requires external WAKE_WORD_MODEL and synthetic WAKE_WORD_WAV"]
    fn real_v2_reset_replays_identical_scores() {
        let path = std::env::var("WAKE_WORD_MODEL").unwrap();
        let mut runtime = WakeWordRuntime::new(Path::new(&path), 0.5).unwrap();
        let samples = hound::WavReader::open(std::env::var("WAKE_WORD_WAV").unwrap())
            .unwrap()
            .samples::<i16>()
            .map(|s| s.unwrap() as f32 / 32768.)
            .collect::<Vec<_>>();
        let mut hits = vec![];
        for size in [480, 127, 1280, 1711] {
            runtime.process_sleeping_frame(&[0.1; 1500]).unwrap();
            runtime.reset();
            let start = runtime.inner.processed_samples;
            let mut frames = samples.chunks(size);
            let hit = frames
                .by_ref()
                .find_map(|f| runtime.process_sleeping_frame(f).unwrap())
                .expect("expected synthetic wake");
            let peak = frames
                .find_map(|f| runtime.observe_peak(f))
                .expect("fixture needs 480ms after wake");
            assert!(peak >= hit.confidence);
            hits.push((
                runtime.inner.processed_samples - start,
                hit.confidence,
                peak,
            ));
        }
        assert!(hits.windows(2).all(|w| w[0] == w[1]));
    }

    #[test]
    fn diagnostics_records_only_real_inferences_and_keeps_trigger_score_before_reset() {
        let scorer = FakeScorer {
            scores: vec![0.9, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7],
            seen_chunks: Vec::new(),
        };
        let mut detector = LiveKitDetector::new(scorer, 6, 0.5);
        detector.set_diagnostics_enabled(true);
        let mut runtime = BufferedWakeWordRuntime::new(detector).with_diagnostics(
            WakeDiagnostics::new("/tmp/synthetic/model.onnx", 0.5, 16_000, 6, 6),
        );
        runtime.diagnostics.set_enabled(true, 0);

        assert_eq!(runtime.process_sleeping_frame(&[0.0; 3]), Ok(None));
        assert_eq!(
            runtime.process_sleeping_frame(&[0.0; 3]),
            Ok(Some(WakeWordDetection {
                detected_at_ms: 0,
                trailing_samples: 0,
                confidence: 0.9,
            }))
        );
        assert_eq!(runtime.observe_peak(&[0.0; 6 * PEAK_STEPS]), Some(0.9));
        let snapshot = runtime.diagnostics.snapshot(
            runtime.warmup_remaining_samples(),
            runtime.diagnostics.now_ms(),
        );
        assert_eq!(snapshot.events.len(), 2);
        assert!(matches!(
            snapshot.events[0],
            crate::wake_diagnostics::WakeDiagnosticEvent::Score {
                score: 0.9,
                sample_position: 6,
                ..
            }
        ));
        assert!(
            matches!(snapshot.events[1], crate::wake_diagnostics::WakeDiagnosticEvent::Reset { ref reason, .. } if reason == "detection")
        );
        assert_eq!(snapshot.warmup_remaining_samples, 6);
    }

    #[test]
    fn diagnostics_score_cadence_tracks_inferences_not_input_frames() {
        let scorer = FakeScorer {
            scores: vec![0.2; 6],
            seen_chunks: Vec::new(),
        };
        let mut detector = LiveKitDetector::new(scorer, 4, 0.5);
        detector.set_diagnostics_enabled(true);
        let mut runtime = BufferedWakeWordRuntime::new(detector)
            .with_diagnostics(WakeDiagnostics::new("test.onnx", 0.5, 16_000, 4, 4));
        runtime.diagnostics.set_enabled(true, 0);

        for _ in 0..8 {
            assert_eq!(runtime.process_sleeping_frame(&[0.0; 3]), Ok(None));
        }
        let scores = runtime
            .diagnostics
            .snapshot(
                runtime.warmup_remaining_samples(),
                runtime.diagnostics.now_ms(),
            )
            .events
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    crate::wake_diagnostics::WakeDiagnosticEvent::Score { .. }
                )
            })
            .count();
        assert_eq!(scores, 6);
        assert_eq!(runtime.detector.scorer.seen_chunks.len(), 6);
    }
}
