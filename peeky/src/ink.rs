//! Geometry of on-screen drawing: what a requested shape looks like as pencil
//! strokes. Pure math, so every overlay backend can share it. The animation
//! and pixels live in `ai_cursor/ink_layer.rs`.

pub type Point = (f64, f64);

/// One thing to draw, in screen coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    pub shape: Shape,
    pub color: Color,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    Line(Point, Point),
    /// From tail to tip.
    Arrow(Point, Point),
    /// Opposite corners.
    Rect(Point, Point),
    /// Opposite corners of the ellipse's bounding box.
    Ellipse(Point, Point),
    /// A loose loop around the thing whose opposite corners are given.
    CircleAround(Point, Point),
    /// A freehand curve through every point.
    Path(Vec<Point>),
    /// Straight lines from point to point.
    Polyline(Vec<Point>),
    /// Handwriting. `at` is the top-left corner, `height` that of a capital,
    /// and lines wrap before `max_x`.
    Text {
        at: Point,
        text: String,
        height: f64,
        max_x: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    /// Peeky's own color.
    #[default]
    Orange,
    Red,
    Yellow,
    Green,
    Blue,
    Purple,
    Pink,
    Black,
    White,
}

impl Color {
    pub const NAMES: [&str; 9] = [
        "orange", "red", "yellow", "green", "blue", "purple", "pink", "black", "white",
    ];

    /// Unknown names get the default rather than losing the drawing.
    pub fn from_name(name: &str) -> Self {
        match name.trim().to_lowercase().as_str() {
            "red" => Self::Red,
            "yellow" => Self::Yellow,
            "green" => Self::Green,
            "blue" => Self::Blue,
            "purple" => Self::Purple,
            "pink" => Self::Pink,
            "black" => Self::Black,
            "white" => Self::White,
            _ => Self::Orange,
        }
    }

    pub fn rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Orange => (255, 140, 0),
            Self::Red => (235, 50, 45),
            Self::Yellow => (250, 205, 20),
            Self::Green => (40, 175, 80),
            Self::Blue => (35, 125, 245),
            Self::Purple => (150, 80, 225),
            Self::Pink => (245, 95, 165),
            Self::Black => (25, 25, 25),
            Self::White => (250, 250, 250),
        }
    }
}

const PEN_WIDTH: f64 = 4.0;

impl Mark {
    /// The strokes to draw, in order. Each is a polyline the pencil follows
    /// without lifting.
    pub fn strokes(&self) -> Vec<Vec<Point>> {
        match &self.shape {
            Shape::Line(a, b) => vec![vec![*a, *b]],
            Shape::Arrow(tail, tip) => arrow(*tail, *tip),
            Shape::Rect(a, b) => vec![vec![*a, (b.0, a.1), *b, (a.0, b.1), *a]],
            Shape::Ellipse(a, b) => vec![ellipse(*a, *b, 0.0)],
            Shape::CircleAround(a, b) => {
                // An ellipse inscribed in the box would cut its corners off,
                // so push it out past them.
                let grow = |half: f64| half * 0.2 + 10.0;
                let (gx, gy) = (grow((b.0 - a.0).abs() / 2.0), grow((b.1 - a.1).abs() / 2.0));
                let (x0, x1) = (a.0.min(b.0) - gx, a.0.max(b.0) + gx);
                let (y0, y1) = (a.1.min(b.1) - gy, a.1.max(b.1) + gy);
                vec![ellipse((x0, y0), (x1, y1), 0.08)]
            }
            Shape::Path(points) => vec![smooth(points)],
            Shape::Polyline(points) => vec![points.clone()],
            Shape::Text {
                at,
                text,
                height,
                max_x,
            } => write_text(*at, text, *height, *max_x),
        }
    }

    /// Pencil thickness. Small handwriting needs a finer point to stay legible.
    pub fn width(&self) -> f64 {
        match &self.shape {
            Shape::Text { height, .. } => (height * 0.11).clamp(1.5, PEN_WIDTH),
            _ => PEN_WIDTH,
        }
    }
}

