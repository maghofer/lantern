//! ISO 9660 (the fallback when an image has no UDF): primary volume descriptor at sector 16,
//! directory records. Enough for DVD images written as ISO 9660 only.

use std::io;
use std::sync::Arc;

use lantern_core::ByteSource;

use crate::fs::{Data, Entry, ImageFs, Node};
use crate::util::{le32, slice, u8_at};

const SECTOR: u64 = 2048;

pub(crate) struct Iso9660 {
    image: Arc<dyn ByteSource>,
    root: (u32, u32),
    label: String,
}

impl Iso9660 {
    pub(crate) fn open(image: Arc<dyn ByteSource>) -> io::Result<Iso9660> {
        for s in 16..32 {
            let mut d = vec![0u8; SECTOR as usize];
            image.read_exact_at(s * SECTOR, &mut d)?;
            if &d[1..6] != b"CD001" {
                break;
            }
            match d[0] {
                1 => {
                    let root = (le32(&d, 156 + 2), le32(&d, 156 + 10));
                    let label = String::from_utf8_lossy(slice(&d, 40, 32)).trim().to_string();
                    return Ok(Iso9660 { image, root, label });
                }
                255 => break,
                _ => {}
            }
        }
        Err(io::Error::new(io::ErrorKind::InvalidData, "no ISO 9660 primary volume descriptor"))
    }
}

impl ImageFs for Iso9660 {
    fn root(&self) -> Node {
        Node::Iso { sector: self.root.0, len: self.root.1 }
    }

    fn list(&self, dir: &Node) -> io::Result<Vec<Entry>> {
        let Node::Iso { sector, len } = *dir else { return Err(io::Error::other("not an ISO 9660 node")) };
        let mut b = vec![0u8; len as usize];
        self.image.read_exact_at(sector as u64 * SECTOR, &mut b)?;
        let mut out = Vec::new();
        let mut o = 0;
        while o < b.len() {
            let rl = u8_at(&b, o) as usize;
            if rl == 0 {
                // Records do not cross sectors: go on at the next one.
                o = (o / SECTOR as usize + 1) * SECTOR as usize;
                continue;
            }
            let flags = u8_at(&b, o + 25);
            let nl = u8_at(&b, o + 32) as usize;
            let raw = slice(&b, o + 33, nl);
            if !(nl == 1 && (raw[0] == 0 || raw[0] == 1)) {
                let mut name = String::from_utf8_lossy(raw).into_owned();
                if let Some(i) = name.find(';') {
                    name.truncate(i);
                }
                let name = name.trim_end_matches('.').to_string();
                let (ext, size) = (le32(&b, o + 2), le32(&b, o + 10));
                out.push(Entry { name, is_dir: flags & 2 != 0, size: size as u64, node: Node::Iso { sector: ext, len: size } });
            }
            o += rl;
        }
        Ok(out)
    }

    fn data(&self, file: &Node) -> io::Result<Data> {
        let Node::Iso { sector, len } = *file else { return Err(io::Error::other("not an ISO 9660 node")) };
        Ok(Data::Extents(vec![(sector as u64 * SECTOR, len as u64)]))
    }

    fn label(&self) -> String {
        self.label.clone()
    }
}
