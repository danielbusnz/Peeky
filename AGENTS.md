# Peeky Agent Guide

Orientation and rules for humans and agents working in this repo. The first half maps the codebase (what it is, how a voice turn flows, where things live). The second half is the working rules. If you use an agent, run it from the repo root so it picks this file up automatically.

## Overview

Peeky is a voice-controlled AI cursor for Linux, written in Rust. Hold a push-to-talk hotkey, say something, release. The transcript is classified into one of five intents (or matched as a drawing request), the matching path runs, and the reply streams back as speech (and, when relevant, the cursor moves or a real click/type fires).

A single voice turn flows like this:

1. **Hotkey** (`peeky/src/hotkey/`) flips a global `RECORDING` atomic. On Hyprland, `bind`/`bindr` send `SIGUSR1` (press) / `SIGUSR2` (release) to the process; a signal-hook listener thread flips the flag. Other platforms use the `global-hotkey` crate polled from the winit loop.
2. **Audio capture** (`peeky/src/audio/input.rs`) holds a persistent `cpal` mic stream and forwards PCM to the STT channel while the key is held, with a pre-roll ring and a post-release grace window. The thread that owns the stream moves it when the system default mic changes.
3. **STT** (`peeky/src/providers/stt_deepgram.rs`) streams PCM over a Deepgram websocket and returns the final transcript on release, after a short quiescence wait for multi-segment utterances.
4. **Classify** (hybrid cascade). An exact-match keyword allowlist (`peeky/src/intent.rs`) catches bare transport commands ("play", "skip") sub-millisecond. Otherwise the on-device routelet classifier (`peeky/src/routelet/`) runs (~5-30ms) and returns an intent with a confidence; a confident, non-`none` result is used directly. Only a low-confidence or `none` (reject) result falls through to the LLM classifier (`peeky/src/providers/claude/classifier.rs`), a forced-tool Claude call spawned in parallel with the screenshot capture so its latency is mostly hidden.
5. **Dispatch** (`peeky/src/orchestrator.rs`) routes to one of six paths, all under `peeky/src/providers/claude/`: `find_action`, `integration`, `chat`, `memory`, `agent`, `draw`.
6. **TTS** (`peeky/src/providers/tts_cartesia.rs`). Claude deltas are split into sentences and streamed to Cartesia, which synthesizes PCM into the `rodio` sink. The first flush is permissive (fast first audio); later flushes are strict (natural prosody).
7. **Barge-in** (`peeky/src/barge_in.rs`). A watchdog polls the hotkey; a re-press mid-turn cancels the in-flight Claude and Cartesia streams so the next turn starts clean.

`peeky/src/orchestrator.rs` is the core loop: one voice turn per iteration. Start there.

## Architecture

**Workspace** (`Cargo.toml`). Three Rust members: `peeky` (the agent binary plus its library), `demos` (hand-run dev tools and benchmarks), and `console/src-tauri` (the Tauri desktop GUI: onboarding, sign-in, settings). The `proxy/` directory is **not** a workspace member: it is a TypeScript Cloudflare Worker.

**The `peeky` crate** splits into `lib.rs` (every subsystem exposed as a public module) and a thin `main.rs`, so the out-of-tree `demos` crate builds against the same modules. Default feature is `hyprland`; the winit/X11 path builds with `--no-default-features`.

**Platform-backend pattern.** Several subsystems (`hotkey/`, `input/`, `desktop/`, `screenshot/`, `mouse_position/`, `ai_cursor/`) share one shape: a `mod.rs` facade, a `backend.rs` trait, and per-OS implementations (`hyprland.rs`, `macos.rs`, `windows.rs`, `crossplatform.rs`/`winit.rs`) selected by feature flags. When adding a platform capability, add it to the trait and implement it in every backend.

**Sibling crates and services:**

