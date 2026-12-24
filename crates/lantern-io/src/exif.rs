//! The basic EXIF fields (camera, software, dates) from an EXIF block as JPEG's APP1 and PNG's
//! eXIf chunk carry it: a small TIFF structure. Anything malformed is skipped, never an error.

use lantern_core::Metadata;

/// Read the basic fields of `exif` (with or without the leading `Exif\0\0`) into `md`.
pub fn read_into(exif: &[u8], md: &mut Metadata) {
    let t = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
    let Some(r) = Reader::new(t) else { return };
    let Some(ifd0) = r.u32(4) else { return };
    let mut exif_ifd = None;
    for (tag, e) in r.entries(ifd0 as usize) {
        match tag {
            271 => md.push_opt("EXIF", "Make", r.ascii(e)),
            272 => md.push_opt("EXIF", "Model", r.ascii(e)),
            305 => md.push_opt("EXIF", "Software", r.ascii(e)),
            306 => md.push_opt("EXIF", "Modified", r.ascii(e)),
            270 => md.push_opt("EXIF", "Description", r.ascii(e)),
            315 => md.push_opt("EXIF", "Artist", r.ascii(e)),
            33432 => md.push_opt("EXIF", "Copyright", r.ascii(e)),
            274 => md.push_opt("EXIF", "Orientation", r.short(e)),
            34665 => exif_ifd = r.long(e),
            _ => {}
        }
    }
    if let Some(at) = exif_ifd {
        for (tag, e) in r.entries(at as usize) {
            match tag {
                36867 => md.push_opt("EXIF", "Taken", r.ascii(e)),
                42036 => md.push_opt("EXIF", "Lens", r.ascii(e)),
                _ => {}
            }
        }
    }
}

struct Reader<'a> {
    b: &'a [u8],
    be: bool,
}

/// One IFD entry: (type, count, offset of the value or of the 4-byte inline value).
#[derive(Clone, Copy)]
struct Entry {
    typ: u16,
    count: u32,
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Option<Self> {
        let be = match b.get(..4)? {
            [b'I', b'I', 42, 0] => false,
            [b'M', b'M', 0, 42] => true,
            _ => return None,
        };
        Some(Self { b, be })
    }

    fn u16(&self, at: usize) -> Option<u16> {
        let v: [u8; 2] = self.b.get(at..at + 2)?.try_into().ok()?;
        Some(if self.be { u16::from_be_bytes(v) } else { u16::from_le_bytes(v) })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let v: [u8; 4] = self.b.get(at..at + 4)?.try_into().ok()?;
        Some(if self.be { u32::from_be_bytes(v) } else { u32::from_le_bytes(v) })
    }

    /// The entries of the IFD at `at` (at most 512, to stay safe on garbage).
    fn entries(&self, at: usize) -> Vec<(u16, Entry)> {
        let n = self.u16(at).unwrap_or(0).min(512) as usize;
        (0..n)
            .filter_map(|i| {
                let e = at + 2 + i * 12;
                let (tag, typ, count) = (self.u16(e)?, self.u16(e + 2)?, self.u32(e + 4)?);
                let size = match typ {
                    1 | 2 | 6 | 7 => 1,
                    3 | 8 => 2,
                    4 | 9 | 11 => 4,
                    _ => 8,
                } * count as usize;
                let at = if size <= 4 { e + 8 } else { self.u32(e + 8)? as usize };
                Some((tag, Entry { typ, count, at }))
            })
            .collect()
    }

    fn ascii(&self, e: Entry) -> Option<String> {
        if e.typ != 2 {
            return None;
        }
        let raw = self.b.get(e.at..e.at + e.count as usize)?;
        let s = String::from_utf8_lossy(raw.split(|&c| c == 0).next().unwrap_or(raw));
        Some(s.trim().to_string())
    }

    fn short(&self, e: Entry) -> Option<u16> {
        (e.typ == 3).then(|| self.u16(e.at)).flatten()
    }

    fn long(&self, e: Entry) -> Option<u32> {
        match e.typ {
            4 | 13 => self.u32(e.at),
            3 => self.u16(e.at).map(u32::from),
            _ => None,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A little-endian EXIF block with Make, Orientation and an EXIF IFD holding DateTimeOriginal.
    pub fn sample() -> Vec<u8> {
        let mut b = b"Exif\0\0II*\0".to_vec();
        b.extend(8u32.to_le_bytes());
        // IFD0 at 8: 3 entries.
        let entry = |b: &mut Vec<u8>, tag: u16, typ: u16, count: u32, val: u32| {
            b.extend(tag.to_le_bytes());
            b.extend(typ.to_le_bytes());
            b.extend(count.to_le_bytes());
            b.extend(val.to_le_bytes());
        };
        b.extend(3u16.to_le_bytes());
        entry(&mut b, 271, 2, 6, 50); // "Canon\0" at 50
        entry(&mut b, 274, 3, 1, 6);
        entry(&mut b, 34665, 4, 1, 60);
        b.extend(0u32.to_le_bytes());
        b.resize(6 + 50, 0);
        b.extend(b"Canon\0");
        b.resize(6 + 60, 0);
        b.extend(1u16.to_le_bytes());
        entry(&mut b, 36867, 2, 20, 80);
        b.extend(0u32.to_le_bytes());
        b.resize(6 + 80, 0);
        b.extend(b"2026:11:11 10:00:00\0");
        b
    }

    #[test]
    fn reads_basic_fields() {
        let mut md = Metadata::default();
        read_into(&sample(), &mut md);
        assert_eq!(md.get("EXIF", "Make"), Some("Canon"));
        assert_eq!(md.get("EXIF", "Orientation"), Some("6"));
        assert_eq!(md.get("EXIF", "Taken"), Some("2026:11:11 10:00:00"));
    }

    #[test]
    fn garbage_is_ignored() {
        let mut md = Metadata::default();
        read_into(b"Exif\0\0II*\0\xff\xff\xff\x7f", &mut md);
        read_into(&[], &mut md);
        let mut cut = sample();
        cut.truncate(40);
        read_into(&cut, &mut md);
        assert!(md.entries.iter().all(|e| e.key != "Taken"));
    }
}
