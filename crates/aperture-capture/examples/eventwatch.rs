//! Passive counterpart to the `eventcheck` example: records input events for a
//! few seconds without generating any itself, then reports what it saw.
//!
//! Run this in one terminal and move the mouse (or run `eventcheck` in another)
//! to verify the capture backend observes input from *other* processes — which
//! is the only case that matters for a screen recorder.
//!
//! Run with: `cargo run -p aperture-capture --example eventwatch [seconds]`

use std::thread::sleep;
use std::time::Duration;

use aperture_capture::EventCapture;
use aperture_core::{InputEvent, Point};

fn main() {
    let secs: f64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(6.0);

    println!("watching input for {secs:.0}s — move the mouse…");
    let capture = EventCapture::start(Point::new(0.0, 0.0));
    sleep(Duration::from_secs_f64(secs));
    let stream = capture.stop(3024, 1964, secs);

    let count = |f: fn(&InputEvent) -> bool| stream.events.iter().filter(|e| f(e)).count();
    let moves = count(|e| matches!(e, InputEvent::Move { .. }));
    let clicks = count(|e| matches!(e, InputEvent::MouseDown { .. }));
    let keys = count(|e| matches!(e, InputEvent::KeyDown { .. }));

    println!("total={} moves={moves} clicks={clicks} keys={keys}", stream.events.len());
    if let Some(InputEvent::Move { pos, .. }) = stream
        .events
        .iter()
        .rev()
        .find(|e| matches!(e, InputEvent::Move { .. }))
    {
        println!("last move: ({:.0}, {:.0})", pos.x, pos.y);
    }
}
