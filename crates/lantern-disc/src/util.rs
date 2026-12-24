//! Big- and little-endian field readers that never panic (out of range reads give 0).

pub(crate) fn u8_at(b: &[u8], o: usize) -> u8 {
    b.get(o).copied().unwrap_or(0)
}

pub(crate) fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([u8_at(b, o), u8_at(b, o + 1)])
}

pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([u8_at(b, o), u8_at(b, o + 1), u8_at(b, o + 2), u8_at(b, o + 3)])
}

pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([u8_at(b, o), u8_at(b, o + 1)])
}

pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([u8_at(b, o), u8_at(b, o + 1), u8_at(b, o + 2), u8_at(b, o + 3)])
}

pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    le32(b, o) as u64 | (le32(b, o + 4) as u64) << 32
}

/// `n` bytes from `o` (fewer at the end of `b`).
pub(crate) fn slice(b: &[u8], o: usize, n: usize) -> &[u8] {
    let a = o.min(b.len());
    &b[a..o.saturating_add(n).min(b.len()).max(a)]
}

/// Binary-coded decimal byte to its value.
pub(crate) fn bcd(v: u8) -> u32 {
    (v >> 4) as u32 * 10 + (v & 0x0F) as u32
}