- **console** (`console/src-tauri/`): Tauri 2 desktop GUI. Frontend pages under `console/ui/` (`onboarding/` one-time setup, `settings/` the signed-in surface, `shared/`, `icons/`). First-run onboarding collects an invite code or the user's own API keys (stored in the OS keychain), requests macOS TCC permissions, then spawns the `peeky` binary as a child with the right env. If `~/.config/peeky/onboarded` exists, it spawns silently and exits. Also hosts GitHub sign-in and (soon) the settings/integrations surface.
- **proxy** (`proxy/src/index.ts`): the Cloudflare Worker that holds the real API keys and enforces per-tier usage caps. Deployed with Wrangler. See routes below.

## API Proxy

The app ships without API keys. By default every provider call routes through the Worker, which holds the secrets and meters usage against a per-UTC-day budget. The tier is resolved per request: an invite code (`x-peeky-invite-code`) is the demo tier, else a valid session token (`Authorization: Bearer`) is the account tier for signed-in users, else the anonymous trial tier. Each Claude request is charged a flat estimate sized for Haiku; a completed reply from a pricier model (drawings use Sonnet) is also charged for what it used beyond that (`proxy/src/model_cost.ts`, prices in `constants.ts`). When the trial budget is spent the agent speaks an upgrade prompt and opens GitHub sign-in in the browser (`peeky/src/upgrade.rs`); a successful login writes the session token the agent reads on its next turn, no restart. Each provider can be pointed straight at its upstream with an `PEEKY_*_DIRECT=1` env var plus the matching key (see "Use your own API keys" in the README).

| Route | Method | Upstream | Purpose |
| --- | --- | --- | --- |
| `/v1/anthropic/messages` | POST | Anthropic Messages API | Full SSE proxy for Claude; enforces daily token caps |
| `/v1/deepgram/token` | POST | Deepgram | Mints a short-lived STT token; client opens the websocket directly |
| `/v1/cartesia/token` | POST | Cartesia | Mints a short-lived TTS token; client connects directly |
| `/v1/invite/verify` | POST | KV | Validates an invite code (exists, not expired, device slot free) |
| `/v1/routelet/sample` | POST | R2 | Stores one redacted distillation sample (opt-in telemetry, no metering) |
| `/auth/github/start` | GET | none | Stashes `state` in KV, 302s to GitHub OAuth |
| `/auth/github/callback` | GET | GitHub | Exchanges the code, upserts the user in D1, parks an peeky JWT under `state` |
| `/auth/github/session` | GET | KV | Poll target: returns `pending`, or the JWT once the callback lands (single-use) |
| `/v1/account/me` | GET | D1 | The signed-in user's live plan and email (console billing card) |
| `/v1/billing/checkout` | POST | Stripe | Checkout Session for the monthly plan with a 7-day trial; returns the hosted URL |
| `/v1/billing/portal` | POST | Stripe | Customer portal session for subscribers; returns the hosted URL |
| `/v1/billing/webhook` | POST | Stripe -> us | Signature-verified subscription events; flips `subscription_tier` in D1 |
| `OPTIONS *` | OPTIONS | none | CORS preflight |

Deepgram and Cartesia never sit on the data path: the Worker only mints a token, then the client streams to them directly. Worker secrets: `ANTHROPIC_API_KEY`, `DEEPGRAM_API_KEY`, `CARTESIA_API_KEY`, `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET`, `JWT_SECRET`, `STRIPE_SECRET_KEY`, `STRIPE_WEBHOOK_SECRET`. Source and deploy notes: `proxy/src/index.ts` and `proxy/README.md`.

Accounts (social sign-in for billing + settings sync) live in a D1 database (`DB` binding, `proxy/migrations/`). Sign-in is Worker-mediated GitHub OAuth so the client secret never ships in the desktop binary; the console opens the browser and polls `/auth/github/session`, then stores the JWT in the OS keychain. Integration tokens stay on the device and are never stored server-side.

