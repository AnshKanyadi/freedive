//! Audio plumbing that does not touch a device: resampling, 20 ms framing
//! and a speech detector.

/// Rate the live models take microphone audio at.
pub const MIC_RATE: u32 = 16_000;
/// 20 ms at 16 kHz.
pub const CHUNK: usize = (MIC_RATE / 50) as usize;

/// Linear resampler for a mono stream that arrives in pieces. Keeps its
/// position between calls so chunk edges do not click.
#[derive(Debug, Clone)]
pub struct Resampler {
    step: f64,
    pos: f64,
    last: f32,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self {
            step: from as f64 / to.max(1) as f64,
            pos: 0.0,
            last: 0.0,
        }
    }

    /// Appends the resampled `input` to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        // Position -1 is the last sample of the previous call.
        let at = |i: isize| -> f32 {
            if i < 0 {
                self.last
            } else {
                input[i as usize]
            }
        };
        while self.pos < input.len() as f64 - 1.0 {
            let i = self.pos.floor();
            let frac = (self.pos - i) as f32;
            let a = at(i as isize);
            let b = at(i as isize + 1);
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        self.pos -= input.len() as f64;
        self.last = *input.last().expect("checked non-empty");
    }
}

/// Averages interleaved channels down to mono.
pub fn to_mono(input: &[f32], channels: usize, out: &mut Vec<f32>) {
    let ch = channels.max(1);
    out.extend(
        input
            .chunks_exact(ch)
            .map(|f| f.iter().sum::<f32>() / ch as f32),
    );
}

pub fn to_pcm16(input: &[f32]) -> Vec<i16> {
    input
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect()
}