fn arrow(tail: Point, tip: Point) -> Vec<Vec<Point>> {
    let (dx, dy) = (tip.0 - tail.0, tip.1 - tail.1);
    let len = dx.hypot(dy);
    if len < 1.0 {
        return vec![vec![tail, tip]];
    }
    let head = (len * 0.35).clamp(8.0, 26.0);
    let back = dy.atan2(dx) + std::f64::consts::PI;
    let barb = |spread: f64| {
        let angle = back + spread;
        (tip.0 + head * angle.cos(), tip.1 + head * angle.sin())
    };
    vec![vec![tail, tip], vec![barb(0.5), tip, barb(-0.5)]]
}

/// Ellipse in the box `a`-`b`. `overshoot` makes the loop spiral by that
/// fraction and run past its start, the way a quick hand-drawn circle does.
fn ellipse(a: Point, b: Point, overshoot: f64) -> Vec<Point> {
    const STEPS: usize = 72;
    let (cx, cy) = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let (rx, ry) = ((b.0 - a.0).abs() / 2.0, (b.1 - a.1).abs() / 2.0);
    let sweep = std::f64::consts::TAU * (1.0 + overshoot);
    (0..=STEPS)
        .map(|i| {
            let t = i as f64 / STEPS as f64;
            let angle = -2.0 + sweep * t;
            let r = 1.0 + overshoot * (t - 0.5);
            (cx + rx * r * angle.cos(), cy + ry * r * angle.sin())
        })
        .collect()
}

/// Catmull-Rom curve through `points`. Joins up smoothly if the path closes.
fn smooth(points: &[Point]) -> Vec<Point> {
    const STEPS: usize = 16;
    let n = points.len();
    if n < 3 {
        return points.to_vec();
    }
    let closed = points[0] == points[n - 1];
    let mut out = vec![points[0]];
    for i in 0..n - 1 {
        let (p1, p2) = (points[i], points[i + 1]);
        let p0 = match i {
            0 if closed => points[n - 2],
            0 => p1,
            _ => points[i - 1],
        };
        let p3 = match i + 2 {
            j if j < n => points[j],
            _ if closed => points[1],
            _ => p2,
        };
        for step in 1..=STEPS {
            let t = step as f64 / STEPS as f64;
            let at = |a: f64, b: f64, c: f64, d: f64| {
                0.5 * (2.0 * b
                    + (c - a) * t
                    + (2.0 * a - 5.0 * b + 4.0 * c - d) * t * t
                    + (3.0 * b - a - 3.0 * c + d) * t * t * t)
            };
            out.push((at(p0.0, p1.0, p2.0, p3.0), at(p0.1, p1.1, p2.1, p3.1)));
        }
    }
    out
}

// ────── handwriting ──────

/// Capital height in glyph units. Lowercase starts at 5, descenders end at 19.
const CAP: f64 = 14.0;
const LETTER_GAP: f64 = 2.8;
const SPACE: f64 = 6.0;
const LINE_HEIGHT: f64 = 24.0;
/// Rightward lean, so it reads as handwriting.
const SLANT: f64 = 0.1;

fn write_text(at: Point, text: &str, height: f64, max_x: f64) -> Vec<Vec<Point>> {
    let scale = height / CAP;
    let max_width = (max_x - at.0) / scale;
    let mut strokes = Vec::new();
    let mut line_y = 0.0;
    for line in text.lines() {
        let mut x = 0.0;
        for word in line.split_whitespace() {
            let width: f64 = word.chars().map(|c| glyph(c).0 + LETTER_GAP).sum();
            if x > 0.0 && x + width > max_width {
                x = 0.0;
                line_y += LINE_HEIGHT;
            }
            for c in word.chars() {
                let (advance, shape) = glyph(c);
                for stroke in glyph_strokes(shape) {
                    strokes.push(
                        stroke
                            .into_iter()
                            .map(|(gx, gy)| {
                                (
                                    at.0 + (x + gx + (CAP - gy) * SLANT) * scale,
                                    at.1 + (line_y + gy) * scale,
                                )
                            })
                            .collect(),
                    );
                }
                x += advance + LETTER_GAP;
            }
            x += SPACE;
        }
        line_y += LINE_HEIGHT;
    }
    strokes
}

