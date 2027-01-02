//! Voice-turn orchestrator. One iteration per hotkey press:
//!   1. Record + transcribe (Deepgram WS).
//!   2. Classify intent (keyword, then on-device routelet, then Claude only on
//!      low confidence).
//!   3. Set up shared per-turn infra (barge-in, TTS pipeline, sentence channel).
//!   4. Branch on intent: find_action / integration / chat / memory / agent / draw.
//!   5. Race the branch against barge-in; flush tail text to TTS.
//!   6. Wait for TTS playback, then return.

use crate::ai_cursor;
use crate::audio;
use crate::barge_in::BargeIn;
use crate::draw_cue::{DrawCue, draw_cue};
use crate::hotkey;
use crate::intent::keyword_classify;
use crate::providers::claude::{Claude, Intent};
use crate::providers::stt_deepgram::SttDeepgram;
use crate::providers::tts_cartesia::TtsCartesia;
use crate::routelet::Routelet;
use crate::screenshot;
use crate::voice_session::VoiceSession;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Output of the pre-turn screenshot task: (x, y, w, h, base64 JPEG).
/// Named so the JoinHandle signature stops tripping clippy::type_complexity.
type ScreenshotResult = Result<(i32, i32, u32, u32, String), String>;

/// Spoken when a turn fails for any reason other than a spent budget.
const FAILURE_LINE: &str = "Something went wrong. Please try again.";

/// Spoken when the user held the key but no words came through.
const NOT_HEARD_LINE: &str = "I didn't catch that. Hold the keys while you talk.";

/// What to tell the user about a turn that just failed.
fn failure_line() -> &'static str {
    crate::upgrade::take_exhausted_line().unwrap_or(FAILURE_LINE)
}

fn set_cursor_idle() {
    crate::ai_cursor::set_state(crate::ai_cursor::CursorState::Idle);
}

pub fn run_loop(
    mic: audio::Mic,
    stt: SttDeepgram,
    claude: Claude,
    cartesia: TtsCartesia,
    routelet: Routelet,
) {
    let mut session = VoiceSession::start(mic, stt, claude, cartesia, routelet);

    println!("peeky ready. hold Ctrl+Space to talk");
    loop {
        hotkey::wait_for_press();
        let press_t = std::time::Instant::now();

        // Pre-capture the screenshot in parallel with recording + STT. Many
        // turns won't need it (chat, integration, memory) but we don't know
        // that until the classifier returns. Capturing eagerly keeps the
        // hot paths fast; the cost when unused is just thrown-away pixels.
        let screenshot_task = session.rt.spawn_blocking(|| -> ScreenshotResult {
            let (x, y, w, h) =
                screenshot::active_workspace_geometry().map_err(|e| e.to_string())?;
            let (declared_w, declared_h) = screenshot::pick_declared_resolution(w as i64, h as i64);
            let resized_b64 = screenshot::capture_resized_for_claude(
                x, y, w as i32, h as i32, declared_w, declared_h,
            )
            .map_err(|e| e.to_string())?;
            Ok((x, y, w, h, resized_b64))
        });

        if let Err(e) = run_one_turn(&mut session, press_t, screenshot_task) {
            eprintln!("voice turn failed: {}", e);
            speak_error(
                &session.rt,
                &session.cartesia,
                &session.audio_out,
                failure_line(),
            );
        }
    }
}