pub fn from_pcm16(input: &[i16], out: &mut Vec<f32>) {
    out.extend(input.iter().map(|s| *s as f32 / i16::MAX as f32));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Voice {
    Silence,
    Start,
    Speaking,
    End,
}

/// Energy based speech detector over 20 ms chunks. Crude next to the model's
/// own, but it only decides when to send audio and when to say "done talking".
#[derive(Debug, Clone)]
pub struct Vad {
    /// RMS level, 0 to 1, that counts as speech.
    pub threshold: f32,
    /// Quiet chunks before speech counts as over.
    pub hangover: u32,
    /// Loud chunks in a row before speech counts as started, so a click does not.
    pub attack: u32,
    speaking: bool,
    quiet: u32,
    loud: u32,
}

impl Default for Vad {
    fn default() -> Self {
        Self {
            threshold: 0.02,
            // 700 ms, a natural pause between sentences is shorter.
            hangover: 35,
            attack: 3,
            speaking: false,
            quiet: 0,
            loud: 0,
        }
    }
}

impl Vad {
    pub fn feed(&mut self, chunk: &[i16]) -> Voice {
        let loud = rms(chunk) >= self.threshold;
        if !self.speaking {
            self.loud = if loud { self.loud + 1 } else { 0 };
            if self.loud >= self.attack {
                self.speaking = true;
                self.quiet = 0;
                return Voice::Start;
            }
            return Voice::Silence;
        }
        self.quiet = if loud { 0 } else { self.quiet + 1 };
        if self.quiet >= self.hangover {
            self.speaking = false;
            self.loud = 0;
            return Voice::End;
        }
        Voice::Speaking
    }
}

fn rms(chunk: &[i16]) -> f32 {
    if chunk.is_empty() {
        return 0.0;
    }
    let sum: f64 = chunk
        .iter()
        .map(|s| {
            let x = *s as f64 / i16::MAX as f64;
            x * x
        })
        .sum();
    (sum / chunk.len() as f64).sqrt() as f32
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicOut {
    Audio(Vec<i16>),
    End,
}

/// Device samples in, speech chunks out. Only speech is passed on, with a
/// short pre-roll so the first syllable is not lost to the detector's attack.
#[derive(Debug)]
pub struct MicPipeline {
    resampler: Resampler,
    vad: Vad,
    pending: Vec<f32>,
    resampled: Vec<f32>,
    preroll: std::collections::VecDeque<Vec<i16>>,
    speaking: bool,
}

/// 200 ms of audio kept from before speech was detected.
const PREROLL: usize = 10;

impl MicPipeline {
    pub fn new(device_rate: u32) -> Self {
        Self {
            resampler: Resampler::new(device_rate, MIC_RATE),
            vad: Vad::default(),
            pending: Vec::new(),
            resampled: Vec::new(),
            preroll: std::collections::VecDeque::with_capacity(PREROLL + 1),
            speaking: false,
        }
    }

    /// Feeds mono samples at the device rate. `muted` is true while the model
    /// is talking, so it does not hear itself.
    pub fn push(&mut self, mono: &[f32], muted: bool, out: &mut impl FnMut(MicOut)) {
        self.resampled.clear();
        self.resampler.push(mono, &mut self.resampled);
        self.pending.extend_from_slice(&self.resampled);
        let mut start = 0;
        while self.pending.len() - start >= CHUNK {
            let chunk = to_pcm16(&self.pending[start..start + CHUNK]);
            start += CHUNK;
            let state = if muted {
                // Treat our own speaker output as silence.
                self.vad.feed(&[0; CHUNK])
            } else {
                self.vad.feed(&chunk)
            };
            match state {
                Voice::Silence => {
                    self.preroll.push_back(chunk);
                    if self.preroll.len() > PREROLL {
                        self.preroll.pop_front();
                    }
                }
                Voice::Start => {
                    self.speaking = true;
                    for c in self.preroll.drain(..) {
                        out(MicOut::Audio(c));
                    }
                    out(MicOut::Audio(chunk));
                }
                Voice::Speaking => out(MicOut::Audio(chunk)),
                Voice::End => {
                    self.speaking = false;
                    out(MicOut::End);
                }
            }
        }
        self.pending.drain(..start);
    }

    pub fn speaking(&self) -> bool {
        self.speaking
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_passes_only_speech_with_preroll() {
        let mut p = MicPipeline::new(48_000);
        let mut outs = Vec::new();
        let mut sink = |o: MicOut| outs.push(o);
        // 300 ms silence, 500 ms tone, 1 s silence, fed in odd sized pieces.
        let mut signal = vec![0.0f32; 14_400];
        signal.extend((0..24_000).map(|i| (i as f32 * 0.05).sin() * 0.5));
        signal.extend(vec![0.0f32; 48_000]);
        for piece in signal.chunks(1_000) {
            p.push(piece, false, &mut sink);
        }
        let audio = outs
            .iter()
            .filter(|o| matches!(o, MicOut::Audio(_)))
            .count();
        assert_eq!(outs.last(), Some(&MicOut::End));
        assert_eq!(outs.iter().filter(|o| **o == MicOut::End).count(), 1);
        // The 500 ms of speech plus pre-roll plus the hangover, in 20 ms chunks.
        assert!((25 + 10..=25 + 10 + 36).contains(&audio), "{audio}");
        assert!(outs.iter().all(|o| match o {
            MicOut::Audio(c) => c.len() == CHUNK,
            MicOut::End => true,
        }));
    }

    #[test]
    fn muted_mic_sends_nothing() {
        let mut p = MicPipeline::new(16_000);
        let mut n = 0;
        let tone: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        p.push(&tone, true, &mut |_| n += 1);
        assert_eq!(n, 0);
    }

    #[test]
    fn resampling_keeps_duration_across_chunks() {
        let mut r = Resampler::new(48_000, 16_000);
        let mut out = Vec::new();
        for _ in 0..10 {
            r.push(&[0.5; 4800], &mut out);
        }
        // One second at 48 kHz is one second at 16 kHz, give or take a sample.
        assert!((out.len() as i64 - 16_000).abs() <= 1, "{}", out.len());
        assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn upsampling_interpolates() {
        let mut r = Resampler::new(1, 2);
        let mut out = Vec::new();
        r.push(&[0.0, 1.0, 0.0], &mut out);
        assert_eq!(out, vec![0.0, 0.5, 1.0, 0.5]);
    }

    #[test]
    fn stereo_goes_mono() {
        let mut out = Vec::new();
        to_mono(&[1.0, 0.0, 0.5, 0.5], 2, &mut out);
        assert_eq!(out, vec![0.5, 0.5]);
    }

    #[test]
    fn pcm_roundtrip_and_clamp() {
        assert_eq!(to_pcm16(&[2.0, -2.0, 0.0]), vec![i16::MAX, -i16::MAX, 0]);
        let mut back = Vec::new();
        from_pcm16(&[i16::MAX], &mut back);
        assert_eq!(back, vec![1.0]);
    }

    #[test]
    fn vad_needs_a_run_of_loud_chunks_and_a_pause_to_end() {
        let loud = vec![8000i16; CHUNK];
        let quiet = vec![0i16; CHUNK];
        let mut v = Vad::default();
        assert_eq!(v.feed(&loud), Voice::Silence);
        assert_eq!(v.feed(&quiet), Voice::Silence);
        assert_eq!(v.feed(&loud), Voice::Silence);
        assert_eq!(v.feed(&loud), Voice::Silence);
        assert_eq!(v.feed(&loud), Voice::Start);
        // A short pause mid sentence does not end it.
        for _ in 0..10 {
            assert_eq!(v.feed(&quiet), Voice::Speaking);
        }
        assert_eq!(v.feed(&loud), Voice::Speaking);
        let mut ended = false;
        for _ in 0..40 {
            if v.feed(&quiet) == Voice::End {
                ended = true;
                break;
            }
        }
        assert!(ended);
    }
}
