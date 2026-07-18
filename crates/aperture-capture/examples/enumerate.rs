//! Quick manual check: print the monitors and windows Aperture can capture.
//! Run with: cargo run -p aperture-capture --example enumerate

fn main() {
    println!("== Monitors ==");
    for m in aperture_capture::list_monitors() {
        println!(
            "  [{}] {}{} — {:.0}x{:.0} at ({:.0},{:.0})",
            m.index,
            m.name,
            if m.primary { " *" } else { "" },
            m.bounds.width,
            m.bounds.height,
            m.bounds.x,
            m.bounds.y
        );
    }

    println!("\n== Windows (first 25) ==");
    for w in aperture_capture::list_windows().iter().take(25) {
        println!(
            "  {:.0}x{:.0}  {}",
            w.bounds.width,
            w.bounds.height,
            w.title
        );
    }
}