fn run_one_turn(
    session: &mut VoiceSession,
    press_t: std::time::Instant,
    screenshot_task: tokio::task::JoinHandle<ScreenshotResult>,
) -> Result<(), Box<dyn std::error::Error>> {
    // ────── phase 1: record + transcribe ──────
    let (audio_tx, audio_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<i16>>();
    let sample_rate = session.mic.start_capture(audio_tx);
    let stt_handle = {
        let stt = session.stt.clone();
        session.rt.spawn(async move {
            stt.transcribe_stream(sample_rate, audio::CAPTURE_CHANNELS, audio_rx, None)
                .await
        })
    };
    // Hidden behind the user talking, so the reply never waits on it.
    session.audio_out.follow_default();
    let held = session.mic.finish_capture().duration_since(press_t);

    let rt = &session.rt;
    let audio_out = &session.audio_out;
    let claude = &session.claude;
    let cartesia = &session.cartesia;
    let memory = &session.memory;
    let working = &session.working;
    let routelet = &session.routelet;

    // ────── phase 2: await transcript, fire classifier ──────
    let release_t = std::time::Instant::now();
    eprintln!(
        "[timing] release → 0ms (hold={:?})",
        release_t.duration_since(press_t)
    );

    let transcript = rt
        .block_on(stt_handle)
        .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?
        .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?;
    eprintln!("[timing] transcript ready → {:?}", release_t.elapsed());
    println!("you said: {}", transcript);

    if transcript.trim().is_empty() {
        eprintln!("[voice] empty transcript, skipping turn");
        if held >= Duration::from_millis(crate::tuning::NO_SPEECH_MIN_HOLD_MS) {
            speak_error(rt, cartesia, audio_out, NOT_HEARD_LINE);
        } else {
            set_cursor_idle();
        }
        let _ = rt.block_on(screenshot_task);
        return Ok(());
    }

    // Drawing requests are matched by their opening words too, since neither
    // classifier has a class for them. Wiping the drawing needs no Claude call,
    // so that turn ends here.
    let draw_cue = ai_cursor::CAN_DRAW
        .then(|| draw_cue(&transcript, ai_cursor::drawing_visible()))
        .flatten();
    if draw_cue == Some(DrawCue::Clear) {
        eprintln!("[draw] cleared at {:?}", release_t.elapsed());
        ai_cursor::clear_drawing();
        set_cursor_idle();
        let _ = rt.block_on(screenshot_task);
        return Ok(());
    }

    // Explicit agent cue: an utterance opening with "peeky agent" routes to
    // the multi-step agent deterministically, before any classifier runs.
    // The agent receives the task with the cue stripped. A bare cue with no
    // task falls through to normal classification instead of spawning an
    // agent with nothing to do.
    let agent_task = crate::agent_cue::agent_cue(&transcript)
        .filter(|task| !task.is_empty())
        .map(str::to_string);

    // Hybrid classification, three tiers: the keyword allowlist decides the
    // route first (sub-millisecond) when it matches a bare transport command.
    // routelet (local ONNX, synchronous, ~45ms in release) runs every turn,
    // so the model's call is always logged; its result routes the turn when the
    // keyword layer abstains. Only a low-confidence or reject (`none`) routelet
    // result pays for a Claude round-trip as a tie-breaker.
    let keyword_intent = keyword_classify(&transcript);

    let t_ss_join = std::time::Instant::now();
    let (x, y, w, h, resized_b64) = rt
        .block_on(screenshot_task)
        .map_err(|e| -> Box<dyn std::error::Error> {
            format!("screenshot task panicked: {e}").into()
        })?
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    let ss_wait = t_ss_join.elapsed();
    if ss_wait.as_millis() > 50 {
        eprintln!(
            "[timing] screenshot join BLOCKED for {:?} (short turn / slow resize)",
            ss_wait
        );
    } else {
        eprintln!("[timing] screenshot ready → {:?}", release_t.elapsed());
    }

    // Run routelet on every turn so the model's call is always logged, even
    // when the keyword allowlist will win the route. One inference, reused for
    // routing below.
    let t_routelet = std::time::Instant::now();
    let routelet_result = routelet.classify_with_confidence(&transcript);
    let routelet_ms = t_routelet.elapsed();
    match routelet_result {
        Some((intent, conf)) => eprintln!(
            "[routelet] {:?} conf={:.2} ({:?} inference, {:?} since release)",
            intent,
            conf,
            routelet_ms,
            release_t.elapsed()
        ),
        None => eprintln!(
            "[routelet] no prediction ({:?} inference, {:?} since release)",
            routelet_ms,
            release_t.elapsed()
        ),
    }

    let mut classifier_failed = false;
    let intent_result = if agent_task.is_some() {
        eprintln!(
            "[classifier] agent cue match at {:?} (overrides classifiers)",
            release_t.elapsed()
        );
        Some(Intent::Agent)
    } else if draw_cue == Some(DrawCue::Draw) {
        eprintln!(
            "[classifier] draw cue match at {:?} (overrides classifiers)",
            release_t.elapsed()
        );
        Some(Intent::Draw)
    } else if let Some(i) = keyword_intent {
        eprintln!(
            "[classifier] keyword match → {:?} at {:?} (overrides routelet)",
            i,
            release_t.elapsed()
        );
        Some(i)
    } else {
        match routelet_result {
            // Accept on-device only when confident AND not the reject class.
            // A high-confidence `None` is routelet flagging out-of-distribution
            // input, which must defer to Claude, not route anywhere.
            Some((routelet_intent, conf))
                if conf >= crate::tuning::ROUTELET_CONFIDENCE_THRESHOLD
                    && routelet_intent != Intent::None =>
            {
                eprintln!("[classifier] → {:?} on-device", routelet_intent);
                // Stage 1 data loop: opt-in redacted logging for offline distillation.
                // High-confidence turn, no Claude call, so no teacher label.
                crate::routelet::log_classification(
                    &transcript,
                    Some(routelet_intent),
                    Some(conf),
                    None,
                );
                Some(routelet_intent)
            }
            low_confidence_result => {
                // Below threshold, the reject class, or no prediction: ask Claude
                // for a second opinion (it re-classifies into the five real intents).
                let reason = match low_confidence_result {
                    Some((Intent::None, c)) => format!("reject (none, conf={c:.2})"),
                    Some((_, c)) => format!("low confidence ({c:.2})"),
                    None => "no prediction".to_string(),
                };
                eprintln!(
                    "[classifier] routelet {reason} at {:?} -> claude fallback",
                    release_t.elapsed()
                );

                let claude_result = rt.block_on(claude.classify_intent(&transcript));
                match claude_result {
                    Ok(Some(claude_intent)) => {
                        eprintln!(
                            "[classifier] claude fallback → {:?} at {:?}",
                            claude_intent,
                            release_t.elapsed()
                        );
                        // Log the low-confidence routelet guess alongside Claude's
                        // label: the teacher/student pair that makes this turn the
                        // most valuable distillation sample.
                        crate::routelet::log_classification(
                            &transcript,
                            low_confidence_result.map(|(i, _)| i),
                            low_confidence_result.map(|(_, c)| c),
                            Some(claude_intent),
                        );
                        Some(claude_intent)
                    }
                    Ok(None) => {
                        eprintln!(
                            "[classifier] claude fallback returned no intent at {:?}; \
                             keeping routelet result ({:?})",
                            release_t.elapsed(),
                            low_confidence_result.map(|(i, _)| i),
                        );
                        low_confidence_result.map(|(i, _)| i)
                    }
                    Err(e) => {
                        classifier_failed = true;
                        eprintln!(
                            "[classifier] claude fallback error at {:?}: {e}; \
                             keeping routelet result ({:?})",
                            release_t.elapsed(),
                            low_confidence_result.map(|(i, _)| i),
                        );
                        low_confidence_result.map(|(i, _)| i)
                    }
                }
            }
        }
    };
    eprintln!(
        "[timing] classifier ready → {:?}: {:?}",
        release_t.elapsed(),
        intent_result
    );

    // Fail loud if the classifier couldn't pick a category. The current
    // contract: speak a short error and stop. No silent fallback to
    // run_agent_loop. Surprises here mean the prompt drifted or the API
    // changed, and we want to see it.
    // `Intent::None` means routelet rejected the input and Claude couldn't
    // resolve it either, so handle it exactly like "no category": speak a short
    // error. This also guarantees the dispatch below only sees real intents.
    let intent = match intent_result {
        Some(Intent::None) | None => {
            // Rephrasing can't fix a failed classifier call, so say it failed
            // (or that the budget is spent) instead of the generic miss.
            let line = if classifier_failed {
                failure_line()
            } else {
                "I'm not sure how to handle that. Try rephrasing."
            };
            speak_error(rt, cartesia, audio_out, line);
            return Ok(());
        }
        Some(i) => i,
    };

    // ────── phase 3: shared per-turn infra (barge-in, TTS pipeline) ──────
    let barge_in = BargeIn::start();
    let early_exit = CancellationToken::new();
    let (sentence_tx, mut sentence_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cartesia_for_tts = cartesia.clone();
    let cancel_tts = barge_in.token();
    let early_exit_tts = early_exit.clone();
    let player = audio_out.new_player();
    let chan_nz = audio_out.channels;
    let sr_nz = audio_out.sample_rate;
    let tts_handle = rt.spawn(async move {
        let mut first_chunk_logged = false;
        loop {
            tokio::select! {
                biased;
                _ = cancel_tts.cancelled() => {
                    eprintln!("[barge-in] tts aborted at {:?}", release_t.elapsed());
                    player.stop();
                    return Ok(());
                }
                recv = sentence_rx.recv() => {
                    let Some(sentence) = recv else { break };
                    tokio::select! {
                        biased;
                        _ = cancel_tts.cancelled() => {
                            eprintln!("[barge-in] tts aborted at {:?}", release_t.elapsed());
                            player.stop();
                            return Ok(());
                        }
                        result = cartesia_for_tts.synthesize_stream(&sentence, |pcm_bytes| {
                            if !first_chunk_logged {
                                eprintln!(
                                    "[timing] SPEECH STARTS (first PCM chunk) → {:?}",
                                    release_t.elapsed()
                                );
                                first_chunk_logged = true;
                                set_cursor_idle();
                                early_exit_tts.cancel();
                            }
                            let samples: Vec<f32> = pcm_bytes
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|&c| i16::from_le_bytes(c) as f32 / i16::MAX as f32)
                                .collect();
                            player.append(rodio::buffer::SamplesBuffer::new(chan_nz, sr_nz, samples));
                        }) => {
                            result.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                                e.to_string().into()
                            })?;
                        }
                    }
                }
            }
        }
        eprintln!(
            "[timing] cartesia stream complete → {:?}",
            release_t.elapsed()
        );
        while !player.empty() {
            tokio::select! {
                biased;
                _ = cancel_tts.cancelled() => {
                    eprintln!("[barge-in] tts aborted during playback at {:?}", release_t.elapsed());
                    player.stop();
                    return Ok(());
                }
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    });

    // ────── phase 4: branch on intent ──────
    let cancel_claude = barge_in.token();
    print!("claude: ");
    let failed = rt.block_on(async {
        let reply = match intent {
            Intent::FindAction => {
                eprintln!("[intent] → FindAction for: {:?}", transcript);
                let reply = run_find_action(
                    claude,
                    &transcript,
                    &resized_b64,
                    x,
                    y,
                    w,
                    h,
                    release_t,
                    &early_exit,
                    &cancel_claude,
                    &sentence_tx,
                )
                .await;
                // A turn must never end in silence. A FindAction that emitted
                // no action (misroute, forbidden tool call, provider error)
                // re-routes the same transcript to Chat, which can answer
                // questions like "can you see my screen?". Chat never routes
                // back here, so this cannot loop. A barge-in stays silent on
                // purpose: the user cut the turn off themselves.
                if reply.is_none() && !cancel_claude.is_cancelled() {
                    eprintln!("[find_action] no action emitted; falling back to Chat");
                    run_chat(
                        claude,
                        &transcript,
                        &resized_b64,
                        memory,
                        working,
                        release_t,
                        &cancel_claude,
                        &sentence_tx,
                    )
                    .await
                } else {
                    reply
                }
            }
            Intent::Chat => {
                eprintln!("[intent] → Chat for: {:?}", transcript);
                run_chat(
                    claude,
                    &transcript,
                    &resized_b64,
                    memory,
                    working,
                    release_t,
                    &cancel_claude,
                    &sentence_tx,
                )
                .await
            }
            Intent::Integration => {
                run_integration(
                    claude,
                    &transcript,
                    memory,
                    release_t,
                    &cancel_claude,
                    &sentence_tx,
                )
                .await
            }
            Intent::Memory => {
                run_memory(
                    claude,
                    &transcript,
                    memory,
                    working,
                    release_t,
                    &cancel_claude,
                    &sentence_tx,
                )
                .await
            }
            Intent::Agent => {
                // A cue-routed turn hands the agent the task with the cue
                // stripped; a classifier-routed turn gets the full transcript.
                run_agent(
                    claude,
                    agent_task.as_deref().unwrap_or(&transcript),
                    &resized_b64,
                    x,
                    y,
                    w,
                    h,
                    release_t,
                    &early_exit,
                    &cancel_claude,
                    &sentence_tx,
                )
                .await
            }
            Intent::Draw => {
                run_draw(
                    claude,
                    &transcript,
                    &resized_b64,
                    x,
                    y,
                    w,
                    h,
                    release_t,
                    &early_exit,
                    &cancel_claude,
                )
                .await
            }
            // Unreachable: `Intent::None` is collapsed into the speak-error path
            // above, so only real intents reach dispatch.
            Intent::None => unreachable!("Intent::None is handled before dispatch"),
        };
        // Record every turn (not just chat) into the working context. Inside the
        // runtime so spawn_compaction's background summarizer has a reactor to
        // spawn on. None means a barge-in or error turn, which we skip.
        if let Some(reply) = &reply {
            working.record(&transcript, reply);
            spawn_compaction(working, claude);
        }
        reply.is_none() && !cancel_claude.is_cancelled()
    });
    // The dispatchers log and swallow their own Claude errors, so a failed turn
    // speaks its line through the live TTS pipeline before we close it. A turn
    // that worked can still owe the upgrade line, if background compaction hit
    // the trial wall.
    let line = if failed {
        Some(failure_line())
    } else {
        crate::upgrade::take_announcement()
    };
    if let Some(line) = line {
        println!("{line}");
        let _ = sentence_tx.send(line.to_string());
    }
    println!();
    drop(sentence_tx);

    // ────── phase 6: wait for TTS + cleanup ──────
    let tts_abort = tts_handle.abort_handle();
    let cancel_outer = barge_in.token();
    rt.block_on(async {
        tokio::select! {
            biased;
            _ = cancel_outer.cancelled() => {
                tts_abort.abort();
                Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
            }
            result = tts_handle => {
                match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(e.to_string().into()),
                }
            }
        }
    })
    .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?;

    if !hotkey::is_recording() {
        set_cursor_idle();
    }

    Ok(())
}

