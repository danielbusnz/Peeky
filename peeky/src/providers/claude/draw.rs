//! Draws on the user's screen. Used when `draw_cue` recognizes a drawing
//! request. One Claude call that sees the screenshot and answers with `draw`
//! tool calls; each mark fires as soon as its block finishes streaming,
//! so the pencil starts moving while the rest is still on its way.

use super::{Action, Claude};
use crate::ink::{Color, Mark, Point, Shape};
use crate::screenshot::pick_declared_resolution;
use crate::tuning::DRAW_MAX_TOKENS;

impl Claude {
    /// Draw what `prompt` asks for, handing each mark to `on_action`. Claude
    /// may produce none that parse.
    #[allow(clippy::too_many_arguments)]
    pub async fn draw<F>(
        &self,
        prompt: &str,
        image_b64: &str,
        window_x: i64,
        window_y: i64,
        window_width: i64,
        window_height: i64,
        mut on_action: F,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        F: FnMut(Action),
    {
        let (declared_w, declared_h) = pick_declared_resolution(window_width, window_height);
        let body = serde_json::json!({
            // Haiku finds things on screen but can't compose a picture. Sonnet
            // rejects a forced tool choice, so the prompt asks for tools only.
            "model": "claude-sonnet-5-6",
            "output_config": { "effort": "low" },
            "max_tokens": DRAW_MAX_TOKENS,
            "stream": true,
            "system": [{
                "type": "text",
                "text": DRAW_SYSTEM_PROMPT,
                "cache_control": { "type": "ephemeral" }
            }],
            "tools": [draw_tool()],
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
                    {
                        "type": "text",
                        "text": format!(
                            "The screenshot is {declared_w}x{declared_h} pixels. \
                             The user said: \"{prompt}\". Draw it."
                        )
                    }
                ]
            }]
        });

        let screen = Screen {
            x: window_x as f64,
            y: window_y as f64,
            scale_x: window_width as f64 / declared_w as f64,
            scale_y: window_height as f64 / declared_h as f64,
            declared: (declared_w as f64, declared_h as f64),
        };
        self.stream_tool_calls("draw", &body, |_, input| {
            let Some(mark) = parse_mark(input, &screen) else {
                eprintln!("[draw] unusable mark: {input}");
                return;
            };
            on_action(Action::Draw(mark));
        })
        .await
    }
}

const DRAW_SYSTEM_PROMPT: &str = "You are the pencil of a desktop voice assistant. A screenshot of the \
user's screen is attached, and whatever you draw appears on top of it. \
Respond only with `draw` tool calls, one per mark, in the order a person \
would draw them. Coordinates are screenshot pixels, [x, y] from the \
top-left.\n\
\n\
Marking something on screen (\"circle the play button\", \"arrow to \
settings\", \"underline the title\"): find it in the screenshot and use \
its real position.\n\
- circle_around: points = the top-left and bottom-right corners of the \
thing itself. The loop is drawn outside it, so do not add a margin.\n\
- arrow: points = tail, then tip. Stop the tip just short of the target, \
with the tail 100 to 200 pixels away over empty space.\n\
- underline: a line just below the text, as wide as the text.\n\
Usually one mark is enough. Add a text label only if asked.\n\
\n\
Drawing a picture (\"draw a cat\"): fill a square about 400 pixels wide, \
in the emptiest part of the screen unless told where. Work out where every \
part goes first, so that parts touch or overlap where they join (ears \
start on the head's outline, legs on the body) and the whole is symmetric \
where it should be. Make it a clear and charming cartoon of 8 to 18 marks: \
big outlines first, then the features that make it recognizable. Use \
ellipse for round parts, including eyes, polyline for anything with \
straight edges or sharp corners (roofs, ears, stars), and path for curves, \
5 to 15 points; repeat the first point at the end to close a shape. Never \
use circle_around in a picture.\n\
\n\
Writing (\"write hello\"): use text, exactly the words asked for, in an \
empty area. points = its top-left corner, size = capital letter height (50 \
unless asked otherwise).\n\
\n\
If the screenshot already shows a drawing and the user refers to it (\"add \
a hat\"), place the new marks against it.\n\
\n\
Colors: use the one the user names, else ones that stand out from what is \
behind the mark. Never black, blue or purple on a dark screen, never white \
or yellow on a light one.";

fn draw_tool() -> serde_json::Value {
    serde_json::json!({
        "name": "draw",
        "description": "Draw one mark on the user's screen.",
        "input_schema": {
            "type": "object",
            "properties": {
                "shape": {
                    "type": "string",
                    "enum": ["circle_around", "arrow", "line", "box", "ellipse", "path", "polyline", "text"]
                },
                "points": {
                    "type": "array",
                    "items": { "type": "array", "items": { "type": "number" } },
                    "description": "Always [x, y] pairs, even for one point: [[x, y]]. \
                        circle_around, box, ellipse: two opposite corners. \
                        arrow: tail, tip. line: both ends. path, polyline: every point in order. \
                        text: the top-left corner."
                },
                "text": { "type": "string", "description": "Only for shape text." },
                "size": { "type": "number", "description": "Only for shape text: capital height in pixels." },
                "color": { "type": "string", "enum": Color::NAMES }
            },
            "required": ["shape", "points", "color"]
        }
    })
}

