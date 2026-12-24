//! A read-only UDF reader (ECMA-167 / OSTA UDF): enough for DVD-Video (UDF 1.02) and Blu-ray
//! (UDF 2.50, files in a metadata partition) images.
//!
//! Anchor at sector 256 → main volume descriptor sequence (partition and logical volume
//! descriptors) → file set descriptor → root directory. Directories are file identifier
//! descriptors; files are (extended) file entries with short, long or embedded allocation
//! descriptors.

use std::io;
use std::sync::Arc;

use lantern_core::ByteSource;

use crate::fs::{Data, Entry, ImageFs, Node};
use crate::util::{le16, le32, le64, slice, u8_at};

const SECTOR: u64 = 2048;

fn bad(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

/// How a partition reference maps logical blocks to sectors.
#[derive(Clone, Debug)]
enum Map {
    /// Sector = start + block.
    Physical { start: u32 },
    /// UDF 2.50 metadata partition: blocks are inside the metadata file, whose extents are
    /// (block in the physical partition, length in bytes).
    Metadata { start: u32, extents: Vec<(u32, u64)> },
}

pub(crate) struct Udf {
    image: Arc<dyn ByteSource>,
    block: u64,
    maps: Vec<Map>,
    root: (u16, u32),
    label: String,
}

impl Udf {
    pub(crate) fn open(image: Arc<dyn ByteSource>) -> io::Result<Udf> {
        let read = |sector: u64| -> io::Result<Vec<u8>> {
            let mut b = vec![0u8; SECTOR as usize];
            image.read_exact_at(sector * SECTOR, &mut b)?;
            Ok(b)
        };
        let anchor = read(256)?;
        if le16(&anchor, 0) != 2 {
            return Err(bad("no UDF anchor at sector 256"));
        }
        let (vds_len, vds_loc) = (le32(&anchor, 16), le32(&anchor, 20));
        let mut partitions: Vec<(u16, u32)> = Vec::new(); // (number, start)
        let mut lvd: Option<Vec<u8>> = None;
        for i in 0..(vds_len as u64 / SECTOR).clamp(1, 64) {
            let d = read(vds_loc as u64 + i)?;
            match le16(&d, 0) {
                5 => partitions.push((le16(&d, 22), le32(&d, 188))),
                6 => lvd = Some(d),
                8 => break,
                _ => {}
            }
        }
        let lvd = lvd.ok_or_else(|| bad("no UDF logical volume descriptor"))?;
        let block = le32(&lvd, 212) as u64;
        if block != SECTOR {
            return Err(bad(format!("UDF block size {block} not supported")));
        }
        let label = dstring(slice(&lvd, 84, 128));
        let fsd_loc = (le16(&lvd, 256), le32(&lvd, 252));
        let n_maps = le32(&lvd, 268) as usize;
        let start_of = |num: u16| partitions.iter().find(|p| p.0 == num).or(partitions.first()).map(|p| p.1).unwrap_or(0);
        let mut maps = Vec::new();
        let mut o = 440;
        for _ in 0..n_maps.min(8) {
            let (ty, len) = (u8_at(&lvd, o), u8_at(&lvd, o + 1) as usize);
            match ty {
                1 => maps.push(Map::Physical { start: start_of(le16(&lvd, o + 4)) }),
                2 => {
                    let id = String::from_utf8_lossy(slice(&lvd, o + 5, 23)).trim_end_matches('\0').to_string();
                    let start = start_of(le16(&lvd, o + 38));
                    if id.contains("Metadata") {
                        maps.push(Map::Metadata { start, extents: Vec::new() });
                        // Filled below, once the metadata file's entry is read.
                        let meta_loc = le32(&lvd, o + 40);
                        let fe = read(start as u64 + meta_loc as u64)?;
                        let (_, _, ads) = file_entry(&fe)?;
                        let extents = short_ads(ads).into_iter().map(|(l, b)| (b, l)).collect();
                        if let Some(Map::Metadata { extents: e, .. }) = maps.last_mut() {
                            *e = extents;
                        }
                    } else {
                        // Sparable or virtual partitions: read as physical (images have no
                        // defects to spare).
                        maps.push(Map::Physical { start });
                    }
                }
                _ => break,
            }
            o += len.max(6);
        }
        if maps.is_empty() {
            return Err(bad("UDF volume without partitions"));
        }
        let mut udf = Udf { image: image.clone(), block, maps, root: (0, 0), label };
        let fsd = udf.read_block(fsd_loc.0, fsd_loc.1)?;
        if le16(&fsd, 0) != 256 {
            return Err(bad("no UDF file set descriptor"));
        }
        udf.root = (le16(&fsd, 408), le32(&fsd, 404));
        Ok(udf)
    }

    /// The byte offset in the image of logical block `lbn` of partition reference `part`.
    fn offset(&self, part: u16, lbn: u32) -> io::Result<u64> {
        match self.maps.get(part as usize).or(self.maps.first()) {
            Some(Map::Physical { start }) => Ok((*start as u64 + lbn as u64) * self.block),
            Some(Map::Metadata { start, extents }) => {
                let mut at = lbn as u64 * self.block;
                for &(b, l) in extents {
                    if at < l {
                        return Ok((*start as u64 + b as u64) * self.block + at);
                    }
                    at -= l;
                }
                Err(bad(format!("block {lbn} is outside the UDF metadata file")))
            }
            None => Err(bad("no partition")),
        }
    }

    fn read_block(&self, part: u16, lbn: u32) -> io::Result<Vec<u8>> {
        let mut b = vec![0u8; self.block as usize];
        self.image.read_exact_at(self.offset(part, lbn)?, &mut b)?;
        Ok(b)
    }

    /// A file's data as image extents (or embedded bytes), and its length.
    fn file_data(&self, part: u16, lbn: u32) -> io::Result<(Data, u64, bool)> {
        let fe = self.read_block(part, lbn)?;
        let (len, flags, ads) = file_entry(&fe)?;
        let is_dir = u8_at(&fe, 27) == 4;
        let data = match flags & 7 {
            3 => Data::Embedded(slice(ads, 0, len as usize).to_vec()),
            0 => Data::Extents(self.extents(short_ads(ads).into_iter().map(|(l, b)| (l, part, b)).collect(), len)?),
            1 => Data::Extents(self.extents(long_ads(ads), len)?),
            _ => return Err(bad("extended allocation descriptors not supported")),
        };
        Ok((data, len, is_dir))
    }

    /// Recorded extents (length, partition, block) as image byte ranges, up to `len` bytes.
    fn extents(&self, ads: Vec<(u64, u16, u32)>, len: u64) -> io::Result<Vec<(u64, u64)>> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut left = len;
        for (l, p, b) in ads {
            if left == 0 {
                break;
            }
            let l = l.min(left);
            let o = self.offset(p, b)?;
            match out.last_mut() {
                Some(last) if last.0 + last.1 == o => last.1 += l,
                _ => out.push((o, l)),
            }
            left -= l;
        }
        Ok(out)
    }

    fn read_data(&self, data: &Data, len: u64) -> io::Result<Vec<u8>> {
        match data {
            Data::Embedded(b) => Ok(b.clone()),
            Data::Extents(x) => {
                let mut out = Vec::with_capacity(len as usize);
                for &(o, l) in x {
                    let mut b = vec![0u8; l as usize];
                    self.image.read_exact_at(o, &mut b)?;
                    out.extend_from_slice(&b);
                }
                Ok(out)
            }
        }
    }
}

