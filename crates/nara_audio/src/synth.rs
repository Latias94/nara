//! Offline synthesis primitives. Oscillators, noise and filters retain state across buffers.
//! Frequencies are in Hz, times in seconds unless specified as a Duration.

use std::{
    f64::consts::{PI, TAU},
    time::Duration,
};

use crate::{AudioClip, AudioClipError, clip::pcm_frame_count};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Waveform {
    Sine,
    Triangle,
    Saw,
    Square,
    /// Fraction of the cycle spent high, clamped to 0..=1.
    Pulse(f32),
}

/// A phase accumulator with unbandlimited waveforms. Phase starts at zero cycles.
#[derive(Clone, Debug)]
pub struct Oscillator {
    waveform: Waveform,
    sample_rate: f64,
    // Scale cycles by the sample rate to keep integer Hz increments exact.
    phase: f64,
}

impl Oscillator {
    pub fn new(sample_rate: u32, waveform: Waveform) -> Self {
        Self {
            waveform,
            sample_rate: f64::from(sample_rate),
            phase: 0.0,
        }
    }

    /// Samples the current phase and advances it. Negative frequencies run backwards.
    /// An invalid rate or frequency produces silence without changing the phase.
    pub fn sample_at(&mut self, freq_hz: f32) -> f32 {
        if self.sample_rate == 0.0 || !freq_hz.is_finite() {
            return 0.0;
        }
        let phase = self.phase / self.sample_rate;
        self.phase =
            (self.phase + f64::from(freq_hz) % self.sample_rate).rem_euclid(self.sample_rate);
        match self.waveform {
            Waveform::Sine => (TAU * phase).sin() as f32,
            Waveform::Triangle => (1.0 - 4.0 * (phase - 0.5).abs()) as f32,
            Waveform::Saw => (2.0 * phase - 1.0) as f32,
            Waveform::Square | Waveform::Pulse(_) => {
                let duty = match self.waveform {
                    Waveform::Pulse(duty) if !duty.is_finite() => return 0.0,
                    Waveform::Pulse(duty) => duty.clamp(0.0, 1.0),
                    _ => 0.5,
                };
                if phase < f64::from(duty) { 1.0 } else { -1.0 }
            }
        }
    }

