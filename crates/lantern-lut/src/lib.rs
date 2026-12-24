//! Colour lookup tables.
//!
//! A [`Lut`] is an optional 1D stage (a shaper, or a plain 1D LUT) followed by an optional 3D
//! stage. Both are plain `f32` tables. [`Lut::apply`] is the CPU reference: the display shader
//! (`lantern-render/src/lut.wgsl`) does the same arithmetic in the same order, and a GPU test
//! checks that they agree. Change one, change the other.
//!
//! Interpolation: linear for the 1D stage, **tetrahedral** for the 3D stage (as Resolve and Nuke
//! do by default). Inputs outside a stage's domain are clamped to it.

mod cube;
mod three_dl;

use std::fmt;
use std::path::Path;

pub use cube::parse_cube;
pub use three_dl::parse_3dl;

/// Largest 3D LUT accepted (256³ entries is 268 MB of `f32`; real LUTs are 17–65 points).
pub const MAX_3D_SIZE: usize = 256;
/// Largest 1D LUT accepted.
pub const MAX_1D_SIZE: usize = 1 << 20;

/// A 1D table: `size` entries of RGB, evenly spaced over `domain_min..=domain_max` per channel.
#[derive(Clone, Debug, PartialEq)]
pub struct Lut1d {
    pub size: usize,
    pub data: Vec<[f32; 3]>,
    pub domain_min: [f32; 3],
    pub domain_max: [f32; 3],
}

/// A 3D table: `size³` entries, **red changing fastest** (`index = r + g·n + b·n²`), evenly spaced
/// over `domain_min..=domain_max` per channel.
#[derive(Clone, Debug, PartialEq)]
pub struct Lut3d {
    pub size: usize,
    pub data: Vec<[f32; 3]>,
    pub domain_min: [f32; 3],
    pub domain_max: [f32; 3],
}

/// A LUT as loaded from a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Lut {
    /// `TITLE` from the file, or empty.
    pub title: String,
    /// Applied first: a shaper in front of the 3D stage, or the whole LUT for 1D files.
    pub shaper: Option<Lut1d>,
    pub cube: Option<Lut3d>,
}

/// Why a LUT file could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LutError {
    /// 1-based line in the file, when the problem is on one line.
    pub line: Option<usize>,
    pub message: String,
}

impl LutError {
    pub(crate) fn at(line: usize, message: impl Into<String>) -> Self {
        Self { line: Some(line), message: message.into() }
    }

    pub(crate) fn file(message: impl Into<String>) -> Self {
        Self { line: None, message: message.into() }
    }
}

impl fmt::Display for LutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(l) => write!(f, "line {l}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for LutError {}

impl Lut {
    /// Read a `.cube` or `.3dl` file (chosen by extension).
    pub fn load(path: &Path) -> Result<Self, LutError> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let text = std::fs::read_to_string(path).map_err(|e| LutError::file(format!("cannot read {}: {e}", path.display())))?;
        match ext.as_str() {
            "cube" => parse_cube(&text),
            "3dl" => parse_3dl(&text),
            _ => Err(LutError::file(format!("unknown LUT type '.{ext}' (expected .cube or .3dl)"))),
        }
    }

    /// File extensions [`Lut::load`] understands, lower case.
    pub const EXTENSIONS: &[&str] = &["cube", "3dl"];

    /// Apply the LUT to one RGB value (the CPU reference of the display shader).
    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let mut v = rgb;
        if let Some(s) = &self.shaper {
            v = s.apply(v);
        }
        if let Some(c) = &self.cube {
            v = c.apply(v);
        }
        v
    }
}

/// Position of `x` in a table of `n` entries over `lo..=hi`: clamped, in `0..=n-1`.
#[inline]
fn position(x: f32, lo: f32, hi: f32, n: usize) -> f32 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    // NaN input: treat as the bottom of the range, like the GPU's clamp.
    if t.is_nan() { 0.0 } else { t * (n - 1) as f32 }
}

