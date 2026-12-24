//! Animates drawings on the overlay: a pencil runs along each stroke, the
//! finished drawing stays for a while, then fades out.
//!
//! Finished ink lives in its own pixmap, so a frame only strokes the few pixels
//! the pencil moved and copies ink back under whatever the cursor uncovered.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use tiny_skia::{LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

use super::common::DirtyRect;
use crate::ink::{Color, Mark, Point};
use crate::tuning::{INK_FADE_MS, INK_HOLD_MS, INK_MAX_DRAW_SECS, INK_SPEED};

/// The pencil moves this much faster while lifted between strokes.
const LIFTED_SPEEDUP: f64 = 3.0;

enum Command {
    Draw(Mark),
    Clear,
}

static SENDER: OnceLock<Sender<Command>> = OnceLock::new();
static VISIBLE: AtomicBool = AtomicBool::new(false);

/// Draw `mark` on the screen, after any marks still being drawn. Callable from
/// any thread. No-op if the overlay isn't running.
pub fn draw(mark: Mark) {
    if let Some(sender) = SENDER.get() {
        VISIBLE.store(true, Ordering::Relaxed);
        let _ = sender.send(Command::Draw(mark));
    }
}

/// Wipe everything drawn, including marks not finished yet.
pub fn clear_drawing() {
    if let Some(sender) = SENDER.get() {
        let _ = sender.send(Command::Clear);
    }
}

/// True from the first `draw` until the drawing fades or is cleared.
pub fn drawing_visible() -> bool {
    VISIBLE.load(Ordering::Relaxed)
}

/// A stroke waiting to be drawn, in canvas pixels.
struct PendingStroke {
    points: VecDeque<Point>,
    color: Color,
    width: f64,
    started: bool,
}

pub struct InkLayer {
    receiver: Receiver<Command>,
    pending: VecDeque<PendingStroke>,
    /// Canvas pixels per second, set so what is waiting finishes in time.
    speed: f64,
    /// Where the pencil tip is while drawing.
    pen: Option<Point>,
    ink: Option<Pixmap>,
    /// Bounds of all ink on the layer.
    inked: Option<DirtyRect>,
    finished: Option<Instant>,
    last_frame: Instant,
    opacity: f32,
}

impl InkLayer {
    /// Installs the channel behind `draw` and `clear_drawing`.
    pub fn new() -> Self {
        let (sender, receiver) = channel();
        let _ = SENDER.set(sender);
        Self::with_receiver(receiver)
    }

    fn with_receiver(receiver: Receiver<Command>) -> Self {
        Self {
            receiver,
            pending: VecDeque::new(),
            speed: 0.0,
            pen: None,
            ink: None,
            inked: None,
            finished: None,
            last_frame: Instant::now(),
            opacity: 1.0,
        }
    }

    /// The pencil tip in canvas pixels, while a drawing is in progress.
    pub fn pen(&self) -> Option<Point> {
        self.pen
    }

    /// Advance the animation. Returns the canvas area whose ink changed.
    ///
    /// `scale` converts screen coordinates to canvas pixels, and `cursor` is
    /// where the pencil sets off from.
    pub fn advance(
        &mut self,
        canvas: (u32, u32),
        scale: f64,
        cursor: Option<Point>,
    ) -> Option<DirtyRect> {
        let now = Instant::now();
        // Capped so a stalled frame doesn't finish the drawing in one jump.
        let elapsed = (now - self.last_frame).as_secs_f64().min(0.05);
        self.last_frame = now;

        let mut dirty = None;
        if self
            .ink
            .as_ref()
            .is_some_and(|ink| (ink.width(), ink.height()) != canvas)
        {
            dirty = self.wipe();
        }
        while let Ok(command) = self.receiver.try_recv() {
            match command {
                Command::Clear => dirty = union(dirty, self.wipe()),
                Command::Draw(mark) => {
                    if self.ink.is_none() {
                        self.ink = Pixmap::new(canvas.0, canvas.1);
                    }
                    if self.opacity < 1.0 {
                        self.opacity = 1.0;
                        dirty = union(dirty, self.inked);
                    }
                    self.finished = None;
                    self.pen = self.pen.or(cursor);
                    let width = mark.width() * scale;
                    self.pending
                        .extend(mark.strokes().into_iter().map(|points| {
                            PendingStroke {
                                points: points
                                    .into_iter()
                                    .map(|(x, y)| (x * scale, y * scale))
                                    .collect(),
                                color: mark.color,
                                width,
                                started: false,
                            }
                        }));
                    self.speed =
                        (INK_SPEED * scale).max(self.remaining_distance() / INK_MAX_DRAW_SECS);
                }
            }
        }

        if !self.pending.is_empty() {
            dirty = union(dirty, self.move_pencil(self.speed * elapsed));
            if self.pending.is_empty() {
                self.pen = None;
                self.finished = Some(now);
            }
        } else if let Some(finished) = self.finished {
            let hold = Duration::from_millis(INK_HOLD_MS);
            if let Some(fading) = finished.elapsed().checked_sub(hold) {
                self.opacity = 1.0 - fading.as_secs_f32() / (INK_FADE_MS as f32 / 1000.0);
                dirty = union(dirty, self.inked);
                if self.opacity <= 0.0 {
                    self.wipe();
                }
            }
        }
        dirty
    }