// ────── per-intent dispatchers ──────

/// Dispatch the FindAction path. One Claude call with the screenshot;
/// the action callback fires when Claude's tool input finishes streaming,
/// kicking off the cursor/click/type/scroll immediately. `early_exit`
/// is set so we don't spend extra Claude turns after feedback already
/// reached the user.
#[allow(clippy::too_many_arguments)]
async fn run_find_action(
    claude: &Claude,
    transcript: &str,
    screenshot_b64: &str,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    release_t: std::time::Instant,
    early_exit: &CancellationToken,
    cancel_claude: &CancellationToken,
    sentence_tx: &tokio::sync::mpsc::UnboundedSender<String>,
) -> Option<String> {
    let early_exit_action = early_exit.clone();
    let action_cb = move |action| {
        eprintln!("[timing] claude first response → {:?}", release_t.elapsed());
        eprintln!(
            "[timing] ACTION FIRES → {:?}: {:?}",
            release_t.elapsed(),
            action
        );
        dispatch_action(action, &early_exit_action);
    };

    tokio::select! {
        biased;
        _ = cancel_claude.cancelled() => {
            eprintln!("[barge-in] find_action aborted at {:?}", release_t.elapsed());
            let _ = sentence_tx;
            None
        }
        result = claude.find_action(
            transcript, screenshot_b64,
            x as i64, y as i64, w as i64, h as i64,
            action_cb,
        ) => {
            match result {
                Ok(actions) if !actions.is_empty() => {
                    Some("(performed an on-screen action)".to_string())
                }
                Ok(_) => None,
                Err(e) => {
                    eprintln!("[find_action] failed: {e}");
                    None
                }
            }
        }
    }
}

