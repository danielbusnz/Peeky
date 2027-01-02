use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Latest RMS of the mic input, stored as `f32::to_bits()` so it can live in
/// an atomic for lock-free reads from the GTK overlay thread. Updated on every
/// cpal callback. Range is 0.0 (silence) to ~1.0 (clipping).
pub static AUDIO_LEVEL: AtomicU32 = AtomicU32::new(0);

use crate::tuning::{
    AUDIO_DEVICE_POLL_MS, AUDIO_POST_RELEASE_GRACE_MS, AUDIO_PREROLL_MS, AUDIO_STALL_MS,
};

/// Channel count of the PCM handed to the capture sender. Every input is
/// downmixed: Deepgram nova-3 (and most STT models) are mono-trained, and
/// multi-channel input degrades recognition on weak phonemes.
pub const CAPTURE_CHANNELS: u16 = 1;

type AudioError = Box<dyn std::error::Error + Send + Sync>;

/// Briefly open an audio input stream to trigger macOS microphone permission
/// prompt. The stream is opened for ~100ms then dropped. Safe to call even if
/// permission is already granted (just a no-op from the user's perspective).
#[cfg(target_os = "macos")]
pub fn trigger_mic_permission() {
    let host = cpal::default_host();
    let device = match host.default_input_device() {
        Some(d) => d,
        None => {
            eprintln!("[audio] no input device for permission trigger");
            return;
        }
    };
    let config = match device.default_input_config() {
        Ok(c) => c.config(),
        Err(e) => {
            eprintln!(
                "[audio] failed to get input config for permission trigger: {}",
                e
            );
            return;
        }
    };
    let stream = device.build_input_stream(
        &config,
        |_data: &[f32], _: &cpal::InputCallbackInfo| {},
        |err| eprintln!("[audio] permission trigger stream error: {}", err),
        None,
    );
    match stream {
        Ok(s) => {
            if let Err(e) = s.play() {
                eprintln!("[audio] permission trigger play failed: {}", e);
                return;
            }
            thread::sleep(Duration::from_millis(100));
            eprintln!("[startup] microphone permission check triggered");
        }
        Err(e) => {
            eprintln!("[audio] permission trigger stream build failed: {}", e);
        }
    }
}

/// Cold mic handle. Picked at startup on the main thread so device-enumeration
/// errors surface before any hotkey is held. `Mic::start()` opens the stream.
pub struct Mic {
    device: cpal::Device,
    /// The system default at pick time, which later changes are compared to.
    default_key: Option<String>,
}

impl Mic {
    /// Pick the input device and probe its default config. Panics with a
    /// clear message if no mic is available.
    pub fn init() -> Self {
        let default_key = default_input_key();
        let device = pick_input_device().unwrap_or_else(|e| panic!("{e}"));
        let config = device
            .default_input_config()
            .expect("no default input config");
        eprintln!(
            "[audio] mic found: {} ({}Hz, {}ch)",
            device_name(&device),
            config.sample_rate(),
            config.channels()
        );
        Mic {
            device,
            default_key,
        }
    }