/// Information length, ICB flags and the allocation descriptors of a (extended) file entry.
fn file_entry(fe: &[u8]) -> io::Result<(u64, u16, &[u8])> {
    let flags = le16(fe, 34);
    match le16(fe, 0) {
        261 => {
            let (l_ea, l_ad) = (le32(fe, 168) as usize, le32(fe, 172) as usize);
            Ok((le64(fe, 56), flags, slice(fe, 176 + l_ea, l_ad)))
        }
        266 => {
            let (l_ea, l_ad) = (le32(fe, 208) as usize, le32(fe, 212) as usize);
            Ok((le64(fe, 56), flags, slice(fe, 216 + l_ea, l_ad)))
        }
        t => Err(bad(format!("expected a UDF file entry, found tag {t}"))),
    }
}

/// Short allocation descriptors: (length, block), recorded extents only.
fn short_ads(b: &[u8]) -> Vec<(u64, u32)> {
    b.as_chunks::<8>().0.iter()
        .filter_map(|c| {
            let l = le32(c, 0);
            (l >> 30 == 0 && l & 0x3FFF_FFFF > 0).then(|| ((l & 0x3FFF_FFFF) as u64, le32(c, 4)))
        })
        .collect()
}

/// Long allocation descriptors: (length, partition, block), recorded extents only.
fn long_ads(b: &[u8]) -> Vec<(u64, u16, u32)> {
    b.as_chunks::<16>().0.iter()
        .filter_map(|c| {
            let l = le32(c, 0);
            (l >> 30 == 0 && l & 0x3FFF_FFFF > 0).then(|| ((l & 0x3FFF_FFFF) as u64, le16(c, 8), le32(c, 4)))
        })
        .collect()
}