/// Dispatch the drawing path. One Claude call with the screenshot; each mark
/// goes to the overlay as soon as it finishes streaming.
#[allow(clippy::too_many_arguments)]
async fn run_draw(
    claude: &Claude,
    transcript: &str,
    screenshot_b64: &str,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    release_t: std::time::Instant,
    early_exit: &CancellationToken,
    cancel_claude: &CancellationToken,
) -> Option<String> {
    let mut drawn = false;
    let on_action = |action| {
        eprintln!("[draw] {:?}: {:?}", release_t.elapsed(), action);
        drawn = true;
        dispatch_action(action, early_exit);
    };
    tokio::select! {
        biased;
        _ = cancel_claude.cancelled() => {
            eprintln!("[barge-in] draw aborted at {:?}", release_t.elapsed());
            return None;
        }
        result = claude.draw(
            transcript, screenshot_b64,
            x as i64, y as i64, w as i64, h as i64,
            on_action,
        ) => {
            if let Err(e) = result {
                eprintln!("[draw] failed: {e}");
            }
        }
    }
    // A connection lost halfway still leaves a drawing, which beats an error.
    drawn.then(|| "(drew on the screen)".to_string())
}

/// Dispatch the Chat path. Now includes screenshot for visual context.
/// Text deltas land in the sentence channel which the TTS task pulls from.
#[allow(clippy::too_many_arguments)]
async fn run_chat(
    claude: &Claude,
    transcript: &str,
    screenshot_b64: &str,
    memory: &crate::providers::claude::MemoryStore,
    working: &crate::providers::claude::WorkingContext,
    release_t: std::time::Instant,
    cancel_claude: &CancellationToken,
    sentence_tx: &tokio::sync::mpsc::UnboundedSender<String>,
) -> Option<String> {
    let profile = memory.as_prompt_block();
    let convo = working.as_prompt_block();
    let mut helper = StreamHelper::new(sentence_tx.clone(), release_t);
    tokio::select! {
        biased;
        _ = cancel_claude.cancelled() => {
            eprintln!("[barge-in] chat aborted at {:?}", release_t.elapsed());
            None
        }
        result = claude.chat(
            transcript, screenshot_b64, profile.as_deref(), convo.as_deref(),
            |delta| helper.push_delta(delta),
        ) => {
            match result {
                Ok(final_text) => {
                    print!("{final_text}");
                    use std::io::Write;
                    std::io::stdout().flush().ok();
                    helper.flush_tail();
                    Some(final_text)
                }
                Err(e) => {
                    eprintln!("[chat] failed: {e}");
                    None
                }
            }
        }
    }
}