    /// Copy the ink inside `rect` onto `canvas`, replacing what was there.
    /// `rect` must lie within the canvas, which `advance` was last given.
    pub fn copy_to(&self, canvas: &mut Pixmap, rect: DirtyRect) {
        let stride = canvas.width() as usize * 4;
        let bytes = rect.x0 as usize * 4..rect.x1 as usize * 4;
        let data = canvas.data_mut();
        for y in rect.y0 as usize..rect.y1 as usize {
            // Zero bytes are premultiplied transparent in tiny-skia's layout.
            let row = y * stride + bytes.start..y * stride + bytes.end;
            match &self.ink {
                None => data[row].fill(0),
                Some(ink) if self.opacity >= 1.0 => {
                    data[row.clone()].copy_from_slice(&ink.data()[row]);
                }
                Some(ink) => {
                    // Premultiplied, so fading scales every channel alike.
                    let fade = (self.opacity * 256.0) as u16;
                    for (to, from) in data[row.clone()].iter_mut().zip(&ink.data()[row]) {
                        *to = ((*from as u16 * fade) >> 8) as u8;
                    }
                }
            }
        }
    }

    /// Drop everything. Returns the area that had ink.
    fn wipe(&mut self) -> Option<DirtyRect> {
        VISIBLE.store(false, Ordering::Relaxed);
        self.pending.clear();
        self.pen = None;
        self.ink = None;
        self.finished = None;
        self.opacity = 1.0;
        self.inked.take()
    }

    fn remaining_distance(&self) -> f64 {
        self.pending
            .iter()
            .flat_map(|stroke| {
                stroke
                    .points
                    .iter()
                    .zip(stroke.points.iter().skip(1))
                    .map(|(a, b)| distance(*a, *b))
            })
            .sum()
    }

    /// Move the pencil `budget` pixels along the pending strokes, inking as it
    /// goes.
    fn move_pencil(&mut self, mut budget: f64) -> Option<DirtyRect> {
        let mut dirty = None;
        while budget > 0.0
            && let Some(stroke) = self.pending.front_mut()
        {
            let Some(&target) = stroke.points.front() else {
                self.pending.pop_front();
                continue;
            };
            let from = self.pen.unwrap_or(target);
            let cost = if stroke.started {
                1.0
            } else {
                1.0 / LIFTED_SPEEDUP
            };
            let gap = distance(from, target);
            let reach = budget / cost;
            let to = if gap <= reach {
                stroke.points.pop_front();
                target
            } else {
                let t = reach / gap;
                (
                    from.0 + (target.0 - from.0) * t,
                    from.1 + (target.1 - from.1) * t,
                )
            };
            budget -= gap.min(reach) * cost;
            if stroke.started
                && let Some(ink) = self.ink.as_mut()
            {
                dirty = union(dirty, Some(ink_segment(ink, from, to, stroke)));
            }
            stroke.started |= gap <= reach;
            self.pen = Some(to);
        }
        // A stroke emptied by this step's last point is finished too.
        while self.pending.front().is_some_and(|s| s.points.is_empty()) {
            self.pending.pop_front();
        }
        self.inked = union(self.inked, dirty);
        dirty
    }
}

