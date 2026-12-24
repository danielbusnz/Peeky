//! Central registry of tunable knobs. Change a number, recompile, see
//! the effect on latency or correctness. Structural constants (URLs,
//! model IDs, header names) live near their code; only behavior dials
//! live here. All times in milliseconds unless noted.

// ────── audio capture ──────

/// Audio captured before press is buffered in this ring; flushed on
/// press so the first syllable isn't missed.
/// ↑ catches more leading audio (good for fast talkers). costs memory.
/// ↓ less leading audio captured. 0 = nothing buffered before press.
pub const AUDIO_PREROLL_MS: u64 = 0;

/// How long to keep forwarding audio to Deepgram after release.
/// ↑ more reliable last-syllable capture. adds latency.
/// ↓ faster EOS to Deepgram. risks clipping the final word.
pub const AUDIO_POST_RELEASE_GRACE_MS: u64 = 200;

/// How often to check whether the system's default mic changed. A change is
/// followed once two checks in a row agree on it.
/// ↑ less background work (Linux spawns pactl each time). slower to follow.
/// ↓ picks up new headphones sooner.
pub const AUDIO_DEVICE_POLL_MS: u64 = 1_000;

/// Treat a mic or speaker stream as dead after this long without a callback.
/// ↑ tolerates slow devices (Bluetooth takes a moment to start).
/// ↓ recovers sooner from a disconnect. risks reopening a healthy stream.
pub const AUDIO_STALL_MS: u64 = 3_000;

/// Shortest hold that gets a spoken reply when no words were heard. A quicker
/// tap is an accident or the user silencing Peeky.
/// ↑ fewer replies to stray taps. more short presses end in silence.
/// ↓ explains shorter presses. risks talking back to a tap.
pub const NO_SPEECH_MIN_HOLD_MS: u64 = 200;

// ────── STT ──────

/// After Deepgram sends a non-empty FINAL, wait this long for any
/// additional FINALs before returning.
/// ↑ catches multi-segment utterances (pauses, "Hello. My name is X").
/// ↓ faster transcript return. risks truncating split utterances.
pub const STT_QUIESCENCE_MS: u64 = 150;

// ────── TTS first-flush ──────

/// Min chars before the eager flush accepts a comma/semicolon/colon
/// as a flush point (instead of waiting for . ! ?).
/// ↑ only flushes on longer opening clauses (smoother prosody).
/// ↓ catches shorter clauses like "Hi there," (faster first audio).
pub const TTS_FIRST_FLUSH_MIN_CHARS: usize = 12;

/// Longest wait for a spoken error to finish playing before the turn loop
/// resumes. Only a stuck audio device reaches it.
/// ↑ longer error lines play in full. a stuck device blocks the loop longer.
/// ↓ recovers sooner from a stuck device. risks cutting the line off.
pub const ERROR_SPEECH_DRAIN_MS: u64 = 10_000;

// ────── routelet classifier ──────

/// Minimum routelet confidence required to accept its prediction on-device.
/// Below this the turn falls back to the Claude classifier for a second opinion.
///
/// Set high on purpose. routelet's max-softmax saturates near 0.98 for almost
/// everything, including garbled/out-of-distribution input, so a low gate never
/// fired (see the deferral analysis in routelet/report). At 0.55 it deferred ~0%
/// of OOD probes; at 0.95 it catches a meaningful share of them while deferring
/// only ~1 to 2% of real in-distribution commands.
/// ↑ defers more turns to Claude (catches more OOD, adds latency and cost).
/// ↓ keeps more turns on-device (faster, but the gate stops catching OOD).
pub const ROUTELET_CONFIDENCE_THRESHOLD: f32 = 0.95;

/// Max distillation samples drained and POSTed in one uploader wakeup.
/// ↑ fewer wakeups under bursty use. larger transient batch if the proxy is slow.
/// ↓ steadier trickle of small requests. more task wakeups.
pub const ROUTELET_UPLOAD_BATCH_MAX: usize = 32;