/// Split a position into a lower index (at most `n - 2`) and a fraction.
#[inline]
fn split(p: f32, n: usize) -> (usize, f32) {
    let i = (p.floor() as usize).min(n - 2);
    (i, p - i as f32)
}

impl Lut1d {
    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let mut out = [0.0; 3];
        for c in 0..3 {
            let p = position(rgb[c], self.domain_min[c], self.domain_max[c], self.size);
            let (i, f) = split(p, self.size);
            let a = self.data[i][c];
            let b = self.data[i + 1][c];
            out[c] = a + (b - a) * f;
        }
        out
    }
}

impl Lut3d {
    #[inline]
    pub fn index(&self, r: usize, g: usize, b: usize) -> usize {
        r + g * self.size + b * self.size * self.size
    }

    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let n = self.size;
        let p = |c: usize| position(rgb[c], self.domain_min[c], self.domain_max[c], n);
        let (r, fr) = split(p(0), n);
        let (g, fg) = split(p(1), n);
        let (b, fb) = split(p(2), n);
        let at = |dr: usize, dg: usize, db: usize| self.data[self.index(r + dr, g + dg, b + db)];
        tetrahedral(at, fr, fg, fb)
    }
}

/// Tetrahedral interpolation inside one cell. `at(dr, dg, db)` gives the cell's corners.
/// Mirrors `tetra()` in `lut.wgsl` term for term.
#[inline]
fn tetrahedral(at: impl Fn(usize, usize, usize) -> [f32; 3], fr: f32, fg: f32, fb: f32) -> [f32; 3] {
    let c000 = at(0, 0, 0);
    let c111 = at(1, 1, 1);
    // Each tetrahedron walks from c000 to c111 through two more corners, ordered by the fractions.
    let (w1, a, w2, b, w3) = if fr > fg {
        if fg > fb {
            (fr, at(1, 0, 0), fg, at(1, 1, 0), fb)
        } else if fr > fb {
            (fr, at(1, 0, 0), fb, at(1, 0, 1), fg)
        } else {
            (fb, at(0, 0, 1), fr, at(1, 0, 1), fg)
        }
    } else if fb > fg {
        (fb, at(0, 0, 1), fg, at(0, 1, 1), fr)
    } else if fb > fr {
        (fg, at(0, 1, 0), fb, at(0, 1, 1), fr)
    } else {
        (fg, at(0, 1, 0), fr, at(1, 1, 0), fb)
    };
    let mut out = [0.0; 3];
    for c in 0..3 {
        out[c] = c000[c] + w1 * (a[c] - c000[c]) + w2 * (b[c] - a[c]) + w3 * (c111[c] - b[c]);
    }
    out
}