Billing (`proxy/src/handlers/stripe.ts`). Signed-in accounts are `free` or `pro` (`users.subscription_tier`), each with its own daily budget in `constants.ts`. The plan is read from D1 on every metered request, not from the JWT's `tier` claim, so a Stripe webhook can flip it mid-session. Two purchase paths: in-app (Settings -> Checkout, matched by `client_reference_id`) and the landing-page payment link (matched by email in the webhook, or claimed at first sign-in via `claimSubscriptionByEmail`). Pure webhook helpers live in `proxy/src/billing/webhook.ts` and are tested with `npm test` (node --test, no bundler).

## Key Files

Pipeline and entry points:

| File | ~Lines | Purpose |
| --- | --- | --- |
| `peeky/src/main.rs` | 48 | Thin binary. Builds the session and runs the turn loop. |
| `peeky/src/lib.rs` | - | Library root. Exposes every subsystem as a public module. |
| `peeky/src/orchestrator.rs` | 1152 | Core loop. One turn: record → classify → dispatch → stream TTS → barge-in. |
| `peeky/src/voice_session.rs` | 64 | Session holder (tokio runtime, mic, audio sink, provider clients, memory), built once at startup. |
| `peeky/src/intent.rs` | 60 | Exact-match transport-command allowlist (drift guard) and tests. |
| `peeky/src/draw_cue.rs` | 177 | Opening-word match for drawing requests ("circle X", "write Y on my screen") and for clearing the drawing. |
| `peeky/src/tuning.rs` | 160 | Every behavior dial in one place, each with an `↑`/`↓` tradeoff comment. |

Claude paths (`peeky/src/providers/claude/`):