    /// Start capturing 24/7 on a thread that owns the stream for the rest of
    /// the app's life. The thread also moves capture to the new device when the
    /// system default changes, and reopens a stream that stops delivering.
    ///
    /// Swaps happen between turns, so a press never waits on a device opening.
    ///
    /// Panics if the stream can't be opened at startup.
    pub fn start(self) -> LiveMic {
        let state = Arc::new(Mutex::new(MicState {
            current_tx: None,
            preroll: Preroll::new(0),
            active_stream: 0,
            sample_rate: 0,
            last_chunk: Instant::now(),
        }));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let state_thread = state.clone();
        thread::spawn(move || {
            let stream = match open_stream(&self.device, &state_thread, 1) {
                Ok((stream, sample_rate)) => {
                    activate(&state_thread, 1, sample_rate);
                    let _ = ready_tx.send(Ok(()));
                    stream
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            follow_input_device(stream, self.default_key, &state_thread);
        });
        ready_rx
            .recv()
            .expect("mic thread died at startup")
            .expect("failed to open input stream");
        eprintln!(
            "[audio] cpal stream warmed up, {}ms pre-roll buffer active",
            AUDIO_PREROLL_MS
        );
        LiveMic { state }
    }
}

/// Keep the capture stream on the right device, forever. Polls because cpal
/// reports neither event: it has no default-changed notification, and on macOS
/// it swallows the disconnect of the default device and just pauses the stream.
fn follow_input_device(
    mut stream: cpal::Stream,
    mut current_key: Option<String>,
    state: &Arc<Mutex<MicState>>,
) {
    let mut stream_id = 1;
    let mut last_error = String::new();
    let mut last_key = current_key.clone();
    loop {
        thread::sleep(Duration::from_millis(AUDIO_DEVICE_POLL_MS));
        let key = default_input_key();
        // Bluetooth bounces the default back and forth while it connects, so
        // only follow a change that holds for two polls.
        let settled = key == last_key;
        last_key.clone_from(&key);
        let changed = settled && key.is_some() && key != current_key;
        let stalled = lock(state).last_chunk.elapsed() >= Duration::from_millis(AUDIO_STALL_MS);
        if !changed && !stalled {
            continue;
        }

        stream_id += 1;
        let opened = pick_input_device().and_then(|device| {
            let (stream, sample_rate) = open_stream(&device, state, stream_id)?;
            Ok((stream, sample_rate, device_name(&device)))
        });
        match opened {
            Ok((new_stream, sample_rate, name)) => {
                while !activate(state, stream_id, sample_rate) {
                    thread::sleep(Duration::from_millis(20));
                }
                drop(std::mem::replace(&mut stream, new_stream));
                if key.is_some() {
                    current_key = key;
                }
                last_error.clear();
                let why = if changed {
                    "default input changed"
                } else {
                    "input stopped"
                };
                eprintln!("[audio] {why}, now using: {name} ({sample_rate}Hz)");
            }
            // The old stream stays in place and the next poll tries again.
            // Logged once per distinct error, not once per poll.
            Err(e) => {
                let e = e.to_string();
                if e != last_error {
                    eprintln!("[audio] couldn't switch input device: {e}");
                    last_error = e;
                }
            }
        }
    }
}

/// Open and start a capture stream on `device`, returning it with its sample
/// rate. Its samples are dropped until `activate` makes `stream_id` current.
fn open_stream(
    device: &cpal::Device,
    state: &Arc<Mutex<MicState>>,
    stream_id: u64,
) -> Result<(cpal::Stream, u32), AudioError> {
    let supported_config = device.default_input_config()?;
    let sample_format = supported_config.sample_format();
    let config = supported_config.config();
    let input_channels = config.channels;

    let err_cb = |err| eprintln!("audio stream error: {}", err);

    // cpal demands a closure typed for the hardware's native sample
    // format. Some devices (Arctis Nova, ALSA hw:) only deliver I16;
    // others deliver F32, and some ALSA cards report I32. Branch and
    // produce a unified i16 PCM stream for Deepgram either way.
    let stream = match sample_format {
        cpal::SampleFormat::F32 => {
            let state_cb = state.clone();
            device.build_input_stream(
                &config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    let rms = if data.is_empty() {
                        0.0
                    } else {
                        (data.iter().map(|&s| s * s).sum::<f32>() / data.len() as f32).sqrt()
                    };
                    let samples: Vec<i16> = if input_channels <= 1 {
                        data.iter()
                            .map(|&s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
                            .collect()
                    } else {
                        data.chunks(input_channels as usize)
                            .map(|frame| {
                                let avg = frame.iter().sum::<f32>() / frame.len() as f32;
                                (avg.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
                            })
                            .collect()
                    };
                    route_samples(&state_cb, stream_id, rms, samples);
                },
                err_cb,
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let state_cb = state.clone();
            device.build_input_stream(
                &config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    let scale = i16::MAX as f32;
                    let rms = if data.is_empty() {
                        0.0
                    } else {
                        let sum_sq: f32 = data
                            .iter()
                            .map(|&s| {
                                let f = s as f32 / scale;
                                f * f
                            })
                            .sum();
                        (sum_sq / data.len() as f32).sqrt()
                    };
                    let samples: Vec<i16> = if input_channels <= 1 {
                        data.to_vec()
                    } else {
                        data.chunks(input_channels as usize)
                            .map(|frame| {
                                let sum: i32 = frame.iter().map(|&s| s as i32).sum();
                                (sum / frame.len() as i32) as i16
                            })
                            .collect()
                    };
                    route_samples(&state_cb, stream_id, rms, samples);
                },
                err_cb,
                None,
            )
        }
        cpal::SampleFormat::I32 => {
            let state_cb = state.clone();
            device.build_input_stream(
                &config,
                move |data: &[i32], _: &cpal::InputCallbackInfo| {
                    let scale = i32::MAX as f32;
                    let rms = if data.is_empty() {
                        0.0
                    } else {
                        let sum_sq: f32 = data
                            .iter()
                            .map(|&s| {
                                let f = s as f32 / scale;
                                f * f
                            })
                            .sum();
                        (sum_sq / data.len() as f32).sqrt()
                    };
                    // Narrow 32-bit samples to i16 PCM (>> 16); downmix sums
                    // in i64 so the multi-channel average can't overflow.
                    let samples: Vec<i16> = if input_channels <= 1 {
                        data.iter().map(|&s| (s >> 16) as i16).collect()
                    } else {
                        data.chunks(input_channels as usize)
                            .map(|frame| {
                                let sum: i64 = frame.iter().map(|&s| s as i64).sum();
                                ((sum / frame.len() as i64) >> 16) as i16
                            })
                            .collect()
                    };
                    route_samples(&state_cb, stream_id, rms, samples);
                },
                err_cb,
                None,
            )
        }
        other => return Err(format!("unsupported cpal sample format: {other:?}").into()),
    }?;
    stream.play()?;
    Ok((stream, config.sample_rate))
}

/// Per-callback routing: forward to the active sender if one is installed,
/// otherwise tail-buffer into the preroll ring. Ignores any stream but the
/// active one, since two are open for a moment during a device swap.
fn route_samples(state: &Mutex<MicState>, stream_id: u64, rms: f32, samples: Vec<i16>) {
    let mut s = lock(state);
    if stream_id != s.active_stream {
        return;
    }
    s.last_chunk = Instant::now();
    AUDIO_LEVEL.store(rms.to_bits(), Ordering::Relaxed);
    if let Some(tx) = s.current_tx.as_ref() {
        let _ = tx.send(samples);
    } else {
        s.preroll.push(samples);
    }
}

/// Make `stream_id` the stream whose samples count. Refused (false) while a
/// capture is running: its sample rate was already declared to the STT.
fn activate(state: &Mutex<MicState>, stream_id: u64, sample_rate: u32) -> bool {
    let mut s = lock(state);
    if s.current_tx.is_some() {
        return false;
    }
    s.active_stream = stream_id;
    s.sample_rate = sample_rate;
    s.last_chunk = Instant::now();
    s.preroll = Preroll::new(sample_rate as usize * AUDIO_PREROLL_MS as usize / 1000);
    true
}

fn lock(state: &Mutex<MicState>) -> MutexGuard<'_, MicState> {
    // reason: nothing panics while holding this lock, so it can't be poisoned.
    state.lock().unwrap()
}

/// State shared between the cpal audio thread, the device-following thread and
/// the voice thread. One Mutex covers it all so the press-time "flush preroll
/// AND install tx" transition is atomic, and so a device swap can't land between
/// reading the sample rate and installing the sender.
struct MicState {
    current_tx: Option<UnboundedSender<Vec<i16>>>,
    preroll: Preroll,
    active_stream: u64,
    sample_rate: u32,
    /// When the active stream last delivered audio. A live stream delivers
    /// even in silence, so a gap means it died.
    last_chunk: Instant,
}

/// Fixed-budget ring buffer of audio chunks, evicting the oldest chunk
/// whenever the total sample count exceeds `max_samples`.
struct Preroll {
    chunks: VecDeque<Vec<i16>>,
    total_samples: usize,
    max_samples: usize,
    warmed_once: bool,
}

impl Preroll {
    fn new(max_samples: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            total_samples: 0,
            max_samples,
            warmed_once: false,
        }
    }

    fn push(&mut self, samples: Vec<i16>) {
        self.total_samples += samples.len();
        self.chunks.push_back(samples);
        while self.total_samples > self.max_samples {
            match self.chunks.pop_front() {
                Some(removed) => self.total_samples -= removed.len(),
                None => break,
            }
        }
        if !self.warmed_once && self.total_samples >= self.max_samples {
            self.warmed_once = true;
            eprintln!(
                "[audio] preroll filled to capacity ({} samples across {} chunks)",
                self.total_samples,
                self.chunks.len()
            );
        }
    }
}

/// Hot mic: a cpal stream is running 24/7 in the background. Per turn,
/// `start_capture` makes it forward chunks to a sender and `finish_capture`
/// stops it once the hotkey is released.
pub struct LiveMic {
    state: Arc<Mutex<MicState>>,
}

impl LiveMic {
    /// Flush the pre-roll buffer into `tx` and install `tx` as the active
    /// forwarding target. Returns the sample rate of what `tx` will receive,
    /// which holds until `finish_capture`.
    ///
    /// The flush + install are atomic under the state Mutex so cpal can't
    /// drop a chunk between the two steps.
    pub fn start_capture(&self, tx: UnboundedSender<Vec<i16>>) -> u32 {
        let mut s = lock(&self.state);
        let sample_rate = s.sample_rate;
        let preroll_chunks = s.preroll.chunks.len();
        let preroll_samples = s.preroll.total_samples;
        for chunk in s.preroll.chunks.drain(..) {
            let _ = tx.send(chunk);
        }
        s.preroll.total_samples = 0;
        s.current_tx = Some(tx);
        drop(s);
        let preroll_ms = preroll_samples
            .checked_div(sample_rate as usize / 1000)
            .unwrap_or(0);
        eprintln!(
            "[audio] forwarding to STT (flushed {} pre-roll chunks, {} samples, ~{}ms)...",
            preroll_chunks, preroll_samples, preroll_ms
        );
        sample_rate
    }