    pub fn render_mono(&mut self, freq_hz: f32, output: &mut [f32]) {
        output.fill_with(|| self.sample_at(freq_hz));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoiseKind {
    White,
    Pink,
}

/// SplitMix64 white noise or a Voss-McCartney approximation to pink noise.
/// The integer sum and power-of-two scaling are exact in f32 on native and Wasm.
#[derive(Clone, Debug)]
pub struct NoiseGen {
    state: u64,
    kind: NoiseKind,
    counter: u16,
    rows: [i32; 15],
    sum: i32,
}

impl NoiseGen {
    pub fn new(seed: u64, kind: NoiseKind) -> Self {
        let mut noise = Self {
            state: seed,
            kind,
            counter: 0,
            rows: [0; 15],
            sum: 0,
        };
        if kind == NoiseKind::Pink {
            for i in 0..noise.rows.len() {
                noise.rows[i] = noise.draw();
                noise.sum += noise.rows[i];
            }
        }
        noise
    }

    fn draw(&mut self) -> i32 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.state;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        // Signed 20-bit samples leave room for 16 exact terms in a 24-bit significand.
        ((bits ^ (bits >> 31)) as i64 >> 44) as i32
    }

    pub fn sample(&mut self) -> f32 {
        const SCALE: f32 = 1.0 / 524_288.0;
        if self.kind == NoiseKind::White {
            return self.draw() as f32 * SCALE;
        }
        // Update one octave at a time and add a full-rate white term.
        self.counter = self.counter.wrapping_add(1);
        let row = self.counter.trailing_zeros() as usize;
        if row < self.rows.len() {
            let next = self.draw();
            self.sum += next - self.rows[row];
            self.rows[row] = next;
        }
        (self.sum + self.draw()) as f32 * (SCALE / 16.0)
    }

    pub fn render_mono(&mut self, output: &mut [f32]) {
        output.fill_with(|| self.sample());
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Adsr {
    pub attack_secs: f32,
    pub decay_secs: f32,
    pub sustain: f32,
    pub release_secs: f32,
}

impl Adsr {
    /// Linear stages. Releasing early starts from the actual gate-off level.
    /// Non-positive stage durations are instantaneous.
    #[must_use]
    pub fn evaluate(&self, t: f32, gate_duration: f32) -> f32 {
        if !t.is_finite() || t < 0.0 || !gate_duration.is_finite() || gate_duration <= 0.0 {
            return 0.0;
        }
        self.level(
            t.into(),
            gate_duration.into(),
            self.release_secs.into(),
            1.0,
        )
    }

    // The renderer passes integer frame counts, while evaluate uses seconds.
    fn level(&self, t: f64, gate_duration: f64, release: f64, units_per_sec: f64) -> f32 {
        let age = t.min(gate_duration);
        let attack = f64::from(self.attack_secs.max(0.0)) * units_per_sec;
        let decay = f64::from(self.decay_secs) * units_per_sec;
        let sustain = if self.sustain.is_nan() {
            0.0
        } else {
            f64::from(self.sustain.clamp(0.0, 1.0))
        };
        let level = if age < attack {
            age / attack
        } else if age - attack < decay {
            1.0 - (1.0 - sustain) * ((age - attack) / decay)
        } else {
            sustain
        };
        let tail = t - gate_duration;
        if tail < 0.0 {
            level as f32
        } else if tail < release {
            (level * (1.0 - tail / release)) as f32
        } else {
            0.0
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlideCurve {
    Linear,
    Exponential,
}

#[derive(Clone, Copy, Debug)]
pub struct PitchGlide {
    pub start_hz: f32,
    pub end_hz: f32,
    pub duration_secs: f32,
    pub curve: GlideCurve,
}

impl PitchGlide {
    /// Holds the endpoints outside the ramp. Non-positive endpoints use linear interpolation.
    #[must_use]
    pub fn evaluate(&self, t: f32) -> f32 {
        if !self.start_hz.is_finite() || !self.end_hz.is_finite() {
            return 0.;
        }
        if t.is_nan() || t <= 0.0 {
            return self.start_hz;
        }
        if !self.duration_secs.is_finite() {
            return if self.duration_secs.is_sign_positive() && self.duration_secs.is_infinite() {
                if t.is_infinite() && t.is_sign_positive() {
                    self.end_hz
                } else {
                    self.start_hz
                }
            } else {
                self.end_hz
            };
        }
        if self.duration_secs <= 0.0 || t >= self.duration_secs {
            return self.end_hz;
        }
        let progress = f64::from(t) / f64::from(self.duration_secs);
        let start = f64::from(self.start_hz);
        let end = f64::from(self.end_hz);
        if self.curve == GlideCurve::Exponential && start > 0.0 && end > 0.0 {
            (start * (end / start).powf(progress)) as f32
        } else {
            (start * (1.0 - progress) + end * progress) as f32
        }
    }
}

/// A first-order low-pass or its complementary high-pass. Use one state per channel.
#[derive(Clone, Debug)]
pub struct OnePoleFilter {
    coefficient: f64,
    state: f64,
    high_pass: bool,
}

impl OnePoleFilter {
    /// The cutoff is clamped to DC..=Nyquist.
    pub fn low_pass(sample_rate: u32, cutoff_hz: f32) -> Self {
        let ratio = f64::from(cutoff_hz.max(0.0)) / f64::from(sample_rate.max(1));
        // Prewarp the cutoff for a bilinear one-pole integrator.
        let g = (PI * ratio.min(0.5)).tan();
        Self {
            coefficient: g / (1.0 + g),
            state: 0.0,
            high_pass: false,
        }
    }

    pub fn high_pass(sample_rate: u32, cutoff_hz: f32) -> Self {
        Self {
            high_pass: true,
            ..Self::low_pass(sample_rate, cutoff_hz)
        }
    }

    pub fn process(&mut self, sample: f32) -> f32 {
        let input = f64::from(sample);
        let delta = self.coefficient * (input - self.state);
        let low = self.state + delta;
        self.state = low + delta;
        if self.high_pass {
            (input - low) as f32
        } else {
            low as f32
        }
    }

    pub fn process_buffer(&mut self, samples: &mut [f32]) {
        for sample in samples {
            *sample = self.process(*sample);
        }
    }
}

/// Apply symmetric linear ramps, limited to half the clip. Non-positive fades are disabled.
pub fn declick_mono(samples: &mut [f32], sample_rate: u32, fade_secs: f32) {
    declick(samples.as_chunks_mut::<1>().0, sample_rate, fade_secs);
}

/// Fade both channels with identical gains.
pub fn declick_stereo(samples: &mut [[f32; 2]], sample_rate: u32, fade_secs: f32) {
    declick(samples, sample_rate, fade_secs);
}

fn declick<const N: usize>(frames: &mut [[f32; N]], rate: u32, seconds: f32) {
    let count = ((seconds * rate as f32).ceil() as usize).min(frames.len().div_ceil(2));
    for i in 0..count {
        let gain = i as f32 / count as f32;
        let end = frames.len() - 1 - i;
        for channel in 0..N {
            frames[i][channel] *= gain;
            if i != end {
                frames[end][channel] *= gain;
            }
        }
    }
}

/// Scale finite PCM to an absolute peak in 0..=1. Silence is left unchanged.
pub fn normalize_peak_mono(samples: &mut [f32], target_peak: f32) {
    let peak = samples.iter().map(|s| s.abs()).fold(0.0, f32::max);
    if peak > 0.0 && !target_peak.is_nan() {
        let target = target_peak.clamp(0.0, 1.0);
        for sample in samples {
            // Divide first so even a subnormal peak cannot overflow the gain.
            *sample = (*sample / peak) * target;
        }
    }
}

/// Normalize using one shared peak to preserve the stereo image.
pub fn normalize_peak_stereo(samples: &mut [[f32; 2]], target_peak: f32) {
    normalize_peak_mono(samples.as_flattened_mut(), target_peak);
}

/// Add the part of a voice that fits in the destination without clipping the result.
pub fn mix_add_mono(dst: &mut [f32], src: &[f32], gain: f32, offset_frames: usize) {
    for (out, &sample) in dst.iter_mut().skip(offset_frames).zip(src) {
        *out += sample * gain;
    }
}

/// A note on an absolute timeline. Simultaneous notes and overlapping releases are summed.
#[derive(Clone, Copy, Debug)]
pub struct NoteEvent {
    pub start: Duration,
    pub gate: Duration,
    pub frequency_hz: f32,
    pub gain: f32,
}

/// Render until the last release ends. Each note starts at phase zero, with no automatic
/// normalization. Start times and gate lengths are independently rounded to whole frames.
pub fn render_note_sequence(
    sample_rate: u32,
    notes: &[NoteEvent],
    waveform: Waveform,
    envelope: Adsr,
) -> Result<AudioClip, AudioClipError> {
    let release = Duration::try_from_secs_f32(envelope.release_secs.max(0.0))
        .map_err(|_| AudioClipError::StaticPcmLimit)?;
    let release_frames = pcm_frame_count(sample_rate, release)?;
    let mut count = 0;
    let bounds = |note: &NoteEvent| {
        let start = pcm_frame_count(sample_rate, note.start)?;
        let gate = pcm_frame_count(sample_rate, note.gate)?;
        if gate == 0 {
            return Err(AudioClipError::Empty);
        }
        Ok((start, gate, start + gate + release_frames))
    };
    for note in notes {
        let (_, _, end) = bounds(note)?;
        count = count.max(end);
    }
    if count > crate::clip::MAX_DECODED_FRAMES {
        return Err(AudioClipError::StaticPcmLimit);
    }
    let mut samples = Vec::new();
    samples.try_reserve_exact(count)?;
    samples.resize(count, 0.0);
    for note in notes {
        let (start, gate, end) = bounds(note)?;
        let mut osc = Oscillator::new(sample_rate, waveform);
        for (i, sample) in samples[start..end].iter_mut().enumerate() {
            let gain = envelope.level(
                i as f64,
                gate as f64,
                release_frames as f64,
                f64::from(sample_rate),
            );
            *sample += osc.sample_at(note.frequency_hz) * note.gain * gain;
        }
    }
    AudioClip::from_mono_f32(sample_rate, &samples)
}
