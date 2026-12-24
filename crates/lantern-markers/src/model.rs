//! The marker model.

use serde::{Deserialize, Serialize};

/// Resolve's 16 marker colours, in the order of its marker dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Colour {
    #[default]
    Blue,
    Cyan,
    Green,
    Yellow,
    Red,
    Pink,
    Purple,
    Fuchsia,
    Rose,
    Lavender,
    Sky,
    Mint,
    Lemon,
    Sand,
    Cocoa,
    Cream,
}

impl Colour {
    pub const ALL: [Colour; 16] = [
        Colour::Blue,
        Colour::Cyan,
        Colour::Green,
        Colour::Yellow,
        Colour::Red,
        Colour::Pink,
        Colour::Purple,
        Colour::Fuchsia,
        Colour::Rose,
        Colour::Lavender,
        Colour::Sky,
        Colour::Mint,
        Colour::Lemon,
        Colour::Sand,
        Colour::Cocoa,
        Colour::Cream,
    ];

    /// The name as Resolve spells it (and as it follows `ResolveColor` in an EDL).
    pub fn name(self) -> &'static str {
        match self {
            Colour::Blue => "Blue",
            Colour::Cyan => "Cyan",
            Colour::Green => "Green",
            Colour::Yellow => "Yellow",
            Colour::Red => "Red",
            Colour::Pink => "Pink",
            Colour::Purple => "Purple",
            Colour::Fuchsia => "Fuchsia",
            Colour::Rose => "Rose",
            Colour::Lavender => "Lavender",
            Colour::Sky => "Sky",
            Colour::Mint => "Mint",
            Colour::Lemon => "Lemon",
            Colour::Sand => "Sand",
            Colour::Cocoa => "Cocoa",
            Colour::Cream => "Cream",
        }
    }

    /// Case-insensitive; accepts a leading `ResolveColor`.
    pub fn from_name(s: &str) -> Option<Colour> {
        let s = s.trim();
        let s = s.strip_prefix("ResolveColor").unwrap_or(s);
        Colour::ALL.into_iter().find(|c| c.name().eq_ignore_ascii_case(s))
    }

    /// Approximate sRGB colour for drawing (Resolve's own swatches are close to these).
    pub fn rgb(self) -> [u8; 3] {
        match self {
            Colour::Blue => [51, 129, 235],
            Colour::Cyan => [34, 201, 214],
            Colour::Green => [57, 181, 74],
            Colour::Yellow => [240, 200, 40],
            Colour::Red => [225, 60, 50],
            Colour::Pink => [240, 120, 170],
            Colour::Purple => [150, 90, 210],
            Colour::Fuchsia => [210, 50, 190],
            Colour::Rose => [235, 130, 140],
            Colour::Lavender => [175, 160, 230],
            Colour::Sky => [110, 190, 240],
            Colour::Mint => [140, 220, 180],
            Colour::Lemon => [220, 230, 90],
            Colour::Sand => [215, 190, 140],
            Colour::Cocoa => [140, 95, 65],
            Colour::Cream => [245, 235, 205],
        }
    }
}

/// One marker. `frame` is a frame number of the media (the sequence's own numbering, or the movie's
/// frame index); `duration` is a length in frames, 1 for a point.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    pub id: u64,
    pub frame: i64,
    #[serde(default = "one")]
    pub duration: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub colour: Colour,
    /// Seconds since the Unix epoch.
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub modified: u64,
}

fn one() -> i64 {
    1
}

impl Marker {
    pub fn new(frame: i64, colour: Colour) -> Marker {
        Marker { id: 0, frame, duration: 1, name: String::new(), comment: String::new(), colour, created: 0, modified: 0 }
    }

    /// Last frame the marker covers.
    pub fn end_frame(&self) -> i64 {
        self.frame + self.duration.max(1) - 1
    }

    pub fn covers(&self, frame: i64) -> bool {
        (self.frame..=self.end_frame()).contains(&frame)
    }

    /// The name, or a short stand-in for display.
    pub fn title(&self) -> &str {
        if self.name.is_empty() { "Marker" } else { &self.name }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_names_round_trip() {
        for c in Colour::ALL {
            assert_eq!(Colour::from_name(c.name()), Some(c));
            assert_eq!(Colour::from_name(&format!("ResolveColor{}", c.name())), Some(c));
        }
        assert_eq!(Colour::from_name("red"), Some(Colour::Red));
        assert_eq!(Colour::from_name("Teal"), None);
    }

    #[test]
    fn range_covers() {
        let mut m = Marker::new(10, Colour::Red);
        assert!(m.covers(10) && !m.covers(11));
        m.duration = 5;
        assert_eq!(m.end_frame(), 14);
        assert!(m.covers(14) && !m.covers(15) && !m.covers(9));
        m.duration = 0; // a broken file: treated as a point
        assert_eq!(m.end_frame(), 10);
    }
}
