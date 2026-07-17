//! `aperture-core` — the shared, platform-neutral heart of Aperture.
//!
//! Everything here is pure data + logic: geometry, the recorded input-event
//! stream, and the non-destructive project model. It has no OS or GPU
//! dependencies so it compiles and tests identically on Windows and macOS and
//! can be embedded in the CLI, the MCP server, and (later) the UI.

pub mod ease;
pub mod error;
pub mod events;
pub mod geom;
pub mod project;

pub use ease::Easing;
pub use error::CoreError;
pub use events::{EventStream, InputEvent, MouseButton};
pub use geom::{Point, Rect, Size};
pub use project::{
    Aspect, Background, Codec, Output, Project, Redaction, RedactionStyle, SourceClip, SpeedSegment,
    Style, Timeline, TimeRange, ZoomSegment, PROJECT_SCHEMA_VERSION,
};
