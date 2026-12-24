//! Speaker output side: holds the rodio DeviceSink open across turns so each
//! one doesn't pay the ~10-30ms cost of negotiating with the OS audio system.
//! Hand out a fresh `Player` per turn via `new_player()` (cheap; just wires up
//! to the existing sink's mixer).
//!
//! Must be initialized on the thread that will own it (rodio's internals may
//! not be Send).

use crate::tuning::AUDIO_STALL_MS;
use cpal::traits::{DeviceTrait, HostTrait};
use rodio::Source;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Long-lived speaker handle. Holds an open rodio DeviceSink; per-turn
/// callers attach a fresh Player to it.
pub struct AudioOutput {
    speaker: Speaker,
    /// PCM channel count expected by `new_player()`. Matches Cartesia's
    /// stream output format.
    pub channels: std::num::NonZeroU16,
    /// PCM sample rate in Hz. Matches Cartesia's stream output format.
    pub sample_rate: std::num::NonZeroU32,
}

impl AudioOutput {
    /// Opens the default output device. Must be called on the thread that
    /// will own the AudioOutput for the rest of the process (rodio
    /// internals may not be Send).
    pub fn init() -> Result<Self, Box<dyn std::error::Error>> {
        let speaker = Speaker::open()?;
        eprintln!("[audio] output sink opened");
        Ok(AudioOutput {
            speaker,
            channels: std::num::NonZeroU16::new(crate::providers::tts_cartesia::STREAM_CHANNELS)
                .expect("STREAM_CHANNELS must be non-zero"),
            sample_rate: std::num::NonZeroU32::new(
                crate::providers::tts_cartesia::STREAM_SAMPLE_RATE,
            )
            .expect("STREAM_SAMPLE_RATE must be non-zero"),
        })
    }

    /// Reopen the sink if the system default moved to another device or the
    /// open one died. Call while the user is still talking: it can take tens
    /// of ms, and anything playing through the old sink is cut off.
    pub fn follow_default(&mut self) {
        let default_key = default_output_key();
        let changed = default_key.is_some() && default_key != self.speaker.default_key;
        if !changed && !self.speaker.stalled() {
            return;
        }
        match Speaker::open() {
            Ok(speaker) => {
                self.speaker = speaker;
                eprintln!("[audio] output sink reopened on the current default device");
            }
            Err(e) => eprintln!("[audio] couldn't reopen output: {e}"),
        }
    }

    /// Fresh Player wired into the cached sink's mixer. Cheap;
    /// `Speaker::open()` already paid for the OS handshake.
    pub fn new_player(&self) -> rodio::Player {
        rodio::Player::connect_new(self.speaker.sink.mixer())
    }
}

/// One open output stream, with what's needed to tell it should be replaced.
struct Speaker {
    sink: rodio::MixerDeviceSink,
    default_key: Option<String>,
    opened: Instant,
    /// Ms after `opened` that the OS last pulled samples. On macOS, cpal pauses
    /// the stream when its device disconnects and reports no error, so a
    /// heartbeat is the only way to notice.
    last_pull_ms: Arc<AtomicU64>,
}

impl Speaker {
    fn open() -> Result<Self, Box<dyn std::error::Error>> {
        let default_key = default_output_key();
        let mut sink = rodio::DeviceSinkBuilder::open_default_sink()
            .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?;
        sink.log_on_drop(false);

        let opened = Instant::now();
        let last_pull_ms = Arc::new(AtomicU64::new(0));
        let heartbeat = last_pull_ms.clone();
        sink.mixer().add(
            rodio::source::Zero::new(sink.config().channel_count(), sink.config().sample_rate())
                .periodic_access(Duration::from_millis(100), move |_| {
                    heartbeat.store(opened.elapsed().as_millis() as u64, Ordering::Relaxed);
                }),
        );
        Ok(Speaker {
            sink,
            default_key,
            opened,
            last_pull_ms,
        })
    }

    fn stalled(&self) -> bool {
        let last_pull = Duration::from_millis(self.last_pull_ms.load(Ordering::Relaxed));
        self.opened.elapsed().saturating_sub(last_pull) >= Duration::from_millis(AUDIO_STALL_MS)
    }
}

fn default_output_key() -> Option<String> {
    let id = cpal::default_host().default_output_device()?.id().ok()?;
    Some(id.to_string())
}