/// An OSTA compressed Unicode string (first byte 8: one byte per character, 16: UTF-16 BE).
fn d_chars(b: &[u8]) -> String {
    match b.first() {
        Some(8) => b[1..].iter().map(|&c| c as char).collect(),
        Some(16) => {
            let u: Vec<u16> = b[1..].as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&u)
        }
        _ => String::new(),
    }
}

/// A fixed-size dstring: characters, its used length in the last byte.
fn dstring(b: &[u8]) -> String {
    let Some(&n) = b.last() else { return String::new() };
    d_chars(slice(b, 0, n as usize)).trim().to_string()
}

impl ImageFs for Udf {
    fn root(&self) -> Node {
        Node::Udf { part: self.root.0, lbn: self.root.1 }
    }

    fn list(&self, dir: &Node) -> io::Result<Vec<Entry>> {
        let Node::Udf { part, lbn } = *dir else { return Err(bad("not a UDF node")) };
        let (data, len, _) = self.file_data(part, lbn)?;
        let b = self.read_data(&data, len)?;
        let mut out = Vec::new();
        let mut o = 0;
        while o + 38 <= b.len() {
            if le16(&b, o) != 257 {
                break;
            }
            let chars = u8_at(&b, o + 18);
            let l_fi = u8_at(&b, o + 19) as usize;
            let (icb_part, icb_lbn) = (le16(&b, o + 28), le32(&b, o + 24));
            let l_iu = le16(&b, o + 36) as usize;
            let name = d_chars(slice(&b, o + 38 + l_iu, l_fi));
            // Skip the parent entry and deleted ones.
            if chars & 0x08 == 0 && chars & 0x04 == 0 && !name.is_empty() {
                let (_, size, is_dir) = match self.file_data(icb_part, icb_lbn) {
                    Ok(x) => x,
                    Err(_) => continue_entry(),
                };
                out.push(Entry { name, is_dir: is_dir || chars & 0x02 != 0, size, node: Node::Udf { part: icb_part, lbn: icb_lbn } });
            }
            o += (38 + l_iu + l_fi).div_ceil(4) * 4;
        }
        Ok(out)
    }

    fn data(&self, file: &Node) -> io::Result<Data> {
        let Node::Udf { part, lbn } = *file else { return Err(bad("not a UDF node")) };
        Ok(self.file_data(part, lbn)?.0)
    }

    fn label(&self) -> String {
        self.label.clone()
    }
}

/// An entry whose file entry cannot be read is listed empty.
fn continue_entry() -> (Data, u64, bool) {
    (Data::Embedded(Vec::new()), 0, false)
}