/// Kick off Tier 0 compaction off the hot path: if the working context has
/// grown past the threshold and no compaction is already running, spawn a task
/// that summarizes the overflow turns into the running summary. Returns
/// immediately so the turn loop is free for the next utterance.
fn spawn_compaction(working: &crate::providers::claude::WorkingContext, claude: &Claude) {
    if !working.needs_compaction() {
        return;
    }
    let Some(guard) = working.try_begin_compaction() else {
        return; // one already in flight
    };
    let working = working.clone();
    let claude = claude.clone();
    tokio::spawn(async move {
        let _guard = guard; // released when this task ends
        let Some((overflow, drained)) = working.overflow() else {
            return;
        };
        let prior = working.summary();
        match claude.summarize_conversation(&prior, &overflow).await {
            Ok(summary) => working.fold(summary, drained),
            Err(e) => eprintln!("[working-context] compaction failed: {e}"),
        }
    });
}

/// Dispatch the Integration path. Two Claude calls (pick tool, then
/// compose summary) with `crate::integrations::dispatch` running in
/// between to actually hit the service API.
async fn run_integration(
    claude: &Claude,
    transcript: &str,
    memory: &crate::providers::claude::MemoryStore,
    release_t: std::time::Instant,
    cancel_claude: &CancellationToken,
    sentence_tx: &tokio::sync::mpsc::UnboundedSender<String>,
) -> Option<String> {
    let profile = memory.as_prompt_block();
    let mut helper = StreamHelper::new(sentence_tx.clone(), release_t);
    let dispatch = |name: &str, input: &serde_json::Value| {
        let result = crate::integrations::dispatch(name, input);
        if result.is_none() {
            eprintln!("[integration] no handler for tool '{name}'");
        }
        result
    };
    tokio::select! {
        biased;
        _ = cancel_claude.cancelled() => {
            eprintln!("[barge-in] integration aborted at {:?}", release_t.elapsed());
            None
        }
        result = claude.integration(
            transcript,
            crate::integrations::all_tools(),
            profile.as_deref(),
            dispatch,
            |delta| helper.push_delta(delta),
        ) => {
            match result {
                Ok(final_text) => {
                    print!("{final_text}");
                    use std::io::Write;
                    std::io::stdout().flush().ok();
                    helper.flush_tail();
                    Some(final_text)
                }
                Err(e) => {
                    eprintln!("[integration] failed: {e}");
                    None
                }
            }
        }
    }
}

