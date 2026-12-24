//! Draw on the screen without the mic: one real Claude call, then the overlay.
//! Usage: demo_draw "circle the search bar"
//!        demo_draw --sample    (one of every shape, no Claude call)

use peeky::ink::{Color, Mark, Shape};
use peeky::providers::claude::{Action, Claude};
use peeky::{ai_cursor, screenshot};

use std::time::Duration;

fn main() {
    let prompt = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "draw a cat".to_string());

    std::thread::spawn(move || {
        // Long enough to bring another app to the front.
        std::thread::sleep(Duration::from_secs(3));
        if prompt == "--sample" {
            sample().into_iter().for_each(ai_cursor::draw);
            wait_and_exit();
        }
        let claude = Claude::from_env(reqwest::Client::new()).expect("Claude client");
        let (x, y, w, h) = screenshot::active_workspace_geometry().expect("monitor geometry");
        let (dw, dh) = screenshot::pick_declared_resolution(w as i64, h as i64);
        let shot = screenshot::capture_resized_for_claude(x, y, w as i32, h as i32, dw, dh)
            .expect("capture failed");

        let start = std::time::Instant::now();
        let on_action = |action| {
            eprintln!("[mark +{:?}] {action:?}", start.elapsed());
            if let Action::Draw(mark) = action {
                ai_cursor::draw(mark);
            }
        };
        let (x, y, w, h) = (x as i64, y as i64, w as i64, h as i64);
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let result = rt.block_on(claude.draw(&prompt, &shot, x, y, w, h, on_action));
        println!("[done +{:?}] {result:?}", start.elapsed());

        wait_and_exit();
    });

    ai_cursor::cursor(500, 500);
}

fn wait_and_exit() -> ! {
    std::thread::sleep(Duration::from_secs(1));
    while ai_cursor::drawing_visible() {
        std::thread::sleep(Duration::from_millis(200));
    }
    std::process::exit(0);
}

fn sample() -> Vec<Mark> {
    let mark = |shape, color| Mark { shape, color };
    vec![
        mark(Shape::Rect((200.0, 200.0), (400.0, 260.0)), Color::Blue),
        mark(
            Shape::CircleAround((200.0, 200.0), (400.0, 260.0)),
            Color::Red,
        ),
        mark(Shape::Arrow((560.0, 380.0), (440.0, 270.0)), Color::Orange),
        mark(
            Shape::Text {
                at: (600.0, 360.0),
                text: "Hello from Peeky!".to_string(),
                height: 50.0,
                max_x: 1200.0,
            },
            Color::Purple,
        ),
        mark(Shape::Ellipse((250.0, 420.0), (450.0, 600.0)), Color::Green),
        mark(
            Shape::Path(vec![
                (290.0, 530.0),
                (320.0, 560.0),
                (350.0, 570.0),
                (380.0, 560.0),
                (410.0, 530.0),
            ]),
            Color::Green,
        ),
    ]
}
