//! Quick manual check that native input-event capture is actually recording.
//!
//! Drives the cursor through a short synthetic path, then reports what the
//! capture backend saw. Use it to confirm a platform backend is wired up (and
//! that Retina point→pixel scaling is applied) without doing a full recording.
//!
//! Run with: `cargo run -p aperture-capture --example eventcheck`
//!
//! Only cursor *movement* is synthesized — never clicks, which would land on
//! whatever happens to be under the pointer. To exercise click and key capture,
//! record interactively and check `telemetry.json`.

use std::thread::sleep;
use std::time::Duration;

use aperture_capture::EventCapture;
use aperture_core::Point;

#[cfg(target_os = "macos")]
fn move_cursor(x: f64, y: f64) {
    use core_graphics::display::{CGDisplay, CGPoint};
    let _ = CGDisplay::warp_mouse_cursor_position(CGPoint::new(x, y));
}

#[cfg(not(target_os = "macos"))]
fn move_cursor(_x: f64, _y: f64) {
    // No portable warp; on other platforms move the mouse by hand while this
    // example runs.
}

fn main() {
    let monitors = aperture_capture::list_monitors();
    let Some(m) = monitors.iter().find(|m| m.primary).or_else(|| monitors.first()) else {
        eprintln!("no monitors enumerated — cannot run the check");
        std::process::exit(1);
    };
    println!(
        "display: {:.0}x{:.0} (logical points) at ({:.0},{:.0})",
        m.bounds.width, m.bounds.height, m.bounds.x, m.bounds.y
    );

    // Pretend we captured this display at 2× so the reported positions show
    // whether point→pixel scaling was applied.
    let source_w = (m.bounds.width * 2.0) as u32;
    let source_h = (m.bounds.height * 2.0) as u32;

    let capture = EventCapture::start(Point::new(m.bounds.x, m.bounds.y));

    // A small square path near the middle of the display.
    let cx = m.bounds.x + m.bounds.width / 2.0;
    let cy = m.bounds.y + m.bounds.height / 2.0;
    println!("moving the cursor through a short path…");
    for (dx, dy) in [(-80.0, -60.0), (80.0, -60.0), (80.0, 60.0), (-80.0, 60.0), (0.0, 0.0)] {
        move_cursor(cx + dx, cy + dy);
        sleep(Duration::from_millis(120));
    }

    let stream = capture.stop(source_w, source_h, 2.0);
    let moves = stream
        .events
        .iter()
        .filter(|e| matches!(e, aperture_core::InputEvent::Move { .. }))
        .count();

    println!("\ncaptured {} event(s), {moves} move(s)", stream.events.len());
    if let Some(aperture_core::InputEvent::Move { pos, .. }) = stream
        .events
        .iter()
        .find(|e| matches!(e, aperture_core::InputEvent::Move { .. }))
    {
        println!("first move at ({:.0}, {:.0}) in source pixels", pos.x, pos.y);
        println!(
            "  (display is {:.0} points wide; a value beyond that means scaling applied)",
            m.bounds.width
        );
    }

    if moves >= 2 {
        println!("\nOK — input-event capture is live on this platform.");
    } else {
        println!("\nFAIL — no movement recorded; the backend is a stub or blocked.");
        std::process::exit(1);
    }
}
