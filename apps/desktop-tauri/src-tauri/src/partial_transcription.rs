//! A small, runtime-independent scheduler for live transcription snapshots.

use std::time::Duration;

pub type VoiceSessionId = u64;

#[derive(Clone, Debug, PartialEq)]
pub enum PartialTranscriptionAction {
    StartSnapshot {
        session_id: VoiceSessionId,
        revision: u64,
        samples: Vec<f32>,
    },
    PublishText {
        session_id: VoiceSessionId,
        revision: u64,
        text: String,
    },
    Ignore,
}

#[derive(Clone, Copy, Debug)]
pub struct PartialTranscriptionConfig {
    pub minimum_samples: usize,
    pub throttle: Duration,
    pub maximum_copied_samples: usize,
}

#[derive(Debug)]
struct Snapshot {
    session_id: VoiceSessionId,
    revision: u64,
    samples: Vec<f32>,
}

#[derive(Debug)]
struct InFlight {
    session_id: VoiceSessionId,
    revision: u64,
}

pub struct PartialTranscriptionScheduler {
    config: PartialTranscriptionConfig,
    session_id: Option<VoiceSessionId>,
    next_revision: u64,
    in_flight: Option<InFlight>,
    last_started_ms: Option<u64>,
}

impl PartialTranscriptionScheduler {
    pub fn new(config: PartialTranscriptionConfig) -> Self {
        assert!(config.maximum_copied_samples > 0);
        Self {
            config,
            session_id: None,
            next_revision: 0,
            in_flight: None,
            last_started_ms: None,
        }
    }

    pub fn start_session(&mut self, session_id: VoiceSessionId) {
        self.session_id = Some(session_id);
        self.last_started_ms = None;
    }

    pub fn reset(&mut self) {
        self.session_id = None;
    }

    pub fn finalize(&mut self) {
        self.reset();
    }

    // The live VAD supplies another fresh frame during speech. Do not copy
    // audio while busy or chain stale previews into the final ASR window.
    pub fn request_snapshot(&mut self, now_ms: u64, samples: &[f32]) -> PartialTranscriptionAction {
        if self.in_flight.is_some()
            || self
                .last_started_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < self.config.throttle.as_millis() as u64)
        {
            return PartialTranscriptionAction::Ignore;
        }
        let Some(session_id) = self.session_id else {
            return PartialTranscriptionAction::Ignore;
        };
        if samples.len() < self.config.minimum_samples {
            return PartialTranscriptionAction::Ignore;
        }
        let snapshot = Snapshot {
            session_id,
            revision: self.next_revision.saturating_add(1),
            samples: samples[samples
                .len()
                .saturating_sub(self.config.maximum_copied_samples)..]
                .to_vec(),
        };
        self.next_revision = snapshot.revision;
        self.start(snapshot, now_ms)
    }

    pub fn complete(
        &mut self,
        session_id: VoiceSessionId,
        revision: u64,
        text: String,
    ) -> PartialTranscriptionAction {
        let Some(active) = self.in_flight.as_ref() else {
            return PartialTranscriptionAction::Ignore;
        };
        if active.session_id != session_id || active.revision != revision {
            return PartialTranscriptionAction::Ignore;
        }
        self.in_flight.take();
        if self.session_id != Some(session_id) {
            return PartialTranscriptionAction::Ignore;
        }
        PartialTranscriptionAction::PublishText {
            session_id,
            revision,
            text,
        }
    }

    fn start(&mut self, snapshot: Snapshot, now_ms: u64) -> PartialTranscriptionAction {
        let action = PartialTranscriptionAction::StartSnapshot {
            session_id: snapshot.session_id,
            revision: snapshot.revision,
            samples: snapshot.samples,
        };
        self.in_flight = Some(InFlight {
            session_id: snapshot.session_id,
            revision: snapshot.revision,
        });
        self.last_started_ms = Some(now_ms);
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scheduler() -> PartialTranscriptionScheduler {
        PartialTranscriptionScheduler::new(PartialTranscriptionConfig {
            minimum_samples: 3,
            throttle: Duration::from_millis(100),
            maximum_copied_samples: 4,
        })
    }

    #[test]
    fn direct_start_transfers_sample_allocation() {
        let mut s = scheduler();
        let samples = vec![1., 2., 3.];
        let allocation = samples.as_ptr();
        let action = s.start(
            Snapshot {
                session_id: 1,
                revision: 1,
                samples,
            },
            0,
        );
        let PartialTranscriptionAction::StartSnapshot { samples, .. } = action else {
            panic!("expected snapshot start");
        };
        assert_eq!(samples.as_ptr(), allocation);
        assert_eq!(samples, vec![1., 2., 3.]);
    }

    #[test]
    fn completed_preview_still_obeys_start_throttle() {
        let mut s = scheduler();
        s.start_session(1);
        let samples = [1., 2., 3.];
        let _ = s.request_snapshot(0, &samples);
        let _ = s.complete(1, 1, "first".into());
        assert_eq!(
            s.request_snapshot(99, &samples),
            PartialTranscriptionAction::Ignore
        );
        assert!(matches!(
            s.request_snapshot(100, &samples),
            PartialTranscriptionAction::StartSnapshot { revision: 2, .. }
        ));
    }

    #[test]
    fn threshold_throttle_and_bounded_copy() {
        let mut s = scheduler();
        s.start_session(7);
        assert_eq!(
            s.request_snapshot(0, &[1.0, 2.0]),
            PartialTranscriptionAction::Ignore
        );
        assert_eq!(
            s.request_snapshot(0, &[1., 2., 3., 4., 5.]),
            PartialTranscriptionAction::StartSnapshot {
                session_id: 7,
                revision: 1,
                samples: vec![2., 3., 4., 5.]
            }
        );
        assert_eq!(
            s.request_snapshot(50, &[9., 8., 7.]),
            PartialTranscriptionAction::Ignore
        );
    }

    #[test]
    fn reset_and_finalize_reject_stale_results() {
        let mut s = scheduler();
        s.start_session(1);
        let _ = s.request_snapshot(0, &[1., 2., 3.]);
        s.reset();
        assert_eq!(
            s.complete(1, 1, "stale".into()),
            PartialTranscriptionAction::Ignore
        );
        s.start_session(2);
        let _ = s.request_snapshot(2, &[1., 2., 3.]);
        s.finalize();
        assert_eq!(
            s.complete(2, 2, "stale".into()),
            PartialTranscriptionAction::Ignore
        );
    }

    #[test]
    fn live_frames_never_queue_stale_inference_behind_a_busy_worker() {
        let mut scheduler = scheduler();
        scheduler.start_session(1);
        let samples = [0.1; 4];
        assert!(matches!(
            scheduler.request_snapshot(0, &samples),
            PartialTranscriptionAction::StartSnapshot { .. }
        ));
        for t in 1..=500 {
            assert_eq!(
                scheduler.request_snapshot(t, &samples),
                PartialTranscriptionAction::Ignore
            );
        }
        assert!(matches!(
            scheduler.complete(1, 1, "synthetic".into()),
            PartialTranscriptionAction::PublishText { .. }
        ));
        assert!(matches!(
            scheduler.request_snapshot(502, &samples),
            PartialTranscriptionAction::StartSnapshot { revision: 2, .. }
        ));
    }
}
