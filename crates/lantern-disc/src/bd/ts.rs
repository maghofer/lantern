//! MPEG transport streams with 4-byte timestamps (`.m2ts`): the PES payloads of one PID.

use lantern_core::ByteSource;

use crate::util::{be16, u8_at};

const PACKET: usize = 192;

/// The PES payloads of `pid` in `src` (at most `max_bytes` of it read), joined, each with its
/// PTS (90 kHz) if it has one. Stops early once `enough` says the payloads so far suffice.
pub fn pes_payloads(src: &dyn ByteSource, pid: u16, max_bytes: u64, enough: &dyn Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut out = Vec::new();
    let len = src.len().min(max_bytes);
    let mut buf = vec![0u8; PACKET * 2048];
    let mut pos = 0u64;
    // Bytes of the PES header still to skip in the current packet run.
    let mut in_pes = false;
    while pos < len {
        let n = (((len - pos) as usize).min(buf.len()) / PACKET) * PACKET;
        if n == 0 || src.read_exact_at(pos, &mut buf[..n]).is_err() {
            break;
        }
        for p in buf[..n].as_chunks::<PACKET>().0 {
            let t = &p[4..];
            if t[0] != 0x47 {
                continue;
            }
            let this = be16(t, 1) & 0x1FFF;
            if this != pid {
                continue;
            }
            let start = t[1] & 0x40 != 0;
            let afc = (t[3] >> 4) & 3;
            let mut o = 4;
            if afc & 2 != 0 {
                o += 1 + u8_at(t, 4) as usize;
            }
            if afc & 1 == 0 || o >= t.len() {
                continue;
            }
            let mut payload = &t[o..];
            if start {
                if payload.len() < 9 || payload[..3] != [0, 0, 1] {
                    in_pes = false;
                    continue;
                }
                let hlen = payload[8] as usize;
                payload = payload.get(9 + hlen..).unwrap_or(&[]);
                in_pes = true;
            }
            if in_pes {
                out.extend_from_slice(payload);
            }
        }
        if enough(&out) {
            break;
        }
        pos += n as u64;
    }
    out
}