| File | ~Lines | Purpose |
| --- | --- | --- |
| `mod.rs` | 152 | Claude client. Auth (proxy vs `PEEKY_ANTHROPIC_DIRECT`), request builder, connection warming. |
| `classifier.rs` | 246 | LLM fallback classifier. Forced tool call returns the intent enum. |
| `find_action.rs` | 194 | Point/click/type/scroll from a single screenshot query; action fires mid-stream. |
| `draw.rs` | 256 | Drawing on the screen. One Sonnet call (Haiku can't compose a picture); each mark reaches the overlay as it streams. |
| `tool_stream.rs` | 100 | The tool-call SSE loop shared by `find_action` and `draw`. |
| `integration.rs` | 266 | Service calls. Two-step: pick tool (forced), dispatch, then summarize. |
| `chat.rs` | 138 | Pure Q&A. No screen, no tools. Injects the user profile from memory. |
| `memory.rs` | 549 | Store/recall facts in `~/.config/peeky/memory.jsonl`. |
| `agent_loop.rs` | 526 | Multi-step loop with iterative screenshots (cap `AGENT_MAX_STEPS`). |
| `parsing.rs` | 815 | Tool schemas, SSE parsing, old-screenshot trimming, `cache_control` markers. |

Providers and I/O:

| File | Purpose |
| --- | --- |
| `peeky/src/providers/stt_deepgram.rs` | Deepgram websocket STT (proxy token or direct key). |
| `peeky/src/providers/tts_cartesia.rs` | Cartesia streaming TTS (proxy token or direct key). |
| `peeky/src/providers/device_id.rs`, `invite_code.rs`, `session_jwt.rs` | Persisted identifiers for proxy auth (device id, invite code, signed-in session token), re-read per request. |
| `peeky/src/audio/input.rs`, `output.rs` | `cpal` mic capture and `rodio` playback. |
| `peeky/src/actions.rs` | Serialized executor draining Claude's input actions to the platform input backend. |
| `peeky/src/input/`, `desktop/`, `screenshot/`, `mouse_position/` | Platform backends: input injection, window/app management, capture, cursor position. |
| `peeky/src/ai_cursor/`, `painter.rs` | The blue cursor overlay and its renderer (GTK/cairo on Hyprland). |
| `peeky/src/ink.rs` | Shapes and the handwriting alphabet as pencil strokes. Pure geometry. |
| `peeky/src/ai_cursor/ink_layer.rs` | Animates the strokes on the winit overlay, holds the drawing, fades it. |
| `peeky/src/barge_in.rs` | Re-press watchdog that fires the cancellation token. |
| `peeky/src/tray.rs` | macOS menu bar icon: account and billing window, quit. |

Integrations (`peeky/src/integrations/`): `mod.rs` is the registry (`all_tools()` + `dispatch()`); `gmail.rs`, `spotify.rs`, `github.rs`, `youtube.rs`, `health.rs` are the service handlers, each gated on its own credentials.

## Architecture Decisions

The non-obvious "why"s. Check these before changing the related behavior.

- **Push-to-talk over Unix signals (Hyprland).** Hyprland's `bind`/`bindr` can signal a process matched by regex, so press/release map to `SIGUSR1`/`SIGUSR2` and a signal-hook thread flips a global atomic (no polling). The README's `pkill -SIGUSR1/-SIGUSR2` hotkey config depends on this exact mechanism.
- **Proxy by default, per-provider direct opt-out.** Zero keys needed to run. `PEEKY_ANTHROPIC_DIRECT` / `PEEKY_DEEPGRAM_DIRECT` / `PEEKY_CARTESIA_DIRECT` (each with its matching key) bypass the Worker. Mix and match.
- **Hybrid classify, LLM overlapped with the screenshot.** The keyword allowlist and on-device routelet resolve most turns with no cloud round-trip. When routelet defers (low confidence or the `none` reject class), the LLM classifier call runs in parallel with the screenshot capture/resize so its latency is largely hidden. Voice turns are latency-bound; do not add synchronous work before TTS without checking the budget in `tuning.rs`.
- **Keyword layer is an exact-match allowlist, not a classifier.** It short-circuits only bare transport commands ("play", "skip", "next track") said as the entire utterance. Everything else, including locator verbs and service names, falls through to routelet, which generalizes across phrasings. A transport word inside a sentence ("play sicko mode") deliberately does not match, so it reaches routelet. The old prefix/substring classifier was removed because it masked routelet and its substring rules misfired on routelet's territory.
- **Drawing requests are matched by opening words, not classified.** Neither classifier has a drawing class, and no path they can pick is able to draw. `draw_cue` runs before the classifiers. "Clear that" only counts while something is drawn. Hyprland has no ink layer yet (`ai_cursor::CAN_DRAW`), so there these requests keep their old routes.
- **TTS first flush permissive, later flushes strict.** The first sentence flushes on a clause break (comma/semicolon/colon) once past `TTS_FIRST_FLUSH_MIN_CHARS`, to start audio fast. Once speech is rolling, only `.!?` flush, for natural prosody.
- **Don't early-cancel on integration actions.** Visual actions (point/click/type) get on-screen feedback, so the Claude stream exits early to cut chatter. Integration actions are silent API calls whose results must flow back for Claude to speak a summary, so they are not cancelled.
- **Audio devices are followed by polling and heartbeats.** cpal has no default-changed event, and on macOS it pauses the default device's stream on disconnect without calling the error callback. So a mic thread polls the default and reopens a stream that stops delivering, and the speaker sink is checked at the start of each hold. A mic swap waits for the running capture, because its sample rate was already declared to Deepgram.
- **macOS overlay runs as an accessory app.** A regular app's windows never appear over another app's fullscreen Space, whatever their level or collection behavior. `ai_cursor/platform.rs` sets the policy in code because winit overrides `LSUIElement` for an unbundled binary.
- **Agent loop bounds requests.** `AGENT_KEEP_RECENT_SCREENSHOTS` strips image bytes from older tool results to keep request bodies small; `AGENT_SETTLE_MS` waits for the UI to repaint before the next screenshot so the model doesn't act on a pre-animation frame.
- **Invite code and device id are re-read per request.** So the onboarding window can change them without restarting peeky.

## Conversational Style

- Keep answers short and concise.
- No emojis in commits, issues, PR comments, or code.
- No fluff or cheerful filler text.
- Technical prose only. Be direct.
- When the user asks a question, answer it first before making edits or running implementation commands.
- When responding to user feedback or an analysis, explicitly say whether you agree or disagree before saying what you changed.
- Never use em dashes or en dashes in prose, comments, or commit messages. Use periods, commas, or restructure.

## Code Quality

- Read files in full before wide-ranging changes, before editing files you have not fully inspected, and when asked to investigate or audit. Do not rely on search snippets for broad changes.
- No `unwrap()` or `expect()` in production paths without a `// SAFETY:` or `// reason:` comment explaining why the invariant holds. Tests, demos, evals, and `main()` startup may unwrap freely.
- Prefer `Result<T, E>` over `panic!` outside `main()`.
- Inline single-line helpers that have only one call site.
- Reach for `?` over manual match arms when the only thing happening on the Err side is propagation.
- Don't add `pub` you don't need. Field and function visibility is the smallest interface that compiles.
- Match the existing comment style. Comments describe what code can't say (Ousterhout discipline). Don't restate what's obvious from the symbol names.
- Always ask before removing functionality or code that appears intentional.
- Do not preserve backward compatibility unless the user asks for it.
- Never hardcode tuning constants in the middle of logic. Put them in `peeky/src/tuning.rs` with an `↑` / `↓` tradeoff comment.
- When touching `providers/claude/*`, remember the hot path is voice-latency-bound. Don't add work that runs synchronously before TTS without checking the budget in `tuning.rs`.

## Commands

- After code changes (not docs): `cargo check` (full output, no tail). Fix all errors and warnings before committing.
- After touching anything in `src/`, run `cargo test --bin peeky` and confirm all unit tests pass.
- Don't run `cargo build --release` unless asked. It's slow and unnecessary for verification.
- Don't run evals (`cargo run --bin eval_*`) unless asked. They cost real API credits.
- Don't run demos (`cargo run --bin demo_*` / `bench_*`) unless asked. Many require hardware (mic, screen, hotkey daemon) or live API access.
- For features other than the default (`hyprland`), verify with `cargo check --no-default-features --features <combo>` (e.g. `winit-window,crossplatform`).
- If you create or modify a unit test, run it and iterate on test or implementation until it passes.
- For ad-hoc scripts, write them to `/tmp` (not `~/Scripts/`), run, remove when done. Don't embed multi-line scripts in `bash` commands.
- Never commit unless the user asks.

## Where Things Go

- **Unit tests**: inline in source files via `#[cfg(test)] mod tests`. Run with `cargo test`. Must be deterministic and free.
- **Integration tests**: `peeky/tests/`. Run with `cargo test`. `routing.rs` is the routing regression suite: real transcripts through the shipped routelet model, asserting it never confidently misroutes (deferring is always a pass). Known misroutes the next retrain must fix are `#[ignore]`d there; run them with `cargo test -- --ignored`.
- **Demos**: `peeky/demos/demo_*.rs`. Hand-run dev tools. Each is a `[[bin]]` entry in `Cargo.toml`.
- **Benchmarks**: `peeky/demos/bench_*.rs`. Same shape as demos but report latency stats over N iterations.
- **Evals**: `peeky/evals/runners/*.rs` (runner code) + `peeky/evals/cases/*.json` (case data) + `peeky/evals/results/` (gitignored output). Run with `cargo run --bin eval_<name>`. LLM behavior tests. Stochastic, paid, not part of CI.
- **Providers**: `peeky/src/providers/`. Each external service (Claude, Deepgram, Cartesia, integrations) is its own module.
- **Tuning constants**: `peeky/src/tuning.rs`. Every behavior dial in one place.
- **Memory architecture**: `peeky/docs/memory-architecture.md`. Three-tier design (facts JSONL, history SQLite+FTS5, future embeddings).

## Dependencies

- Treat `Cargo.lock` changes as reviewed code. Direct external deps stay pinned to the minor version (`"1.2.3"`-style entries in `Cargo.toml`).
- Update locally with `cargo update -p <crate>` for targeted bumps. Avoid blanket `cargo update`.
- New dependencies require justification. Prefer pulling in fewer features (`default-features = false`) over the whole crate when possible.

## Git

Multiple agent sessions may be running in this cwd at the same time, each modifying different files. Git operations that touch unstaged, staged, or untracked files outside your own changes will stomp on other sessions' work. Follow these rules:

Committing:

- Only commit files YOU changed in THIS session.
- Stage explicit paths (`git add <path1> <path2>`); never `git add -A` / `git add .`.
- Before committing, run `git status` and verify you are only staging your files.

Never run (destroys other agents' work or bypasses checks):

- `git reset --hard`, `git checkout .`, `git clean -fd`, `git stash`, `git add -A`, `git add .`, `git commit --no-verify`.

Commit message style:

- Lowercase prefix matching the area of change, then a colon, then a terse description. Examples: `history: add sqlite + fts5 conversation log`, `tuning: zero post-release grace`, `demos: move examples/ → demos/`.
- No emoji, no AI-tell words ("comprehensive", "enhance", "streamline", "robust", "leverage").
- No `Co-Authored-By:` lines. Maintainer commits look solo.
- No `Generated with Claude Code` footers.

If rebase conflicts occur:

- Resolve conflicts only in files you modified.
- If a conflict is in a file you did not modify, abort and ask the user.
- Never force push.

## Issues and PRs

See `CONTRIBUTING.md` for the contributor gate (auto-close, `lgtm`/`lgtmi`, quality bar).

When creating issues, add area labels for affected modules:

- `area:voice` (STT, TTS, audio pipeline)
- `area:classifier` (intent routing)
- `area:memory` (facts, history, eval, retrieval)
- `area:agent` (multi-step agent loop)
- `area:integrations` (Gmail, GitHub, Spotify, YouTube)
- `area:ui` (cursor overlay, soundwave, loading)
- `area:platform` (Hyprland, winit, cross-platform)
- `area:build` (Cargo, CI, dependency management)

Use all that apply.

When posting issue/PR comments:

- Write the comment to a temp file and post with `gh issue/pr comment --body-file` (never multi-line markdown via `--body`).
- Keep comments concise, technical, in the user's tone.

When closing issues via commit:

- Include `fixes #<number>` or `closes #<number>` in the message so merging auto-closes the issue. For multiple issues, repeat the keyword per issue (`closes #1, closes #2`); a shared keyword only closes the first.

## Releases

peeky is a binary crate, not a published library. Releases are:

1. In `CHANGELOG.md`, move the `## [Unreleased]` entries under a new version heading.
2. Bump `version` in `peeky/Cargo.toml` and in `console/src-tauri/tauri.conf.json` (the version macOS shows for the app).
3. Build a release binary: `cargo build --release --bin peeky`.
4. Smoke test the binary on the target platform.
5. Tag the commit (`git tag v0.X.Y`) and push the tag.
6. (Optional) Create a GitHub release with the binary attached.

No npm, no crates.io publish, no 2FA flow.

## Keeping This File Current

When a change makes the orientation half stale, update it in the same session:

- New or deleted source files that matter for orientation: add or remove the row in "Key Files".
- A new subsystem, crate, platform backend, or proxy route: update "Architecture" or "API Proxy".
- A new non-obvious tradeoff or gotcha: add it to "Architecture Decisions".
- A pipeline change (a stage moves, splits, or is reordered): fix the flow in "Overview".

Skip updates for minor edits, bug fixes, and refactors that leave the documented structure intact. Approximate line counts only need fixing when they drift by more than ~50 lines.

## User Override

If the user's instructions conflict with any rule in this document, ask for explicit confirmation before overriding. Only then execute their instructions.
