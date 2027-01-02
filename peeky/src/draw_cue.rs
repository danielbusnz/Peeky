//! Recognizes requests to draw on the screen ("circle the play button", "write
//! hello on my screen") and to wipe the drawing. Deterministic, like
//! `agent_cue`: routelet has no drawing class and would send these to the click
//! path, which can only move the cursor.
//!
//! Anchored to the start of the utterance, after any politeness, so a drawing
//! word inside a normal request ("open the drawing app") never matches.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawCue {
    Draw,
    /// Wipe what's drawn. Needs no Claude call.
    Clear,
}

const LEAD_INS: [&str; 13] = [
    "hey",
    "peeky",
    "ok",
    "okay",
    "now",
    "please",
    "can you",
    "could you",
    "would you",
    "let's",
    "go ahead and",
    "i want you to",
    "just",
];

const DRAW_VERBS: [&str; 9] = [
    "draw",
    "sketch",
    "doodle",
    "scribble",
    "circle",
    "underline",
    "annotate",
    "highlight",
    "cross out",
];

const CLEAR_VERBS: [&str; 7] = [
    "clear",
    "erase",
    "remove",
    "wipe",
    "delete",
    "get rid of",
    "undo",
];

/// `drawing_visible` gates `Clear`: with nothing drawn, "delete that" is about
/// something else and must reach the normal routing.
pub fn draw_cue(transcript: &str, drawing_visible: bool) -> Option<DrawCue> {
    let words: String = transcript
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut request = words.as_str();
    while let Some(rest) = LEAD_INS.iter().find_map(|l| strip_phrase(request, l)) {
        request = rest;
    }

    if drawing_visible
        && let Some(target) = CLEAR_VERBS.iter().find_map(|v| strip_phrase(request, v))
        && is_the_drawing(target)
    {
        return Some(DrawCue::Clear);
    }
    if let Some(rest) = strip_phrase(request, "circle") {
        // "circle back to that email" is an idiom.
        return (strip_phrase(rest, "back").is_none() && !rest.is_empty()).then_some(DrawCue::Draw);
    }
    if let Some(rest) = DRAW_VERBS.iter().find_map(|v| strip_phrase(request, v)) {
        return (!rest.is_empty()).then_some(DrawCue::Draw);
    }
    // Plain "write X" means typing into a field.
    if let Some(rest) = strip_phrase(request, "write")
        && ["on my screen", "on the screen", "on screen"]
            .iter()
            .any(|place| rest.contains(place))
    {
        return Some(DrawCue::Draw);
    }
    None
}

/// Strip `phrase` off the front of `text`, on a word boundary.
fn strip_phrase<'a>(text: &'a str, phrase: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(phrase)?;
    if rest.is_empty() {
        return Some(rest);
    }
    rest.strip_prefix(' ')
}

fn is_the_drawing(target: &str) -> bool {
    matches!(
        target,
        "" | "it"
            | "that"
            | "this"
            | "them"
            | "everything"
            | "all"
            | "all of it"
            | "all that"
            | "the screen"
            | "my screen"
            | "screen"
    ) || [
        "drawing", "drawings", "doodle", "sketch", "circle", "arrow", "marks", "ink", "pencil",
    ]
    .iter()
    .any(|word| target.split(' ').any(|w| w == *word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawing_requests_match() {
        for phrase in [
            "Circle the play button.",
            "Can you draw a cat on my screen?",
            "Peeky, please underline the title",
            "Hey Peeky, can you draw an arrow to the settings icon?",
            "Okay, now draw a hat on it",
            "Write hello on my screen.",
            "highlight the search bar",
        ] {
            assert_eq!(draw_cue(phrase, false), Some(DrawCue::Draw), "{phrase}");
        }
    }

    #[test]
    fn other_requests_fall_through() {
        for phrase in [
            "Open the drawing app",
            "write hello in the chat box",
            "Circle back to that email",
            "what can you draw",
            "click the draw button",
            "drawer handles near me",
            "draw",
            "",
        ] {
            assert_eq!(draw_cue(phrase, true), None, "{phrase}");
        }
    }

    #[test]
    fn clearing_needs_something_drawn() {
        for phrase in [
            "Erase that.",
            "clear the screen",
            "Can you remove the drawing?",
            "undo",
        ] {
            assert_eq!(draw_cue(phrase, true), Some(DrawCue::Clear), "{phrase}");
            assert_eq!(draw_cue(phrase, false), None, "{phrase}");
        }
        assert_eq!(draw_cue("delete that email from Sam", true), None);
        assert_eq!(draw_cue("clear my inbox", true), None);
    }
}
