//! Microphone in, model speech out (cpal), plus a WAV file stand-in for the mic.

use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use freedive_core::audio::{from_pcm16, to_mono, MicOut, MicPipeline, Resampler};
use freedive_core::engine::UserInput;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Tells the mic when the speaker is busy, so the model does not hear itself.
#[derive(Debug)]
pub struct Speaker {
    start: Instant,
    /// Milliseconds since `start` until which the speaker counts as busy.
    busy_until: AtomicU64,
}

impl Default for Speaker {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            busy_until: AtomicU64::new(0),
        }
    }
}

impl Speaker {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub fn busy(&self) -> bool {
        self.now_ms() < self.busy_until.load(Ordering::Relaxed)
    }

    fn mark(&self, tail: Duration) {
        self.busy_until
            .store(self.now_ms() + tail.as_millis() as u64, Ordering::Relaxed);
    }
}

fn forward(tx: &mpsc::Sender<UserInput>, o: MicOut) {
    // Called from audio threads, which must never block. A full queue drops audio.
    let _ = match o {
        MicOut::Audio(c) => tx.try_send(UserInput::Audio(c)),
        MicOut::End => tx.try_send(UserInput::AudioEnd),
    };
}

/// Streams the default microphone until `stop` is set.
pub fn start_mic(
    tx: mpsc::Sender<UserInput>,
    speaker: Arc<Speaker>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String>>();
    thread::Builder::new().name("mic".into()).spawn(move || {
        let open = || -> Result<(cpal::Stream, String)> {
            let host = cpal::default_host();
            let dev = host
                .default_input_device()
                .ok_or_else(|| anyhow!("no microphone found"))?;
            let cfg = dev.default_input_config().context("microphone config")?;
            let channels = cfg.channels() as usize;
            let rate = cfg.sample_rate();
            let mut pipe = MicPipeline::new(rate);
            let mut mono = Vec::new();
            let stream = dev
                .build_input_stream::<f32, _, _>(
                    cfg.config(),
                    move |data, _| {
                        mono.clear();
                        to_mono(data, channels, &mut mono);
                        pipe.push(&mono, speaker.busy(), &mut |o| forward(&tx, o));
                    },
                    |e| eprintln!("[mic] {e}"),
                    Some(Duration::from_secs(5)),
                )
                .context("opening the microphone (check microphone permission)")?;
            stream.play().context("starting the microphone")?;
            let name = dev.description().map(|d| d.to_string()).unwrap_or_default();
            Ok((stream, format!("{name} at {rate} Hz")))
        };
        match open() {
            Ok((stream, name)) => {
                let _ = ready_tx.send(Ok(name));
                while !stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(100));
                }
                drop(stream);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        }
    })?;
    let name = ready_rx
        .recv()
        .map_err(|_| anyhow!("microphone thread died"))??;
    eprintln!("listening on {name}");
    Ok(())
}

/// Plays a WAV file into the session as if it were spoken into the mic, in
/// real time, then a second of silence so the end of speech is detected.
pub fn start_wav(path: &Path, tx: mpsc::Sender<UserInput>, delay: Duration) -> Result<()> {
    let (rate, samples) = read_wav(&std::fs::read(path).context("reading the voice file")?)?;
    thread::Builder::new()
        .name("voice-file".into())
        .spawn(move || {
            thread::sleep(delay);
            let mut pipe = MicPipeline::new(rate);
            let piece = (rate / 50) as usize;
            let silence = vec![0.0f32; rate as usize];
            let start = Instant::now();
            for (i, chunk) in samples
                .chunks(piece)
                .chain(silence.chunks(piece))
                .enumerate()
            {
                pipe.push(chunk, false, &mut |o| forward(&tx, o));
                // Pace like a real microphone.
                let due = start + Duration::from_millis(20 * (i as u64 + 1));
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    thread::sleep(wait);
                }
            }
        })?;
    Ok(())
}

/// Mono samples from a 16 bit PCM WAV file.
pub fn read_wav(bytes: &[u8]) -> Result<(u32, Vec<f32>)> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        bail!("not a WAV file");
    }
    let mut pos = 12;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into()?) as usize;
        let body = bytes
            .get(pos + 8..(pos + 8 + len).min(bytes.len()))
            .ok_or_else(|| anyhow!("truncated WAV"))?;
        match id {
            b"fmt " if body.len() >= 16 => {
                let u16_at = |i: usize| u16::from_le_bytes([body[i], body[i + 1]]);
                let rate = u32::from_le_bytes(body[4..8].try_into()?);
                fmt = Some((u16_at(0), u16_at(2), rate, u16_at(14)));
            }
            b"data" => {
                let Some((format, channels, rate, bits)) = fmt else {
                    bail!("WAV data before format");
                };
                if format != 1 || bits != 16 {
                    bail!("only 16 bit PCM WAV is supported");
                }
                let pcm: Vec<i16> = body
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b))
                    .collect();
                let mut f = Vec::with_capacity(pcm.len());
                from_pcm16(&pcm, &mut f);
                let mut mono = Vec::with_capacity(f.len() / channels.max(1) as usize);
                to_mono(&f, channels as usize, &mut mono);
                return Ok((rate, mono));
            }
            _ => {}
        }
        // Chunks are padded to an even length.
        pos += 8 + len + (len & 1);
    }
    bail!("WAV has no data")
}