    /// Wait for the hotkey to release, then drop the sender (which closes the
    /// downstream channel and triggers Deepgram's Strategy B return path).
    /// Returns when the key came up, before the post-release grace.
    pub fn finish_capture(&self) -> Instant {
        while crate::hotkey::is_recording() {
            thread::sleep(Duration::from_millis(1));
        }
        let released = Instant::now();
        // See AUDIO_POST_RELEASE_GRACE_MS docs for the why.
        thread::sleep(Duration::from_millis(AUDIO_POST_RELEASE_GRACE_MS));
        lock(&self.state).current_tx = None;
        eprintln!(
            "[audio] forwarding stopped ({}ms post-release grace included)",
            AUDIO_POST_RELEASE_GRACE_MS
        );
        released
    }
}

fn device_name(device: &cpal::Device) -> String {
    #[allow(deprecated)]
    device.name().unwrap_or_else(|_| "<unknown>".to_string())
}

/// Identifies the system's current default input. None when it can't be read,
/// or when `PEEKY_INPUT_DEVICE` pins the choice and the default is irrelevant.
///
/// Linux asks pulse/pipewire, since ALSA's own default never changes name.
fn default_input_key() -> Option<String> {
    if std::env::var_os("PEEKY_INPUT_DEVICE").is_some() {
        return None;
    }
    if cfg!(target_os = "linux") {
        return default_source_name();
    }
    let id = cpal::default_host().default_input_device()?.id().ok()?;
    Some(id.to_string())
}

/// Find the input device we want to capture from.
///
/// Selection order:
///   1. `PEEKY_INPUT_DEVICE` env var: case-insensitive substring match
///      against device names. Manual override for edge cases (multi-DEV
///      cards, weird routings).
///   2. Auto-detect via `pactl`: query pipewire/pulse's default source,
///      read its `alsa.id`, then pick the matching `front:CARD=<id>` or
///      `hw:CARD=<id>` cpal device. Skips pipewire's resampling/wrapping
///      and gives you the mic's native format. Auto-follows the user's
///      system default source.
///   3. The "pulse" or "pipewire" virtual device. Always works, but may
///      resample and channel-duplicate.
///   4. cpal's default input.
///
/// Steps 2 and 3 are Linux only. Elsewhere the default input already is the
/// user's choice, and enumerating would open every device just to list it.
///
/// Run `cargo run --example list_audio_devices` to see what your system
/// exposes if you need to set the env var manually.
fn pick_input_device() -> Result<cpal::Device, AudioError> {
    let host = cpal::default_host();

    if let Ok(wanted) = std::env::var("PEEKY_INPUT_DEVICE") {
        let needle = wanted.to_lowercase();
        let matched = host.input_devices()?.find(|d| {
            #[allow(deprecated)]
            d.name()
                .map(|n| n.to_lowercase().contains(&needle))
                .unwrap_or(false)
        });
        if let Some(d) = matched {
            #[allow(deprecated)]
            let name = d.name().unwrap_or_else(|_| "<unknown>".into());
            eprintln!("[audio] PEEKY_INPUT_DEVICE='{}' matched {}", wanted, name);
            return Ok(d);
        }
        eprintln!(
            "[audio] PEEKY_INPUT_DEVICE='{}' matched nothing, falling back",
            wanted
        );
    }

    if !cfg!(target_os = "linux") {
        return host
            .default_input_device()
            .ok_or_else(|| "no input device available".into());
    }

    if let Some(card_id) = default_source_alsa_card_id() {
        let needle = format!("CARD={}", card_id);
        let matched = host.input_devices()?.find(|d| {
            #[allow(deprecated)]
            d.name()
                .map(|n| (n.starts_with("front:") || n.starts_with("hw:")) && n.contains(&needle))
                .unwrap_or(false)
        });
        if let Some(d) = matched {
            #[allow(deprecated)]
            let name = d.name().unwrap_or_else(|_| "<unknown>".into());
            eprintln!(
                "[audio] auto-detected default source (alsa.id={}) → {}",
                card_id, name
            );
            return Ok(d);
        }
        eprintln!(
            "[audio] pactl reports alsa.id={} but no matching cpal front:/hw: device, falling back",
            card_id
        );
    }

    let picked = host
        .input_devices()?
        .find(|d| {
            #[allow(deprecated)]
            d.name()
                .map(|n| n == "pulse" || n == "pipewire")
                .unwrap_or(false)
        })
        .or_else(|| host.default_input_device());
    picked.ok_or_else(|| "no input device available".into())
}

/// Name of pipewire/pulse's current default source. None if pactl is missing.
fn default_source_name() -> Option<String> {
    let info = Command::new("pactl").arg("info").output().ok()?;
    if !info.status.success() {
        return None;
    }
    String::from_utf8_lossy(&info.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("Default Source: ").map(str::to_string))
}

/// Ask pactl for the ALSA card id (e.g. "Wireless") backing pipewire/pulse's
/// current default source. Returns None if pactl is missing, the default
/// source has no ALSA backing (Bluetooth, virtual), or output parsing fails.
fn default_source_alsa_card_id() -> Option<String> {
    let default_source = default_source_name()?;

    let sources = Command::new("pactl")
        .args(["list", "sources"])
        .output()
        .ok()?;
    if !sources.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&sources.stdout);