/// Seconds to retire a proxy-minted STT/TTS token before its real TTL, so a
/// turn never opens a stream with a token that expires mid-flight. The proxy
/// mints 3600s tokens, so the cache effectively lasts a session minus this.
/// ↑ re-mints sooner (safer against clock skew and long turns, more mints).
/// ↓ squeezes more reuse out of each token (fewer mints, tighter expiry race).
pub const PROXY_TOKEN_REFRESH_MARGIN_SECS: u64 = 120;

// ────── Claude agent loop ──────

/// Hard cap on agent loop iterations per turn.
/// ↑ allows longer multi-step plans. risks runaway token burn.
/// ↓ tighter cost ceiling. may truncate legitimate chains.
pub const AGENT_MAX_STEPS: usize = 10;

/// Wait between firing a tool action and capturing the next screenshot.
/// Lets the UI repaint, animations settle.
/// ↑ more reliable screenshots after UI changes. step latency tax.
/// ↓ faster step-to-step. risks capturing pre-animation state.
pub const AGENT_SETTLE_MS: u64 = 600;

/// Max screenshots kept inline in messages history. Older ones get
/// their image bytes stripped.
/// ↑ more visual context across steps. bigger requests.
/// ↓ tighter request bodies. less long-range visual memory.
pub const AGENT_KEEP_RECENT_SCREENSHOTS: usize = 3;

// ────── Claude integration path ──────

/// Max integration tool dispatches per turn before a forced spoken summary.
/// Lets chains like spotlight_search → finder_open complete in one turn.
/// ↑ longer chains finish. each extra call adds a model round-trip (~1s)
///   before speech starts.
/// ↓ snappier turns. multi-tool requests get narrated, not finished.
pub const INTEGRATION_MAX_TOOL_CALLS: usize = 3;

// ────── Drawing on the screen ──────

/// Output token cap for one drawing. A mark is roughly 50 to 150 tokens.
/// ↑ room for detailed pictures. a rambling reply takes longer to finish.
/// ↓ cheaper. pictures can lose their last marks.
pub const DRAW_MAX_TOKENS: u32 = 4000;

/// Pencil speed, in logical pixels per second.
/// ↑ drawings finish sooner. harder to follow the pencil.
/// ↓ more deliberate. simple marks feel slow.
pub const INK_SPEED: f64 = 1000.0;

/// Longest the pencil may take for everything waiting to be drawn. Big
/// drawings speed up to fit.
/// ↑ big drawings stay watchable. the user waits longer for them.
/// ↓ big drawings appear almost at once.
pub const INK_MAX_DRAW_SECS: f64 = 5.0;

/// How long the cursor rests at the end of a stroke before going back to the
/// mouse. Also bridges the gap while the next mark is still streaming.
/// ↑ no flying off between marks. slower to follow the mouse again.
/// ↓ returns sooner. may bounce between marks.
pub const INK_PEN_REST_MS: u64 = 1200;

/// How long a finished drawing stays before it fades.
/// ↑ more time to talk about it. clutters the screen until cleared by voice.
/// ↓ cleans up sooner. may vanish while still needed.
pub const INK_HOLD_MS: u64 = 30_000;

/// Fade-out time.
/// ↑ gentler exit. repaints the drawing's area for longer.
/// ↓ snappier. can look like a glitch.
pub const INK_FADE_MS: u64 = 1200;

// ────── Working context (Tier 0) ──────

/// Recent voice turns kept verbatim in the live working context and replayed
/// into chat/agent requests.
/// ↑ better in-conversation recall. more tokens + latency per turn.
/// ↓ leaner requests. shorter conversational memory.
pub const WORKING_CONTEXT_RECENT_TURNS: usize = 6;

/// Turn count that triggers compaction: once `recent` exceeds this, the turns
/// older than RECENT_TURNS are folded into the running summary off the hot
/// path. Kept above RECENT_TURNS for hysteresis, so it does not compact every
/// turn.
/// ↑ compact less often. larger peak request before it kicks in.
/// ↓ compact sooner. more frequent summarizer calls.
pub const WORKING_CONTEXT_COMPACT_AT: usize = 10;
