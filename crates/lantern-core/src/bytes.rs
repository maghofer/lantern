//! Random-access bytes: a file, a part of one (a file inside an ISO image), or several parts
//! joined (a DVD title's cells across its VOB files). Movies are decoded from these through
//! FFmpeg's custom I/O, so nothing has to be extracted first.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Bytes that can be read at any offset, from any thread.
pub trait ByteSource: Send + Sync {
    /// Total length in bytes.
    fn len(&self) -> u64;
    /// Read up to `buf.len()` bytes at `pos`; 0 at or past the end.
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> std::io::Result<usize>;
    /// For messages: what these bytes are.
    fn name(&self) -> String;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fill `buf` completely from `pos`, or fail with `UnexpectedEof`.
    fn read_exact_at(&self, mut pos: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
        while !buf.is_empty() {
            let n = self.read_at(pos, buf)?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            pos += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }
}

/// A whole file. Opened once; positioned reads need no shared cursor.
pub struct FileBytes {
    file: std::fs::File,
    len: u64,
    path: PathBuf,
}

impl FileBytes {
    pub fn open(path: &Path) -> std::io::Result<FileBytes> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(FileBytes { file, len, path: path.to_path_buf() })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl ByteSource for FileBytes {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, pos: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        if pos >= self.len {
            return Ok(0);
        }
        let n = buf.len().min((self.len - pos) as usize);
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            self.file.seek_read(&mut buf[..n], pos)
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_at(&mut buf[..n], pos)
        }
    }

    fn name(&self) -> String {
        self.path.display().to_string()
    }
}

/// Bytes in memory (tests, small files).
pub struct MemBytes {
    pub data: Arc<Vec<u8>>,
    pub name: String,
}

impl ByteSource for MemBytes {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&self, pos: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(rest) = self.data.get(pos.min(self.data.len() as u64) as usize..) else { return Ok(0) };
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }

    fn name(&self) -> String {
        self.name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_reads() {
        let m = MemBytes { data: Arc::new((0..100u8).collect()), name: "m".into() };
        let mut b = [0u8; 8];
        assert_eq!(m.read_at(96, &mut b).unwrap(), 4);
        assert_eq!(&b[..4], &[96, 97, 98, 99]);
        assert_eq!(m.read_at(100, &mut b).unwrap(), 0);
        assert_eq!(m.read_at(1000, &mut b).unwrap(), 0);
        m.read_exact_at(10, &mut b).unwrap();
        assert_eq!(b[0], 10);
        assert!(m.read_exact_at(95, &mut b).is_err());
    }
}
