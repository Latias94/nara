//! One ordered host inbox across categories and bounded audio mailboxes.
use nara_ecs::Resource;
use std::{collections::VecDeque, num::NonZeroU64};

/// Only the audio owner assigns epochs, beginning at one and never reusing a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AudioEpoch(NonZeroU64);

impl AudioEpoch {
    pub const fn new(value: NonZeroU64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }

    pub const fn non_zero(self) -> NonZeroU64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformLifecycleKind {
    ApplicationResumed,
    ApplicationSuspended,
    EnteringBackground,
    EnteringForeground,
    AudioInterrupted,
    AudioResumed,
    MemoryPressure(u8),
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformLifecycleFact {
    pub sequence: u64,
    pub observed_ms: u64,
    pub kind: PlatformLifecycleKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOutputPhase {
    Unavailable,
    Running,
    Interrupted,
    AwaitingGesture,
    Retiring,
    Retired,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioLifecycleFact {
    pub sequence: u64,
    pub epoch: AudioEpoch,
    pub phase: AudioOutputPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioRecoveryDirective {
    pub sequence: u64,
    pub request_serial: NonZeroU64,
    pub source_epoch: AudioEpoch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioRecoveryReceipt {
    pub request_serial: NonZeroU64,
    pub source_epoch: AudioEpoch,
    pub output_epoch: Option<AudioEpoch>,
    pub phase: AudioOutputPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleBridgeError {
    #[error("lifecycle queue full")]
    Full,
    #[error("platform lifecycle is closing")]
    Closing,
    #[error("platform sequence exhausted")]
    SequenceExhausted,
}

/// Backpressure never evicts facts. Duplicate observations get distinct sequences.
/// Closing seals admission but still permits draining and reporting audio retirement.
#[derive(Resource, Default)]
pub struct PlatformLifecycleBridge {
    origin: Option<bevy_platform::time::Instant>,
    last_observed_ms: u64,
    sequence: u64,
    closing: bool,
    platform: VecDeque<PlatformLifecycleFact>,
    audio: VecDeque<AudioLifecycleFact>,
    directives: VecDeque<AudioRecoveryDirective>,
    receipts: VecDeque<AudioRecoveryReceipt>,
}

impl PlatformLifecycleBridge {
    pub const CAPACITY: usize = 128;
    fn enqueue<T>(queue: &mut VecDeque<T>, value: T) -> Result<(), LifecycleBridgeError> {
        if queue.len() == Self::CAPACITY {
            return Err(LifecycleBridgeError::Full);
        }
        queue.push_back(value);
        Ok(())
    }

    /// Host ingress uses monotonic time independent of the rebased simulation clocks.
    pub fn push_platform_now(
        &mut self,
        kind: PlatformLifecycleKind,
    ) -> Result<u64, LifecycleBridgeError> {
        let elapsed = self
            .origin
            .get_or_insert_with(bevy_platform::time::Instant::now)
            .elapsed();
        self.push_platform(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX), kind)
    }

    pub fn push_platform(
        &mut self,
        observed_ms: u64,
        kind: PlatformLifecycleKind,
    ) -> Result<u64, LifecycleBridgeError> {
        if self.closing {
            return Err(LifecycleBridgeError::Closing);
        }
        let observed_ms = observed_ms.max(self.last_observed_ms);
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or(LifecycleBridgeError::SequenceExhausted)?;
        Self::enqueue(
            &mut self.platform,
            PlatformLifecycleFact {
                sequence,
                observed_ms,
                kind,
            },
        )?;
        self.last_observed_ms = observed_ms;
        self.sequence = sequence;
        self.closing = kind == PlatformLifecycleKind::Closing;
        Ok(sequence)
    }

    pub fn pop_platform(&mut self) -> Option<PlatformLifecycleFact> {
        self.platform.pop_front()
    }

    pub fn push_audio(&mut self, fact: AudioLifecycleFact) -> Result<(), LifecycleBridgeError> {
        Self::enqueue(&mut self.audio, fact)
    }

    pub fn pop_audio(&mut self) -> Option<AudioLifecycleFact> {
        self.audio.pop_front()
    }

    pub fn request_recovery(
        &mut self,
        directive: AudioRecoveryDirective,
    ) -> Result<(), LifecycleBridgeError> {
        if self.closing {
            return Err(LifecycleBridgeError::Closing);
        }
        Self::enqueue(&mut self.directives, directive)
    }

    pub fn pop_recovery(&mut self) -> Option<AudioRecoveryDirective> {
        self.directives.pop_front()
    }

    pub fn complete_recovery(
        &mut self,
        receipt: AudioRecoveryReceipt,
    ) -> Result<(), LifecycleBridgeError> {
        Self::enqueue(&mut self.receipts, receipt)
    }

    pub fn pop_receipt(&mut self) -> Option<AudioRecoveryReceipt> {
        self.receipts.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered_platform_facts_and_sealed_close() {
        use PlatformLifecycleKind::*;
        let mut bridge = PlatformLifecycleBridge::default();
        let kinds = [
            ApplicationSuspended,
            AudioInterrupted,
            MemoryPressure(2),
            AudioResumed,
            ApplicationResumed,
            ApplicationResumed,
            Closing,
        ];
        for kind in kinds {
            bridge.push_platform(42, kind).unwrap();
        }
        assert_eq!(
            bridge.push_platform(43, ApplicationResumed),
            Err(LifecycleBridgeError::Closing)
        );
        for (index, kind) in kinds.into_iter().enumerate() {
            assert_eq!(
                bridge.pop_platform(),
                Some(PlatformLifecycleFact {
                    sequence: index as u64 + 1,
                    observed_ms: 42,
                    kind
                })
            );
        }
    }

    #[test]
    fn backpressure_preserves_the_accepted_prefix_and_sequence() {
        let mut bridge = PlatformLifecycleBridge::default();
        for i in 1..=PlatformLifecycleBridge::CAPACITY as u64 {
            assert_eq!(
                bridge.push_platform(i, PlatformLifecycleKind::AudioInterrupted),
                Ok(i)
            );
        }
        assert_eq!(
            bridge.push_platform(200, PlatformLifecycleKind::Closing),
            Err(LifecycleBridgeError::Full)
        );
        assert_eq!(bridge.pop_platform().unwrap().sequence, 1);
        assert_eq!(
            bridge.push_platform(201, PlatformLifecycleKind::Closing),
            Ok(PlatformLifecycleBridge::CAPACITY as u64 + 1)
        );
    }

    #[test]
    fn nonzero_audio_epoch_round_trip() {
        assert!(NonZeroU64::new(0).map(AudioEpoch::new).is_none());
        let epoch = AudioEpoch::new(NonZeroU64::MIN);
        assert_eq!(epoch.get(), 1);
        assert_eq!(epoch.non_zero(), NonZeroU64::MIN);
        let mut bridge = PlatformLifecycleBridge::default();
        let request = AudioRecoveryDirective {
            sequence: 1,
            request_serial: NonZeroU64::MIN,
            source_epoch: epoch,
        };
        bridge.request_recovery(request).unwrap();
        let received = bridge.pop_recovery().unwrap();
        let receipt = AudioRecoveryReceipt {
            request_serial: received.request_serial,
            source_epoch: received.source_epoch,
            output_epoch: NonZeroU64::new(2).map(AudioEpoch::new),
            phase: AudioOutputPhase::Running,
        };
        bridge.complete_recovery(receipt).unwrap();
        assert_eq!(bridge.pop_receipt(), Some(receipt));
    }
}