/// Dispatch the Memory path. Routes to the local JSONL store via
/// `Claude::memory`; the response is a templated reply (not a streamed
/// second Claude call) so it's the fastest path after find_action.
async fn run_memory(
    claude: &Claude,
    transcript: &str,
    memory: &crate::providers::claude::MemoryStore,
    working: &crate::providers::claude::WorkingContext,
    release_t: std::time::Instant,
    cancel_claude: &CancellationToken,
    sentence_tx: &tokio::sync::mpsc::UnboundedSender<String>,
) -> Option<String> {
    let convo = working.as_prompt_block();
    let mut helper = StreamHelper::new(sentence_tx.clone(), release_t);
    tokio::select! {
        biased;
        _ = cancel_claude.cancelled() => {
            eprintln!("[barge-in] memory aborted at {:?}", release_t.elapsed());
            None
        }
        result = claude.memory(transcript, memory, convo.as_deref(), |delta| helper.push_delta(delta)) => {
            match result {
                Ok(final_text) => {
                    print!("{final_text}");
                    use std::io::Write;
                    std::io::stdout().flush().ok();
                    helper.flush_tail();
                    Some(final_text)
                }
                Err(e) => {
                    eprintln!("[memory] failed: {e}");
                    None
                }
            }
        }
    }
}

