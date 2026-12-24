//! `.cube` files (Resolve / Adobe / IRIDAS).
//!
//! Header keywords, then data lines of three numbers. With both `LUT_1D_SIZE` and `LUT_3D_SIZE`
//! (Resolve's shaper + cube files) the 1D entries come first. 3D data has red changing fastest.
//!
//! Domains: `LUT_1D_INPUT_RANGE` / `LUT_3D_INPUT_RANGE` (Resolve) set the range of each stage;
//! `DOMAIN_MIN` / `DOMAIN_MAX` (Adobe) set it for the first stage. Default 0..1.
//! Comments (`#`), blank lines, `TITLE` and unknown keywords are skipped, as Resolve does.

use crate::{Lut, Lut1d, Lut3d, LutError, MAX_1D_SIZE, MAX_3D_SIZE, num};

pub fn parse_cube(text: &str) -> Result<Lut, LutError> {
    let mut title = String::new();
    let mut size1: Option<usize> = None;
    let mut size3: Option<usize> = None;
    let mut domain: Option<([f32; 3], [f32; 3])> = None;
    let mut range1: Option<(f32, f32)> = None;
    let mut range3: Option<(f32, f32)> = None;
    let mut data: Vec<[f32; 3]> = Vec::new();
    let mut expected: Option<usize> = None;

    for (i, raw) in text.lines().enumerate() {
        let line_no = i + 1;
        let line = raw.split('#').next().unwrap_or("").trim();
        let Some(first) = line.chars().next() else { continue };

        if first.is_ascii_alphabetic() {
            let mut toks = line.split_ascii_whitespace();
            let key = toks.next().unwrap_or("");
            let args: Vec<&str> = toks.collect();
            let nums = |count: usize| -> Result<Vec<f32>, LutError> {
                if args.len() != count {
                    return Err(LutError::at(line_no, format!("{key} needs {count} value(s)")));
                }
                args.iter().map(|t| num(t, line_no)).collect()
            };
            let size = |max: usize| -> Result<usize, LutError> {
                let n = match args.as_slice() {
                    [t] => t.parse::<usize>().map_err(|_| LutError::at(line_no, format!("'{t}' is not a size")))?,
                    _ => return Err(LutError::at(line_no, format!("{key} needs one value"))),
                };
                if !(2..=max).contains(&n) {
                    return Err(LutError::at(line_no, format!("{key} {n} is out of range (2..={max})")));
                }
                Ok(n)
            };
            match key {
                "TITLE" => title = line["TITLE".len()..].trim().trim_matches('"').to_string(),
                "LUT_1D_SIZE" => size1 = Some(size(MAX_1D_SIZE)?),
                "LUT_3D_SIZE" => size3 = Some(size(MAX_3D_SIZE)?),
                "DOMAIN_MIN" => {
                    let v = nums(3)?;
                    domain.get_or_insert(([0.0; 3], [1.0; 3])).0 = [v[0], v[1], v[2]];
                }
                "DOMAIN_MAX" => {
                    let v = nums(3)?;
                    domain.get_or_insert(([0.0; 3], [1.0; 3])).1 = [v[0], v[1], v[2]];
                }
                "LUT_1D_INPUT_RANGE" => {
                    let v = nums(2)?;
                    range1 = Some((v[0], v[1]));
                }
                "LUT_3D_INPUT_RANGE" => {
                    let v = nums(2)?;
                    range3 = Some((v[0], v[1]));
                }
                _ => {} // Unknown keyword: skip, as Resolve does.
            }
            continue;
        }

        // A data line. Sizes must be known by now.
        let total = *expected.get_or_insert_with(|| size1.unwrap_or(0) + size3.map_or(0, |n| n * n * n));
        if total == 0 {
            return Err(LutError::at(line_no, "data before LUT_1D_SIZE or LUT_3D_SIZE"));
        }
        if data.len() == total {
            return Err(LutError::at(line_no, format!("more entries than the {total} the sizes call for")));
        }
        if data.capacity() == 0 {
            data.reserve_exact(total);
        }
        let mut toks = line.split_ascii_whitespace();
        let (Some(r), Some(g), Some(b), None) = (toks.next(), toks.next(), toks.next(), toks.next()) else {
            return Err(LutError::at(line_no, "expected three numbers"));
        };
        data.push([num(r, line_no)?, num(g, line_no)?, num(b, line_no)?]);
    }

    let total = size1.unwrap_or(0) + size3.map_or(0, |n| n * n * n);
    if total == 0 {
        return Err(LutError::file("no LUT_1D_SIZE or LUT_3D_SIZE"));
    }
    if data.len() != total {
        return Err(LutError::file(format!("expected {total} entries, found {}", data.len())));
    }

    let check = |(lo, hi): ([f32; 3], [f32; 3])| -> Result<([f32; 3], [f32; 3]), LutError> {
        if (0..3).all(|c| hi[c] > lo[c]) {
            Ok((lo, hi))
        } else {
            Err(LutError::file("domain maximum must be above its minimum"))
        }
    };
    let unit = ([0.0; 3], [1.0; 3]);
    let from_range = |r: (f32, f32)| ([r.0; 3], [r.1; 3]);
    // DOMAIN_* belongs to the first stage; *_INPUT_RANGE to its own stage and wins.
    let first_domain = domain.unwrap_or(unit);
    let d1 = check(range1.map(from_range).unwrap_or(first_domain))?;
    let d3 = check(range3.map(from_range).unwrap_or(if size1.is_some() { unit } else { first_domain }))?;

    let mut rest = data;
    let shaper = size1.map(|n| {
        let tail = rest.split_off(n);
        let d = std::mem::replace(&mut rest, tail);
        Lut1d { size: n, data: d, domain_min: d1.0, domain_max: d1.1 }
    });
    let cube = size3.map(|n| Lut3d { size: n, data: std::mem::take(&mut rest), domain_min: d3.0, domain_max: d3.1 });
    Ok(Lut { title, shaper, cube })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_cube_text(n: usize, header: &str) -> String {
        let mut s = format!("{header}\nLUT_3D_SIZE {n}\n");
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    let v = |i: usize| i as f32 / (n - 1) as f32;
                    s += &format!("{} {} {}\n", v(r), v(g), v(b));
                }
            }
        }
        s
    }

    #[test]
    fn parses_3d_with_header_and_comments() {
        let text = identity_cube_text(3, "# made by hand\nTITLE \"Test LUT\"\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\nLUT_IN_VIDEO_RANGE\n\n");
        let lut = parse_cube(&text).unwrap();
        assert_eq!(lut.title, "Test LUT");
        assert!(lut.shaper.is_none());
        let c = lut.cube.as_ref().unwrap();
        assert_eq!(c.size, 3);
        // Red changes fastest: entry 1 is (0.5, 0, 0).
        assert_eq!(c.data[1], [0.5, 0.0, 0.0]);
        assert_eq!(c.data[3], [0.0, 0.5, 0.0]);
        assert_eq!(lut.apply([0.25, 0.5, 0.75]), [0.25, 0.5, 0.75]);
    }

    #[test]
    fn parses_1d_with_domain() {
        let text = "LUT_1D_SIZE 3\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 2 2 2\n0 0 0\n0.5 0.25 0.1\n1 1 1\n";
        let lut = parse_cube(text).unwrap();
        assert!(lut.cube.is_none());
        let out = lut.apply([1.5, 1.0, 3.0]);
        assert!((out[0] - 0.75).abs() < 1e-6 && (out[1] - 0.25).abs() < 1e-6 && out[2] == 1.0, "{out:?}");
    }

    #[test]
    fn parses_resolve_shaper_and_cube() {
        // Shaper maps 0..4 to 0..1 linearly; cube is identity over its input range 0..1.
        let mut text = String::from("LUT_1D_SIZE 2\nLUT_1D_INPUT_RANGE 0 4\nLUT_3D_SIZE 2\nLUT_3D_INPUT_RANGE 0 1\n0 0 0\n1 1 1\n");
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    text += &format!("{r} {g} {b}\n");
                }
            }
        }
        let lut = parse_cube(&text).unwrap();
        assert_eq!(lut.shaper.as_ref().unwrap().domain_max, [4.0; 3]);
        assert_eq!(lut.cube.as_ref().unwrap().domain_max, [1.0; 3]);
        let out = lut.apply([2.0, 1.0, 3.0]);
        assert!((out[0] - 0.5).abs() < 1e-6 && (out[1] - 0.25).abs() < 1e-6 && (out[2] - 0.75).abs() < 1e-6);
    }

    #[test]
    fn errors_name_the_line() {
        let e = parse_cube("LUT_3D_SIZE 2\n0 0 0\n0 0 x\n").unwrap_err();
        assert_eq!(e.line, Some(3));
        assert!(e.message.contains("'x'"));

        let e = parse_cube("LUT_3D_SIZE 2\n0 0 0\n0 0\n").unwrap_err();
        assert_eq!((e.line, e.message.as_str()), (Some(3), "expected three numbers"));

        let e = parse_cube("LUT_3D_SIZE 2\n0 0 0\n").unwrap_err();
        assert_eq!((e.line, e.message.as_str()), (None, "expected 8 entries, found 1"));

        let e = parse_cube(&format!("{}0 0 0\n", identity_cube_text(2, ""))).unwrap_err();
        assert_eq!(e.line, Some(11));

        let e = parse_cube("LUT_3D_SIZE 999\n").unwrap_err();
        assert_eq!(e.line, Some(1));

        let e = parse_cube("0 0 0\n").unwrap_err();
        assert_eq!(e.line, Some(1));

        assert!(parse_cube("TITLE \"empty\"\n").is_err());
        assert!(parse_cube("LUT_1D_SIZE 2\nDOMAIN_MAX 0 1 1\n0 0 0\n1 1 1\n").is_err());
        assert!(parse_cube("LUT_1D_SIZE 2\n0 0 0\n1 1 inf\n").is_err());
    }

    #[test]
    fn trailing_comment_on_data_line() {
        let lut = parse_cube("LUT_1D_SIZE 2\n0 0 0 # black\n1 1 1\n").unwrap();
        assert_eq!(lut.shaper.unwrap().data[0], [0.0; 3]);
    }
}