/// Parse a number token, with a line number for errors.
pub(crate) fn num(tok: &str, line: usize) -> Result<f32, LutError> {
    tok.parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| LutError::at(line, format!("'{tok}' is not a number")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Identity 3D LUT of size `n` over 0..1.
    pub(crate) fn identity3d(n: usize) -> Lut3d {
        let mut data = Vec::with_capacity(n * n * n);
        let s = |i: usize| i as f32 / (n - 1) as f32;
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    data.push([s(r), s(g), s(b)]);
                }
            }
        }
        Lut3d { size: n, data, domain_min: [0.0; 3], domain_max: [1.0; 3] }
    }

    fn close(a: [f32; 3], b: [f32; 3], tol: f32) -> bool {
        (0..3).all(|i| (a[i] - b[i]).abs() <= tol)
    }

    #[test]
    fn identity_3d_returns_input() {
        for n in [2, 3, 17, 33, 65] {
            let lut = Lut { title: String::new(), shaper: None, cube: Some(identity3d(n)) };
            for &v in &[[0.0, 0.0, 0.0], [1.0, 1.0, 1.0], [0.1, 0.5, 0.9], [0.93, 0.21, 0.47], [0.5, 0.5, 0.5]] {
                assert!(close(lut.apply(v), v, 1e-6), "n={n} {v:?} -> {:?}", lut.apply(v));
            }
        }
    }

    #[test]
    fn clamps_outside_domain() {
        let lut = Lut { title: String::new(), shaper: None, cube: Some(identity3d(5)) };
        assert_eq!(lut.apply([-0.5, 1.5, f32::NAN]), [0.0, 1.0, 0.0]);
    }

    #[test]
    fn tetrahedral_picks_the_right_tetrahedron() {
        // 2³ LUT whose corners are distinct, so each tetrahedron gives a different answer than
        // trilinear. Expected values are worked out by hand from the walk c000 -> a -> b -> c111.
        let mut lut = identity3d(2);
        // Make the output depend only on which corners are used: value = corner number (r + 2g + 4b)
        // squared, in all three channels.
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    let k = (r + 2 * g + 4 * b) as f32;
                    let i = lut.index(r, g, b);
                    lut.data[i] = [k * k; 3];
                }
            }
        }
        let v = |c: [usize; 3]| ((c[0] + 2 * c[1] + 4 * c[2]) as f32).powi(2);
        // r > g > b: c000 -> c100 -> c110 -> c111
        let (fr, fg, fb) = (0.7, 0.4, 0.1);
        let want = v([0, 0, 0]) + fr * (v([1, 0, 0]) - v([0, 0, 0])) + fg * (v([1, 1, 0]) - v([1, 0, 0])) + fb * (v([1, 1, 1]) - v([1, 1, 0]));
        assert!((lut.apply([fr, fg, fb])[0] - want).abs() < 1e-5);
        // b > g > r: c000 -> c001 -> c011 -> c111
        let (fr, fg, fb) = (0.1, 0.4, 0.7);
        let want = v([0, 0, 1]) * fb + (v([0, 1, 1]) - v([0, 0, 1])) * fg + (v([1, 1, 1]) - v([0, 1, 1])) * fr;
        assert!((lut.apply([fr, fg, fb])[0] - want).abs() < 1e-5);
        // g > r > b: c000 -> c010 -> c110 -> c111
        let (fr, fg, fb) = (0.4, 0.7, 0.1);
        let want = v([0, 1, 0]) * fg + (v([1, 1, 0]) - v([0, 1, 0])) * fr + (v([1, 1, 1]) - v([1, 1, 0])) * fb;
        assert!((lut.apply([fr, fg, fb])[0] - want).abs() < 1e-5);
    }

    #[test]
    fn linear_function_is_exact() {
        // Tetrahedral interpolation reproduces any affine function exactly.
        let n = 9;
        let f = |r: f32, g: f32, b: f32| [0.2 + 0.5 * r - 0.1 * g, 0.3 * g + 0.6 * b, 1.0 - b + 0.25 * r];
        let mut cube = identity3d(n);
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    let s = |i: usize| i as f32 / (n - 1) as f32;
                    let i = cube.index(r, g, b);
                    cube.data[i] = f(s(r), s(g), s(b));
                }
            }
        }
        let lut = Lut { title: String::new(), shaper: None, cube: Some(cube) };
        for &[r, g, b] in &[[0.13, 0.77, 0.42], [0.9, 0.05, 0.6], [0.33, 0.33, 0.99]] {
            assert!(close(lut.apply([r, g, b]), f(r, g, b), 1e-5));
        }
    }

    #[test]
    fn shaper_then_cube() {
        // Shaper squares the input over 0..4; the cube is identity.
        let n = 1025;
        let data = (0..n).map(|i| {
            let x = 4.0 * i as f32 / (n - 1) as f32;
            [x * x / 16.0; 3]
        });
        let shaper = Lut1d { size: n, data: data.collect(), domain_min: [0.0; 3], domain_max: [4.0; 3] };
        let lut = Lut { title: String::new(), shaper: Some(shaper), cube: Some(identity3d(33)) };
        let out = lut.apply([2.0, 1.0, 4.0]);
        assert!(close(out, [0.25, 0.0625, 1.0], 1e-4), "{out:?}");
    }
}
