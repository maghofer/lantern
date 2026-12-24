//! `.3dl` files (Lustre / Flame / Nuke).
//!
//! Optional first numeric line: the input positions of the grid points (the "mesh", e.g.
//! `0 64 128 … 1023`), which also gives the size. Then `n³` lines of three integers, **blue
//! changing fastest**. The output bit depth comes from a Lustre `Mesh <in> <out>` line when
//! present, otherwise from the largest value (10, 12 or 16 bit). Keywords (`3DMESH`, `LUT8`,
//! `gamma`, …) and `#` comments are skipped.
//!
//! An evenly spaced mesh becomes the 3D stage's domain; an uneven one becomes a 1D shaper that
//! maps input to grid position.

use crate::{Lut, Lut1d, Lut3d, LutError, MAX_3D_SIZE, num};

/// Size of the shaper built from an uneven mesh.
const MESH_SHAPER_SIZE: usize = 4096;

pub fn parse_3dl(text: &str) -> Result<Lut, LutError> {
    let mut mesh: Option<Vec<f32>> = None;
    let mut out_bits: Option<u32> = None;
    let mut data: Vec<[f32; 3]> = Vec::new();
    let mut last_line = 0;

    for (i, raw) in text.lines().enumerate() {
        let line_no = i + 1;
        let line = raw.split('#').next().unwrap_or("").trim();
        let Some(first) = line.split_ascii_whitespace().next() else { continue };
        // Keywords: anything whose first word is not a number (`3DMESH` starts with a digit).
        if first.parse::<f32>().is_err() {
            let mut toks = line.split_ascii_whitespace();
            if toks.next().is_some_and(|k| k.eq_ignore_ascii_case("Mesh")) {
                let (_, Some(o)) = (toks.next(), toks.next()) else {
                    return Err(LutError::at(line_no, "Mesh needs input and output bits"));
                };
                let bits = o.parse::<u32>().ok().filter(|b| (1..=32).contains(b));
                out_bits = Some(bits.ok_or_else(|| LutError::at(line_no, format!("'{o}' is not a bit depth")))?);
            }
            continue;
        }
        let vals: Vec<f32> = line.split_ascii_whitespace().map(|t| num(t, line_no)).collect::<Result<_, _>>()?;
        if vals.len() == 3 {
            data.push([vals[0], vals[1], vals[2]]);
            last_line = line_no;
        } else if mesh.is_none() && data.is_empty() {
            if !(2..=MAX_3D_SIZE).contains(&vals.len()) {
                return Err(LutError::at(line_no, format!("mesh of {} points is out of range (2..={MAX_3D_SIZE})", vals.len())));
            }
            if vals.windows(2).any(|w| w[1] <= w[0]) {
                return Err(LutError::at(line_no, "mesh points must increase"));
            }
            mesh = Some(vals);
        } else {
            return Err(LutError::at(line_no, "expected three numbers"));
        }
    }

    // A 3-point mesh line looks like a data line: 1 + 3³ rows, the first one increasing.
    if mesh.is_none() && data.len() == 28 && data[0][0] < data[0][1] && data[0][1] < data[0][2] {
        mesh = Some(data.remove(0).to_vec());
    }

    let n = match &mesh {
        Some(m) => m.len(),
        None => {
            let n = (data.len() as f64).cbrt().round() as usize;
            if !(2..=MAX_3D_SIZE).contains(&n) || n * n * n != data.len() {
                return Err(LutError::file(format!("{} entries is not a cube of a size in 2..={MAX_3D_SIZE}", data.len())));
            }
            n
        }
    };
    if data.len() != n * n * n {
        let line = if data.len() > n * n * n { Some(last_line) } else { None };
        return Err(LutError { line, message: format!("expected {} entries for a {n}-point mesh, found {}", n * n * n, data.len()) });
    }

    let peak = data.iter().flatten().fold(0.0f32, |m, &v| m.max(v));
    let out_max = match out_bits {
        Some(b) => ((1u64 << b) - 1) as f32,
        None => bit_max(peak),
    };

    // Reorder from blue-fastest to red-fastest and normalize.
    let mut cube = vec![[0.0f32; 3]; n * n * n];
    for (k, v) in data.iter().enumerate() {
        let (b, g, r) = (k % n, (k / n) % n, k / (n * n));
        cube[r + g * n + b * n * n] = [v[0] / out_max, v[1] / out_max, v[2] / out_max];
    }

    let (shaper, lo, hi) = match mesh {
        None => (None, 0.0, 1.0),
        Some(m) => {
            let in_max = bit_max(*m.last().expect("mesh has points"));
            let m: Vec<f32> = m.iter().map(|v| v / in_max).collect();
            let (lo, hi) = (m[0], m[n - 1]);
            let even = m.iter().enumerate().all(|(i, &v)| (v - (lo + (hi - lo) * i as f32 / (n - 1) as f32)).abs() <= 1e-3);
            if even {
                (None, lo, hi)
            } else {
                // Shaper over 0..1: input -> grid position / (n - 1), piecewise linear between mesh points.
                let data = (0..MESH_SHAPER_SIZE)
                    .map(|i| {
                        let x = i as f32 / (MESH_SHAPER_SIZE - 1) as f32;
                        let j = m.partition_point(|&p| p <= x).clamp(1, n - 1);
                        let t = ((x - m[j - 1]) / (m[j] - m[j - 1])).clamp(0.0, 1.0);
                        [((j - 1) as f32 + t) / (n - 1) as f32; 3]
                    })
                    .collect();
                (Some(Lut1d { size: MESH_SHAPER_SIZE, data, domain_min: [0.0; 3], domain_max: [1.0; 3] }), 0.0, 1.0)
            }
        }
    };
    Ok(Lut { title: String::new(), shaper, cube: Some(Lut3d { size: n, data: cube, domain_min: [lo; 3], domain_max: [hi; 3] }) })
}