fn ink_segment(ink: &mut Pixmap, from: Point, to: Point, stroke: &PendingStroke) -> DirtyRect {
    let (r, g, b) = stroke.color.rgb();
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color_rgba8(r, g, b, 255);
    let mut path = PathBuilder::new();
    path.move_to(from.0 as f32, from.1 as f32);
    path.line_to(to.0 as f32, to.1 as f32);
    if let Some(path) = path.finish() {
        let pencil = Stroke {
            width: stroke.width as f32,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        ink.stroke_path(&path, &paint, &pencil, Transform::identity(), None);
    }
    let pad = stroke.width / 2.0 + 2.0;
    DirtyRect {
        x0: (from.0.min(to.0) - pad).floor() as i32,
        y0: (from.1.min(to.1) - pad).floor() as i32,
        x1: (from.0.max(to.0) + pad).ceil() as i32,
        y1: (from.1.max(to.1) + pad).ceil() as i32,
    }
}

fn distance(a: Point, b: Point) -> f64 {
    (b.0 - a.0).hypot(b.1 - a.1)
}

fn union(a: Option<DirtyRect>, b: Option<DirtyRect>) -> Option<DirtyRect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.union(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ink::Shape;

    const CANVAS: (u32, u32) = (200, 100);

    fn layer() -> (Sender<Command>, InkLayer) {
        let (sender, receiver) = channel();
        (sender, InkLayer::with_receiver(receiver))
    }

    fn line() -> Command {
        Command::Draw(Mark {
            shape: Shape::Line((10.0, 50.0), (190.0, 50.0)),
            color: Color::Red,
        })
    }

    fn alpha_at(layer: &InkLayer, x: u32, y: u32) -> u8 {
        let mut canvas = Pixmap::new(CANVAS.0, CANVAS.1).unwrap();
        let all = DirtyRect {
            x0: 0,
            y0: 0,
            x1: 200,
            y1: 100,
        };
        layer.copy_to(&mut canvas, all);
        canvas.pixel(x, y).unwrap().alpha()
    }

    #[test]
    fn the_line_grows_behind_the_pencil() {
        let (tx, mut layer) = layer();
        tx.send(line()).unwrap();
        layer.advance(CANVAS, 1.0, Some((10.0, 50.0)));
        layer.move_pencil(90.0);
        let (x, _) = layer.pen().unwrap();
        assert!((100.0..110.0).contains(&x), "pencil at {x}");
        assert_eq!(alpha_at(&layer, 60, 50), 255);
        assert_eq!(alpha_at(&layer, 150, 50), 0);

        layer.move_pencil(500.0);
        assert!(layer.pending.is_empty());
        assert_eq!(alpha_at(&layer, 150, 50), 255);
    }

    #[test]
    fn a_lifted_pencil_leaves_no_ink() {
        let (tx, mut layer) = layer();
        tx.send(line()).unwrap();
        layer.advance(CANVAS, 1.0, Some((10.0, 5.0)));
        layer.move_pencil(500.0);
        assert_eq!(alpha_at(&layer, 10, 25), 0);
        assert_eq!(alpha_at(&layer, 100, 50), 255);
    }

    #[test]
    fn clearing_mid_stroke_wipes_ink_and_what_was_left() {
        let (tx, mut layer) = layer();
        tx.send(line()).unwrap();
        layer.advance(CANVAS, 1.0, None);
        layer.move_pencil(60.0);
        tx.send(Command::Clear).unwrap();
        let dirty = layer.advance(CANVAS, 1.0, None);
        assert!(dirty.is_some(), "the old ink must be repainted away");
        assert!(layer.pending.is_empty() && layer.pen().is_none());
        assert_eq!(alpha_at(&layer, 30, 50), 0);
    }

    #[test]
    fn a_finished_drawing_fades_and_goes_away() {
        let (tx, mut layer) = layer();
        tx.send(line()).unwrap();
        layer.advance(CANVAS, 1.0, None);
        layer.move_pencil(500.0);

        let ago = |ms| Instant::now().checked_sub(Duration::from_millis(ms));
        layer.finished = ago(INK_HOLD_MS + INK_FADE_MS / 2);
        layer.advance(CANVAS, 1.0, None);
        assert!((60..200).contains(&alpha_at(&layer, 100, 50)));

        layer.finished = ago(INK_HOLD_MS + INK_FADE_MS + 50);
        assert!(layer.advance(CANVAS, 1.0, None).is_some());
        assert_eq!(alpha_at(&layer, 100, 50), 0);
    }
}