    // Walk source blocks; capture alsa.id from the block whose Name matches.
    let mut in_target_block = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Source #") {
            in_target_block = false;
            continue;
        }
        if let Some(name) = trimmed.strip_prefix("Name: ") {
            in_target_block = name == default_source;
            continue;
        }
        if in_target_block && let Some(rest) = trimmed.strip_prefix("alsa.id = ") {
            return Some(rest.trim_matches('"').to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_mic(sample_rate: u32) -> LiveMic {
        let state = Mutex::new(MicState {
            current_tx: None,
            preroll: Preroll::new(0),
            active_stream: 0,
            sample_rate: 0,
            last_chunk: Instant::now(),
        });
        assert!(activate(&state, 1, sample_rate));
        LiveMic {
            state: Arc::new(state),
        }
    }

    #[test]
    fn swap_waits_for_the_running_capture() {
        let mic = live_mic(48_000);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(mic.start_capture(tx), 48_000);

        assert!(!activate(&mic.state, 2, 24_000));
        route_samples(&mic.state, 1, 0.0, vec![1]);
        route_samples(&mic.state, 2, 0.0, vec![2]);
        assert_eq!(rx.try_recv().unwrap(), vec![1]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn capture_after_a_swap_uses_only_the_new_device() {
        let mic = live_mic(48_000);
        assert!(activate(&mic.state, 2, 24_000));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(mic.start_capture(tx), 24_000);
        route_samples(&mic.state, 1, 0.0, vec![1]);
        route_samples(&mic.state, 2, 0.0, vec![2]);
        assert_eq!(rx.try_recv().unwrap(), vec![2]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_replaced_stream_does_not_hide_a_stall() {
        let mic = live_mic(48_000);
        let before = lock(&mic.state).last_chunk;
        route_samples(&mic.state, 7, 0.0, vec![1]);
        assert_eq!(lock(&mic.state).last_chunk, before);
        route_samples(&mic.state, 1, 0.0, vec![1]);
        assert!(lock(&mic.state).last_chunk > before);
    }
}
