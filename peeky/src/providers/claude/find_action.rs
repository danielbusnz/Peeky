//! Single-shot visual action dispatcher. Used when the classifier returns
//! Intent::FindAction (the user wants the cursor to move, a click to
//! fire, text to be typed, an app to launch, or a URL to open).
//!
//! Differences from `run_agent_loop`:
//!   * Forces a tool call via `tool_choice: { type: any }` so Claude can
//!     never respond with text-only ("the button is at 645,719"). This
//!     was the bug in the unified path: same query, sometimes Point
//!     action, sometimes text. Forced tool use eliminates the variance.
//!   * Smaller tool set (no gmail/spotify/github/youtube). The classifier
//!     already routed those to the Integration path; including them here
//!     would just tempt Claude away from the cursor tool.
//!   * Short, decisive system prompt: "call the tool(s) you need, no preamble".
//!   * No agent loop: one Claude call. Each tool's action fires as it finishes
//!     streaming, so a click-then-type sequence runs in order.
//!
//! `on_action` fires the moment Claude finishes streaming each tool's input
//! JSON, so the cursor can move while we're still receiving bytes.

use super::parsing::parse_tool_call;
use super::{Action, Claude};
use crate::screenshot::pick_declared_resolution;

impl Claude {
    /// Pick and fire the cursor action(s) for a visual query.
    ///
    /// Claude may emit more than one tool (e.g. click an input, then type into
    /// it); each fires via `on_action` as it streams. Returns the list of
    /// dispatched actions (empty if none parsed). Network or API errors
    /// return Err.
    #[allow(clippy::too_many_arguments)]
    pub async fn find_action<F>(
        &self,
        prompt: &str,
        image_b64: &str,
        window_x: i64,
        window_y: i64,
        window_width: i64,
        window_height: i64,
        mut on_action: F,
    ) -> Result<Vec<Action>, Box<dyn std::error::Error + Send + Sync>>
    where
        F: FnMut(Action),
    {
        let (declared_w, declared_h) = pick_declared_resolution(window_width, window_height);

        let user_prompt = format!(
            "The user said: \"{}\". Call the tool(s) needed to do it — to put \
             text in a field, click the field first, then type. Skip directly \
             to the tool call(s). No preamble, no description.",
            prompt
        );

        let body = serde_json::json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 500,
            "stream": true,
            "system": [
                {
                    "type": "text",
                    "text": find_action_system_prompt(),
                    "cache_control": { "type": "ephemeral" }
                }
            ],
            "tools": find_action_tools(declared_w, declared_h),
            // Force Claude to call SOME tool (any of the ones we provided).
            // No text-only responses. That's the whole point of this path.
            "tool_choice": { "type": "any" },
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/jpeg",
                            "data": image_b64
                        }
                    },
                    { "type": "text", "text": user_prompt }
                ]
            }]
        });

        let mut emitted: Vec<Action> = Vec::new();
        self.stream_tool_calls("find_action", &body, |name, input| {
            if let Some(action) = parse_tool_call(
                name,
                input,
                declared_w,
                declared_h,
                window_x,
                window_y,
                window_width,
                window_height,
            ) {
                on_action(action.clone());
                emitted.push(action);
            } else if name == "computer" && input["action"].as_str() == Some("screenshot") {
                eprintln!(
                    "[find_action] ERROR: Claude called screenshot action (FORBIDDEN). \
                    User asked: {prompt:?}. Claude should have used mouse_move or left_click instead."
                );
            } else {
                eprintln!(
                    "[find_action] unknown/invalid tool '{name}' input={input}. User asked: {prompt:?}"
                );
            }
        })
        .await?;
        eprintln!("[find_action] emitted={emitted:?}");
        Ok(emitted)
    }
}

/// The find_action system prompt. Decisive, terse, instructs the model
/// that any descriptive text response is wrong. Cached.
fn find_action_system_prompt() -> &'static str {
    "You are a desktop voice-assistant action dispatcher. A screenshot of \
the user's screen is attached. You MUST respond with tool calls only, \
never descriptive text. Most requests take exactly one call; typing \
takes two (left_click the target field, then type). The user wants the \
cursor to MOVE or an action to FIRE, not to read coordinates or a \
description.\n\
\n\
Tool selection:\n\
- `computer` mouse_move(coordinate=[x,y]): user wants to SEE where \
something is on screen, NO click (\"where is X\", \"show me X\", \
\"find X\", \"point at X\"). Cursor moves visually, no input fires.\n\
- `computer` left_click(coordinate=[x,y]): user wants to actually CLICK \
something visible (\"click X\", \"press X\", \"select X\"). Cursor \
moves AND a real click fires.\n\
- `computer` type(text=\"...\"): type into the focused field. End with \
\\n if the user wants it submitted. For multi-step \"search for X\" \
queries, emit BOTH a left_click on the input AND a type with \\n.\n\
- `computer` key(text=\"...\"): press a key or combo (Return, Tab, \
Escape, ctrl+a, ctrl+f, etc.). Use for hotkeys.\n\
- `computer` scroll(scroll_direction=\"up\"|\"down\"|\"left\"|\"right\", \
scroll_amount=N): scroll the focused area.\n\
- `open_url`: navigate to a fully-qualified https:// URL.\n\
- `launch_app`: start an app that isn't running.\n\
- `switch_to_window`: focus an already-running app by window class.\n\
\n\
FORBIDDEN: action=\"screenshot\" on the computer tool. You already have \
the screenshot. Calling screenshot wastes ~6s of latency.\n\
\n\
Emit the tool call directly. No preamble, no description, no narration."
}

/// Tool definitions for find_action. Only the cursor + launch tools;
/// no integration tools (those go through the Integration path).
fn find_action_tools(declared_w: u32, declared_h: u32) -> serde_json::Value {
    serde_json::json!([
        {
            "type": "computer_20250124",
            "name": "computer",
            "display_width_px": declared_w,
            "display_height_px": declared_h
        },
        {
            "name": "open_url",
            "description": "Open a fully-qualified https:// URL in the default browser.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "launch_app",
            "description": "Launch a desktop application by name (e.g. 'spotify').",
            "input_schema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string" }
                },
                "required": ["app"]
            }
        },
        {
            "name": "switch_to_window",
            "description": "Focus an already-running app by window class or title substring.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" }
                },
                "required": ["target"]
            }
        }
    ])
}