/// Plays model speech on the default output device.
pub struct Player {
    queue: Arc<Mutex<VecDeque<f32>>>,
    rate: u32,
    resamplers: Mutex<Option<(u32, Resampler)>>,
}

impl Player {
    pub fn start(speaker: Arc<Speaker>, stop: Arc<AtomicBool>) -> Result<Self> {
        let queue = Arc::new(Mutex::new(VecDeque::<f32>::new()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32>>();
        {
            let queue = queue.clone();
            thread::Builder::new()
                .name("speaker".into())
                .spawn(move || {
                    let open = || -> Result<(cpal::Stream, u32)> {
                        let dev = cpal::default_host()
                            .default_output_device()
                            .ok_or_else(|| anyhow!("no speaker found"))?;
                        let cfg = dev.default_output_config().context("speaker config")?;
                        let channels = cfg.channels() as usize;
                        let rate = cfg.sample_rate();
                        let stream = dev
                            .build_output_stream::<f32, _, _>(
                                cfg.config(),
                                move |out, _| {
                                    let mut q = queue.lock();
                                    let mut played = false;
                                    for frame in out.chunks_mut(channels) {
                                        let s = q.pop_front().unwrap_or(0.0);
                                        played |= s != 0.0;
                                        frame.fill(s);
                                    }
                                    if played {
                                        // Room echo outlasts the samples a little.
                                        speaker.mark(Duration::from_millis(300));
                                    }
                                },
                                |e| {
                                    // Underruns happen while the queue is empty between
                                    // replies and are inaudible, so they are not worth a line.
                                    let msg = e.to_string();
                                    if !msg.contains("underrun") {
                                        eprintln!("[speaker] {msg}");
                                    }
                                },
                                Some(Duration::from_secs(5)),
                            )
                            .context("opening the speaker")?;
                        stream.play().context("starting the speaker")?;
                        Ok((stream, rate))
                    };
                    match open() {
                        Ok((stream, rate)) => {
                            let _ = ready_tx.send(Ok(rate));
                            while !stop.load(Ordering::Acquire) {
                                thread::sleep(Duration::from_millis(100));
                            }
                            drop(stream);
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })?;
        }
        let rate = ready_rx
            .recv()
            .map_err(|_| anyhow!("speaker thread died"))??;
        Ok(Self {
            queue,
            rate,
            resamplers: Mutex::new(None),
        })
    }

    pub fn play(&self, pcm: &[i16], rate: u32) {
        let mut f = Vec::with_capacity(pcm.len());
        from_pcm16(pcm, &mut f);
        let mut out = Vec::with_capacity(f.len() * self.rate as usize / rate.max(1) as usize + 1);
        let mut r = self.resamplers.lock();
        if r.as_ref().is_none_or(|(from, _)| *from != rate) {
            *r = Some((rate, Resampler::new(rate, self.rate)));
        }
        if let Some((_, res)) = r.as_mut() {
            res.push(&f, &mut out);
        }
        self.queue.lock().extend(out);
    }

    /// Drops speech not yet played, when the model is cut off.
    pub fn clear(&self) {
        self.queue.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(channels: u16, rate: u32, pcm: &[i16]) -> Vec<u8> {
        let data: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut v = Vec::new();
        v.extend(b"RIFF");
        v.extend((36 + data.len() as u32).to_le_bytes());
        v.extend(b"WAVEfmt ");
        v.extend(16u32.to_le_bytes());
        v.extend(1u16.to_le_bytes());
        v.extend(channels.to_le_bytes());
        v.extend(rate.to_le_bytes());
        v.extend((rate * channels as u32 * 2).to_le_bytes());
        v.extend((channels * 2).to_le_bytes());
        v.extend(16u16.to_le_bytes());
        v.extend(b"data");
        v.extend((data.len() as u32).to_le_bytes());
        v.extend(data);
        v
    }

    #[test]
    fn reads_stereo_wav_as_mono() {
        let (rate, s) = read_wav(&wav(2, 22_050, &[i16::MAX, 0, 0, i16::MAX])).unwrap();
        assert_eq!(rate, 22_050);
        assert_eq!(s, vec![0.5, 0.5]);
    }

    #[test]
    fn rejects_other_files() {
        assert!(read_wav(b"not audio at all").is_err());
    }

    #[test]
    fn speaker_busy_window() {
        let s = Speaker::default();
        assert!(!s.busy());
        s.mark(Duration::from_secs(5));
        assert!(s.busy());
    }
}