/// Dispatch the Agent path. Multi-step agent loop with iterative
/// screenshots between steps. Each tool call fires its action via
/// `dispatch_action`, then a fresh screenshot is captured for the next
/// step. Bounded by AGENT_MAX_STEPS in tuning.rs.
#[allow(clippy::too_many_arguments)]
async fn run_agent(
    claude: &Claude,
    transcript: &str,
    screenshot_b64: &str,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    release_t: std::time::Instant,
    early_exit: &CancellationToken,
    cancel_claude: &CancellationToken,
    sentence_tx: &tokio::sync::mpsc::UnboundedSender<String>,
) -> Option<String> {
    let take_screenshot = move || -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let (cx, cy, cw, ch) = screenshot::active_workspace_geometry()
            .map(|g| (g.0, g.1, g.2 as i32, g.3 as i32))
            .unwrap_or((x, y, w as i32, h as i32));
        let (dw, dh) = screenshot::pick_declared_resolution(cw as i64, ch as i64);
        screenshot::capture_resized_for_claude(cx, cy, cw, ch, dw, dh)
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })
    };

    let running_apps = crate::desktop::list_running_apps();
    eprintln!(
        "[agent-loop] running apps detected: {}",
        if running_apps.is_empty() {
            "(none)".to_string()
        } else {
            running_apps.join(", ")
        }
    );

    let user_email = crate::integrations::gmail::user_email();
    let early_exit_action = early_exit.clone();
    let mut helper = StreamHelper::new(sentence_tx.clone(), release_t);

    let cursor_task = claude.run_agent_loop(
        transcript,
        screenshot_b64,
        &running_apps,
        user_email.as_deref(),
        x as i64,
        y as i64,
        w as i64,
        h as i64,
        crate::integrations::all_tools(),
        early_exit.clone(),
        take_screenshot,
        move |action| {
            eprintln!(
                "[timing] ACTION FIRES → {:?}: {:?}",
                release_t.elapsed(),
                action
            );
            dispatch_action(action, &early_exit_action);
        },
        |name, input| {
            let result = crate::integrations::dispatch(name, input);
            if result.is_none() {
                eprintln!("[integration] no handler for tool '{name}'");
            }
            result
        },
        |delta: &str| {
            helper.push_delta(delta);
        },
    );

    tokio::select! {
        biased;
        _ = cancel_claude.cancelled() => {
            eprintln!("[barge-in] agent aborted at {:?}", release_t.elapsed());
            None
        }
        result = cursor_task => {
            match result {
                Ok(final_text) => {
                    print!("{final_text}");
                    use std::io::Write;
                    std::io::stdout().flush().ok();
                    helper.flush_tail();
                    Some(final_text)
                }
                Err(e) => {
                    eprintln!("[agent-loop] failed: {e}");
                    None
                }
            }
        }
    }
}

// ────── shared helpers ──────

/// Action dispatcher used by both find_action and the multi-step agent.
/// Fires the side effect (cursor move, click, type, open URL, launch app,
/// etc.) and trips the early-exit token so a chatty Claude doesn't keep
/// iterating once the user can see/hear results.
fn dispatch_action(action: crate::providers::claude::Action, early_exit: &CancellationToken) {
    use crate::providers::claude::Action;
    if !matches!(action, Action::Integration) {
        early_exit.cancel();
    }
    match action {
        Action::Point { x: px, y: py } => {
            set_cursor_idle();
            // Offset: +10 Y to better center on UI elements
            ai_cursor::point_at(px as i32, (py + 10) as i32);
        }
        Action::Click { x: px, y: py } => {
            set_cursor_idle();
            // Offset: +10 Y to better center on UI elements
            let adjusted_y = py + 10;
            ai_cursor::point_at(px as i32, adjusted_y as i32);
            crate::actions::click_at(px, adjusted_y);
        }
        Action::Type { text } => crate::actions::type_text(&text),
        Action::Key { key } => crate::actions::press_key(&key),
        Action::Scroll { direction, amount } => crate::actions::scroll(&direction, amount),
        Action::OpenUrl { url } => {
            set_cursor_idle();
            crate::desktop::open_url(&url);
        }
        Action::LaunchApp { app } => {
            set_cursor_idle();
            crate::desktop::launch_app(&app);
        }
        Action::SwitchToWindow { target } => {
            set_cursor_idle();
            crate::desktop::switch_to_window(&target);
        }
        Action::Draw(mark) => {
            set_cursor_idle();
            ai_cursor::draw(mark);
        }
        Action::Integration => {}
    }
}

/// Per-turn text-delta accumulator. Buffers Claude's streamed deltas,
/// finds sentence boundaries, and pushes complete sentences into the TTS
/// channel. First flush is permissive (clause-level breaks count) for
/// faster first-audio; subsequent flushes are strict on `.!?` to keep
/// prosody natural.
struct StreamHelper {
    buf: String,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
    release_t: std::time::Instant,
    first_response_logged: bool,
    first_sentence_logged: bool,
}

impl StreamHelper {
    fn new(tx: tokio::sync::mpsc::UnboundedSender<String>, release_t: std::time::Instant) -> Self {
        Self {
            buf: String::new(),
            tx,
            release_t,
            first_response_logged: false,
            first_sentence_logged: false,
        }
    }

    /// Append a streamed text fragment from Claude and emit any complete
    /// sentences to the TTS channel. Logs first-response and
    /// first-sentence timestamps the first time each fires.
    fn push_delta(&mut self, delta: &str) {
        if !self.first_response_logged {
            eprintln!(
                "[timing] claude first response → {:?}",
                self.release_t.elapsed()
            );
            self.first_response_logged = true;
        }
        self.buf.push_str(delta);
        loop {
            let end_opt = if self.first_sentence_logged {
                find_sentence_end(&self.buf)
            } else {
                find_first_flush_point(&self.buf)
            };
            let Some(end) = end_opt else { break };
            let sentence: String = self.buf.drain(..=end).collect();
            if !self.first_sentence_logged {
                eprintln!(
                    "[timing] first sentence → tts → {:?}",
                    self.release_t.elapsed()
                );
                self.first_sentence_logged = true;
            }
            let _ = self.tx.send(sentence);
        }
    }