/// Decode a glyph: strokes split by `;`, points by spaces. A leading `!` keeps
/// the corners sharp, anything else is smoothed into a curve.
fn glyph_strokes(shape: &str) -> Vec<Vec<Point>> {
    shape
        .split(';')
        .map(|stroke| {
            let (sharp, stroke) = match stroke.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, stroke),
            };
            let points: Vec<Point> = stroke
                .split(' ')
                .filter_map(|p| {
                    let (x, y) = p.split_once(',')?;
                    Some((x.parse().ok()?, y.parse().ok()?))
                })
                .collect();
            if sharp { points } else { smooth(&points) }
        })
        .collect()
}

/// Width and strokes of a character. Unknown ones are written as `?`.
#[rustfmt::skip]
fn glyph(c: char) -> (f64, &'static str) {
    match c {
        'A' => (10.0, "!0,14 5,0 10,14;2,9 8,9"),
        'B' => (9.0, "0,0 0,14;0,0 5,0 8,3 5,6.5 0,6.5;0,6.5 6,6.5 9,10 6,14 0,14"),
        'C' => (10.0, "10,3 6,0 2,2 0,7 2,12 6,14 10,11"),
        'D' => (10.0, "0,0 0,14;0,0 5,0 10,4 10,10 5,14 0,14"),
        'E' => (8.0, "!8,0 0,0 0,14 8,14;0,7 6,7"),
        'F' => (8.0, "!8,0 0,0 0,14;0,7 6,7"),
        'G' => (10.0, "10,3 6,0 2,2 0,7 2,12 6,14 10,12 10,8;10,8 6,8"),
        'H' => (9.0, "0,0 0,14;9,0 9,14;0,7 9,7"),
        'I' => (4.0, "0,0 4,0;2,0 2,14;0,14 4,14"),
        'J' => (7.0, "7,0 7,10 5,14 2,14 0,11"),
        'K' => (8.0, "0,0 0,14;!8,0 0,8 8,14"),
        'L' => (7.0, "!0,0 0,14 7,14"),
        'M' => (12.0, "!0,14 1,0 6,9 11,0 12,14"),
        'N' => (9.0, "!0,14 0,0 9,14 9,0"),
        'O' => (11.0, "5.5,0 1.5,2 0,7 1.5,12 5.5,14 9.5,12 11,7 9.5,2 5.5,0"),
        'P' => (8.0, "0,0 0,14;0,0 5,0 8,3.5 5,7 0,7"),
        'Q' => (11.0, "5.5,0 1.5,2 0,7 1.5,12 5.5,14 9.5,12 11,7 9.5,2 5.5,0;7,10 11,15"),
        'R' => (8.0, "0,0 0,14;0,0 5,0 8,3.5 5,7 0,7;4,7 8,14"),
        'S' => (9.0, "8.5,2.5 5,0 1,2 1,5 5,7 8.5,9 8.5,12 4.5,14 0,11.5"),
        'T' => (10.0, "0,0 10,0;5,0 5,14"),
        'U' => (9.0, "0,0 0,9 2,13 4.5,14 7,13 9,9 9,0"),
        'V' => (10.0, "!0,0 5,14 10,0"),
        'W' => (14.0, "!0,0 3.5,14 7,4 10.5,14 14,0"),
        'X' => (9.0, "0,0 9,14;9,0 0,14"),
        'Y' => (9.0, "!0,0 4.5,7 9,0;4.5,7 4.5,14"),
        'Z' => (9.0, "!0,0 9,0 0,14 9,14"),
        'a' => (7.0, "7,6 4,5 1,6.5 0,9.5 1,13 4,14 7,11.5;7,5 7,14"),
        'b' => (7.0, "0,0 0,14;0,8 3,5 6,6.5 7,9.5 6,13 3,14 0,11.5"),
        'c' => (6.5, "6.5,6.5 4,5 1,6.5 0,9.5 1,12.5 4,14 6.5,12.5"),
        'd' => (7.0, "7,6 4,5 1,6.5 0,9.5 1,13 4,14 7,11.5;7,0 7,14"),
        'e' => (7.0, "0,9.5 7,9.5;7,9.5 6,6 3.5,5 1,6.5 0,9.5 1,12.5 4,14 7,12.5"),
        'f' => (5.0, "5,1 3.5,0 2,2 2,14;0,5 5,5"),
        'g' => (7.0, "7,6 4,5 1,6.5 0,9.5 1,13 4,14 7,11.5;7,5 7,16 5,19 2,19 0,17.5"),
        'h' => (6.5, "0,0 0,14;0,8.5 3,5 6,6 6.5,9 6.5,14"),
        'i' => (1.0, "0.5,5 0.5,14;0.5,1.5 0.5,2"),
        'j' => (3.0, "3,5 3,16 1.5,19 0,18.5;3,1.5 3,2"),
        'k' => (6.0, "0,0 0,14;!6,5 0,10 6,14"),
        'l' => (1.0, "0.5,0 0.5,14"),
        'm' => (11.0, "0,5 0,14;0,8 2.5,5 5,6 5.5,9 5.5,14;5.5,8 8,5 10.5,6 11,9 11,14"),
        'n' => (6.5, "0,5 0,14;0,8.5 3,5 6,6 6.5,9 6.5,14"),
        'o' => (7.0, "3.5,5 1,6.5 0,9.5 1,12.5 3.5,14 6,12.5 7,9.5 6,6.5 3.5,5"),
        'p' => (7.0, "0,5 0,19;0,8 3,5 6,6.5 7,9.5 6,13 3,14 0,11.5"),
        'q' => (7.0, "7,6 4,5 1,6.5 0,9.5 1,13 4,14 7,11.5;7,5 7,19"),
        'r' => (4.5, "0,5 0,14;0,8.5 2,5.5 4.5,5"),
        's' => (6.0, "6,6.5 3,5 0.5,6.5 1,8.7 5,10 5.8,12.3 3,14 0,12.5"),
        't' => (5.0, "2,1 2,11 3,14 5,13.5;0,5 5,5"),
        'u' => (6.5, "0,5 0,11 2,14 4.5,13.5 6.5,10.5;6.5,5 6.5,14"),
        'v' => (7.0, "!0,5 3.5,14 7,5"),
        'w' => (10.0, "!0,5 2.5,14 5,7 7.5,14 10,5"),
        'x' => (6.5, "0,5 6.5,14;6.5,5 0,14"),
        'y' => (7.0, "0,5 3.5,14;7,5 1.5,19"),
        'z' => (6.0, "!0,5 6,5 0,14 6,14"),
        '0' => (8.0, "4,0 1,2 0,7 1,12 4,14 7,12 8,7 7,2 4,0"),
        '1' => (3.5, "!0,3 3,0 3,14"),
        '2' => (8.0, "0,3 3,0 7,1 7.5,4.5 4,9 0,14;0,14 8,14"),
        '3' => (8.0, "0,1.5 4,0 7.5,2.5 6.5,5.5 3,6.5;3,6.5 7,8 8,11 4.5,14 0,12.5"),
        '4' => (8.0, "!6,14 6,0 0,10 8,10"),
        '5' => (8.0, "!7,0 1,0 0.5,6;0.5,6 4.5,5 8,8.5 7,12.5 3.5,14 0,12.5"),
        '6' => (8.0, "7,1 3,1.5 0.5,6 0.5,11 4,14 7.5,12 7.5,8.5 4,6.5 0.5,9"),
        '7' => (8.0, "!0,0 8,0 3,14"),
        '8' => (8.0, "4,0 1,1.5 1,5 4,6.7 7.3,9 7.3,12.5 4,14 0.7,12.5 0.7,9 4,6.7 7,5 7,1.5 4,0"),
        '9' => (8.0, "7.5,5 4,7.5 0.5,5.5 0.5,2 4,0 7.5,2 7.5,8 5,13 1,14"),
        '.' => (1.0, "0.5,13.5 0.5,14"),
        ',' => (1.5, "1,13 1,14 0,16"),
        ':' => (1.0, "0.5,6.5 0.5,7;0.5,13.5 0.5,14"),
        ';' => (1.5, "1,6.5 1,7;1,13 1,14 0,16"),
        '!' => (1.0, "0.5,0 0.5,10;0.5,13.5 0.5,14"),
        '\'' | '\u{2019}' | '\u{2018}' => (1.0, "0.5,0 0.5,3.5"),
        '"' | '\u{201c}' | '\u{201d}' => (3.5, "0.5,0 0.5,3.5;3,0 3,3.5"),
        '-' | '\u{2013}' | '\u{2014}' => (5.0, "0,9 5,9"),
        '+' => (7.0, "0,8.5 7,8.5;3.5,5 3.5,12"),
        '=' => (7.0, "0,7 7,7;0,11 7,11"),
        '/' => (6.0, "0,15 6,-1"),
        '(' => (3.0, "3,-1 0.5,3 0,7 0.5,11 3,15"),
        ')' => (3.0, "0,-1 2.5,3 3,7 2.5,11 0,15"),
        '<' => (6.0, "!6,4.5 0,9 6,13.5"),
        '>' => (6.0, "!0,4.5 6,9 0,13.5"),
        '_' => (7.0, "0,15 7,15"),
        '*' => (6.0, "3,1 3,7;0.5,2.5 5.5,5.5;5.5,2.5 0.5,5.5"),
        '#' => (9.0, "3.5,1 2,13;7,1 5.5,13;0.5,5 9,5;0,9 8.5,9"),
        '%' => (10.0, "10,0 0,14;2,0 0,2 2,4 4,2 2,0;8,10 6,12 8,14 10,12 8,10"),
        '$' => (8.5, "8,3.5 5,1.5 1,3 1,5.5 5,7 8,8.5 8,11 4.5,12.5 0,10.5;4.5,-1 4.5,15"),
        '&' => (10.0, "10,14 2.5,4.5 2.5,1.5 5,0 7,2 6,4.5 1,8.5 0.5,12 4,14 7.5,12.5 9.5,8.5"),
        '@' => (13.0, "9,5 6,4.5 4,7 5,10 8,9.5 9,5;9,5 9.5,9.5 12.5,8 12,3 7,0 2,2 0,7 2,12 7,14 11,13"),
        _ => (7.0, "0,3 2,0 6,0.5 7,3.5 4,6.5 3.5,10;3.5,13.5 3.5,14"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(mark: &Mark) -> (f64, f64, f64, f64) {
        let strokes = mark.strokes();
        let points = strokes.iter().flatten();
        points.fold(
            (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
            |(x0, y0, x1, y1), &(x, y)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
        )
    }

    fn mark(shape: Shape) -> Mark {
        Mark {
            shape,
            color: Color::default(),
        }
    }

    fn text(text: &str, max_x: f64) -> Mark {
        mark(Shape::Text {
            at: (100.0, 100.0),
            text: text.to_string(),
            height: 28.0,
            max_x,
        })
    }

    #[test]
    fn circle_around_clears_the_target() {
        let (x0, y0, x1, y1) = bounds(&mark(Shape::CircleAround((300.0, 200.0), (100.0, 150.0))));
        assert!(x0 < 100.0 && y0 < 150.0 && x1 > 300.0 && y1 > 200.0);
    }

    #[test]
    fn arrow_head_lands_on_the_tip() {
        let strokes = mark(Shape::Arrow((0.0, 0.0), (100.0, 0.0))).strokes();
        assert_eq!(strokes[0], vec![(0.0, 0.0), (100.0, 0.0)]);
        assert_eq!(strokes[1][1], (100.0, 0.0));
        assert!(strokes[1][0].0 < 100.0 && strokes[1][2].0 < 100.0);
    }

    #[test]
    fn a_curve_passes_through_every_point() {
        let points = vec![(0.0, 0.0), (50.0, 80.0), (100.0, 0.0), (150.0, 80.0)];
        let curve = &mark(Shape::Path(points.clone())).strokes()[0];
        for p in points {
            assert!(
                curve.iter().any(|c| (c.0 - p.0).hypot(c.1 - p.1) < 0.001),
                "{p:?} missing"
            );
        }
    }

    #[test]
    fn every_printable_ascii_character_has_strokes() {
        for c in '!'..='~' {
            let (width, shape) = glyph(c);
            assert!(width > 0.0);
            for stroke in glyph_strokes(shape) {
                assert!(stroke.len() >= 2, "{c} has an empty stroke");
            }
        }
    }

    #[test]
    fn long_text_wraps_before_the_edge() {
        let (_, _, one_line_x, one_line_y) = bounds(&text("write this on my screen", 5000.0));
        assert!(one_line_x > 400.0);
        let (_, _, x1, y1) = bounds(&text("write this on my screen", 400.0));
        assert!(x1 <= 400.0, "ran to {x1}");
        assert!(y1 > one_line_y);
    }
}
