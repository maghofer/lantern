//! Markers on frames, in a form DaVinci Resolve understands.
//!
//! A marker is a frame (or a range of frames), a colour, a name and a comment. Colour is the only
//! "kind": Resolve has no status or type, and Lantern speaks Resolve's marker language.
//!
//! - [`model`]: [`Marker`], [`Colour`] (Resolve's 16 colours).
//! - [`edl`]: Resolve's "Timeline Markers to EDL" format, read and written (verified against real
//!   Resolve 20.3 exports in `tests/fixtures`).
//! - [`store`]: the sidecar JSON file, the media identity that names it, atomic writes.
//! - [`csv`]: a plain list for other tools.
//!
//! No I/O happens outside [`store`]; everything else is pure and unit-tested.

pub mod csv;
pub mod edl;
pub mod model;
pub mod store;

pub use model::{Colour, Marker};
pub use store::{MarkerFile, MediaId};