    /// Send any leftover buffered text after Claude's stream ends. Used
    /// when the final assistant message doesn't end in `.!?`.
    fn flush_tail(&mut self) {
        let tail = self.buf.trim().to_string();
        if !tail.is_empty() {
            if !self.first_sentence_logged {
                eprintln!(
                    "[timing] first sentence → tts → {:?}",
                    self.release_t.elapsed()
                );
                self.first_sentence_logged = true;
            }
            let _ = self.tx.send(tail);
            self.buf.clear();
        }
    }
}

/// Speak a short error message, so a turn that can't reach the normal TTS
/// pipeline still ends in something the user hears. Falls back to the system
/// voice when Cartesia itself is what's failing. A new press cuts it short, so
/// it never talks over a retry.
fn speak_error(
    rt: &tokio::runtime::Runtime,
    cartesia: &TtsCartesia,
    audio_out: &audio::AudioOutput,
    message: &str,
) {
    eprintln!("[orchestrator] speaking error: {message}");
    println!("peeky: {message}");
    let player = audio_out.new_player();
    let chan_nz = audio_out.channels;
    let sr_nz = audio_out.sample_rate;
    let cartesia = cartesia.clone();
    let msg = message.to_string();
    let barge_in = BargeIn::start();
    let cancel = barge_in.token();
    let spoken = rt.block_on(async move {
        let speak = async {
            let result = cartesia
                .synthesize_stream(&msg, |pcm_bytes| {
                    let samples: Vec<f32> = pcm_bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&c| i16::from_le_bytes(c) as f32 / i16::MAX as f32)
                        .collect();
                    player.append(rodio::buffer::SamplesBuffer::new(chan_nz, sr_nz, samples));
                })
                .await;
            // Brief drain so the speaker actually plays the message before we
            // return to the loop and the player gets dropped.
            let drain_start = std::time::Instant::now();
            let drain_cap = Duration::from_millis(crate::tuning::ERROR_SPEECH_DRAIN_MS);
            while !player.empty() && drain_start.elapsed() < drain_cap {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            result
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                eprintln!("[barge-in] spoken error cut short");
                Ok(())
            }
            result = speak => result,
        }
    });
    if let Err(e) = spoken {
        eprintln!("[orchestrator] couldn't speak error through Cartesia: {e}");
        speak_with_system_voice(message);
    }
    if !hotkey::is_recording() {
        set_cursor_idle();
    }
}

/// Last-resort speech that needs no network. macOS ships `say`; other platforms
/// have no voice we can count on, so there the error stays in the log.
fn speak_with_system_voice(message: &str) {
    #[cfg(target_os = "macos")]
    if let Err(e) = std::process::Command::new("say").arg(message).status() {
        eprintln!("[orchestrator] system voice failed: {e}");
    }
    #[cfg(not(target_os = "macos"))]
    let _ = message;
}

/// Find the byte index of the first sentence-ending punctuation followed by
/// whitespace or end-of-buffer. Only matches ASCII `.`, `!`, `?` which are
/// safe to slice on in UTF-8.
fn find_sentence_end(buf: &str) -> Option<usize> {
    let bytes = buf.as_bytes();
    for i in 0..bytes.len() {
        if matches!(bytes[i], b'.' | b'!' | b'?')
            && (i + 1 == bytes.len() || matches!(bytes[i + 1], b' ' | b'\n' | b'\t'))
        {
            return Some(i);
        }
    }
    None
}

/// Permissive boundary finder used only for the FIRST flush of a turn.
/// Accepts strong sentence ends (`.`, `!`, `?`) AND clause-level breaks
/// (`,`, `;`, `:`) once at least MIN bytes have accumulated.
fn find_first_flush_point(buf: &str) -> Option<usize> {
    use crate::tuning::TTS_FIRST_FLUSH_MIN_CHARS as MIN_LEN;
    let bytes = buf.as_bytes();
    for i in 0..bytes.len() {
        if matches!(bytes[i], b'.' | b'!' | b'?')
            && (i + 1 == bytes.len() || matches!(bytes[i + 1], b' ' | b'\n' | b'\t'))
        {
            return Some(i);
        }
        if i >= MIN_LEN
            && matches!(bytes[i], b',' | b';' | b':')
            && i + 1 < bytes.len()
            && matches!(bytes[i + 1], b' ' | b'\n' | b'\t')
        {
            return Some(i);
        }
    }
    None
}