/// Maps screenshot pixels to screen coordinates.
struct Screen {
    x: f64,
    y: f64,
    scale_x: f64,
    scale_y: f64,
    declared: (f64, f64),
}

impl Screen {
    fn map(&self, x: f64, y: f64) -> Point {
        (
            self.x + x.clamp(0.0, self.declared.0) * self.scale_x,
            self.y + y.clamp(0.0, self.declared.1) * self.scale_y,
        )
    }
}

fn parse_mark(input: &serde_json::Value, screen: &Screen) -> Option<Mark> {
    // Claude sometimes sends a nested array as its JSON text.
    let decoded;
    let raw_points = match input["points"].as_str() {
        Some(text) => {
            decoded = serde_json::from_str::<serde_json::Value>(text).ok()?;
            &decoded
        }
        None => &input["points"],
    };
    let raw_points = raw_points.as_array()?;
    // It also drops the outer brackets now and then: [x, y] for [[x, y]].
    let points: Vec<Point> = if raw_points.iter().all(|p| p.is_number()) {
        raw_points
            .as_chunks::<2>()
            .0
            .iter()
            .filter_map(|[x, y]| Some(screen.map(x.as_f64()?, y.as_f64()?)))
            .collect()
    } else {
        raw_points
            .iter()
            .filter_map(|p| Some(screen.map(p.get(0)?.as_f64()?, p.get(1)?.as_f64()?)))
            .collect()
    };
    let first = *points.first()?;
    let pair = || Some((first, *points.get(1)?));

    let shape = match input["shape"].as_str()? {
        "circle_around" => pair().map(|(a, b)| Shape::CircleAround(a, b))?,
        "arrow" => pair().map(|(a, b)| Shape::Arrow(a, b))?,
        "line" => pair().map(|(a, b)| Shape::Line(a, b))?,
        "box" => pair().map(|(a, b)| Shape::Rect(a, b))?,
        "ellipse" => pair().map(|(a, b)| Shape::Ellipse(a, b))?,
        "path" if points.len() >= 2 => Shape::Path(points),
        "polyline" if points.len() >= 2 => Shape::Polyline(points),
        "text" => {
            let text = input["text"].as_str()?.trim();
            if text.is_empty() {
                return None;
            }
            Shape::Text {
                at: first,
                text: text.to_string(),
                height: input["size"].as_f64().unwrap_or(50.0).clamp(12.0, 300.0) * screen.scale_y,
                max_x: screen.map(screen.declared.0, 0.0).0 - 20.0,
            }
        }
        _ => return None,
    };
    Some(Mark {
        shape,
        color: Color::from_name(input["color"].as_str().unwrap_or_default()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A 1280x800 screenshot of a 2560x1600 screen that starts at x=100.
    fn screen() -> Screen {
        Screen {
            x: 100.0,
            y: 0.0,
            scale_x: 2.0,
            scale_y: 2.0,
            declared: (1280.0, 800.0),
        }
    }

    #[test]
    fn points_map_from_screenshot_to_screen() {
        let input = json!({"shape": "arrow", "points": [[10, 20], [30, 40]], "color": "red"});
        assert_eq!(
            parse_mark(&input, &screen()),
            Some(Mark {
                shape: Shape::Arrow((120.0, 40.0), (160.0, 80.0)),
                color: Color::Red,
            })
        );
    }

    #[test]
    fn points_sent_as_a_string_still_parse() {
        let input = json!({"shape": "line", "points": "[[0, 0], [10, 10]]", "color": "blue"});
        assert!(parse_mark(&input, &screen()).is_some());
    }

    #[test]
    fn points_without_outer_brackets_still_parse() {
        let input = json!({"shape": "line", "points": [0, 0, 10, 20], "color": "blue"});
        let mark = parse_mark(&input, &screen()).unwrap();
        assert_eq!(mark.shape, Shape::Line((100.0, 0.0), (120.0, 40.0)));
    }

    #[test]
    fn off_screen_points_are_pulled_back() {
        let input = json!({"shape": "line", "points": [[-50, 5], [5000, 5]], "color": "blue"});
        let mark = parse_mark(&input, &screen()).unwrap();
        assert_eq!(mark.shape, Shape::Line((100.0, 10.0), (2660.0, 10.0)));
    }

    #[test]
    fn incomplete_marks_are_rejected() {
        for input in [
            json!({"shape": "circle_around", "points": [[1, 2]], "color": "red"}),
            json!({"shape": "text", "points": [[1, 2]], "text": " ", "color": "red"}),
            json!({"shape": "path", "points": [], "color": "red"}),
            json!({"shape": "spiral", "points": [[1, 2], [3, 4]], "color": "red"}),
            json!({}),
        ] {
            assert_eq!(parse_mark(&input, &screen()), None, "{input}");
        }
    }
}