/// Full-scale code of the smallest common bit depth that holds `peak`.
fn bit_max(peak: f32) -> f32 {
    match peak {
        p if p <= 1.0 => 1.0,
        p if p <= 1023.0 => 1023.0,
        p if p <= 4095.0 => 4095.0,
        p if p <= 65535.0 => 65535.0,
        p => p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_cube;

    /// A 3dl with mesh `0 512 1023` (3 points, 10-bit in) of `f`, 12-bit out, blue fastest.
    fn text_3dl(n: usize, f: impl Fn(f32, f32, f32) -> [f32; 3]) -> String {
        let mesh: Vec<String> = (0..n).map(|i| ((i * 1023) as f32 / (n - 1) as f32).round().to_string()).collect();
        let mut s = format!("# test\n3DMESH\nMesh 4 12\n{}\n", mesh.join(" "));
        for r in 0..n {
            for g in 0..n {
                for b in 0..n {
                    let v = |i: usize| i as f32 / (n - 1) as f32;
                    let o = f(v(r), v(g), v(b));
                    s += &format!("{} {} {}\n", (o[0] * 4095.0).round(), (o[1] * 4095.0).round(), (o[2] * 4095.0).round());
                }
            }
        }
        s
    }

    fn sample(r: f32, g: f32, b: f32) -> [f32; 3] {
        [(0.8 * r + 0.2 * b).powf(0.8), g * g, 0.5 * b + 0.3 * r * g]
    }

    #[test]
    fn blue_fastest_is_reordered() {
        let lut = parse_3dl(&text_3dl(3, |r, g, b| [r, g, b])).unwrap();
        let c = lut.cube.as_ref().unwrap();
        // In our order red is fastest: entry 1 is (0.5, 0, 0).
        assert!((c.data[1][0] - 0.5).abs() < 1e-3 && c.data[1][2] == 0.0);
        let out = lut.apply([0.3, 0.6, 0.9]);
        assert!((0..3).all(|i| (out[i] - [0.3, 0.6, 0.9][i]).abs() < 1e-3), "{out:?}");
    }

    #[test]
    fn same_lut_as_cube_and_3dl_agree() {
        let n = 17;
        let mut cube = format!("LUT_3D_SIZE {n}\n");
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    let v = |i: usize| i as f32 / (n - 1) as f32;
                    let o = sample(v(r), v(g), v(b));
                    cube += &format!("{} {} {}\n", o[0], o[1], o[2]);
                }
            }
        }
        let a = parse_cube(&cube).unwrap();
        let b = parse_3dl(&text_3dl(n, sample)).unwrap();
        for &v in &[[0.1, 0.2, 0.3], [0.77, 0.5, 0.01], [0.95, 0.95, 0.4]] {
            let (x, y) = (a.apply(v), b.apply(v));
            // 12-bit rounding of the 3dl outputs, plus the mesh's rounded positions.
            assert!((0..3).all(|i| (x[i] - y[i]).abs() < 2e-3), "{v:?}: cube {x:?} 3dl {y:?}");
        }
    }

    #[test]
    fn bit_depth_from_values_without_mesh_line() {
        let mut s = String::new();
        for r in 0..2 {
            for g in 0..2 {
                for b in 0..2 {
                    s += &format!("{} {} {}\n", r * 1023, g * 1023, b * 1023);
                }
            }
        }
        let lut = parse_3dl(&s).unwrap();
        assert_eq!(lut.apply([1.0, 0.0, 1.0]), [1.0, 0.0, 1.0]);
    }

    #[test]
    fn uneven_mesh_becomes_a_shaper() {
        // Grid points at 0, 256, 1023: input 128/1023 sits halfway into the first cell.
        let mut s = String::from("0 256 1023\n");
        for r in 0..3 {
            for g in 0..3 {
                for b in 0..3 {
                    let v = |i: usize| (i * 1023 / 2) as f32;
                    s += &format!("{} {} {}\n", v(r), v(g), v(b));
                }
            }
        }
        let lut = parse_3dl(&s).unwrap();
        assert!(lut.shaper.is_some());
        let out = lut.apply([128.0 / 1023.0, 256.0 / 1023.0, 1.0]);
        assert!((out[0] - 0.25).abs() < 2e-3 && (out[1] - 0.5).abs() < 2e-3 && (out[2] - 1.0).abs() < 1e-3, "{out:?}");
    }

    #[test]
    fn errors() {
        assert_eq!(parse_3dl("0 341 682 1023\n0 0 0\n").unwrap_err().message, "expected 64 entries for a 4-point mesh, found 1");
        assert_eq!(parse_3dl("0 341 682 1023\n0 0 0\n1 2\n").unwrap_err().line, Some(3));
        assert_eq!(parse_3dl("0 300 200 1023\n").unwrap_err().line, Some(1));
        assert!(parse_3dl("0 0 0\n1 1 1\n").is_err()); // 2 entries is no cube
        assert_eq!(parse_3dl("0 0 y\n").unwrap_err().line, Some(1));
    }
}
