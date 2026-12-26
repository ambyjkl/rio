//! The journal's records: a kind, the payload's length as a little-endian
//! `u32`, the payload. The session holder appends [`DETACHED`] itself, so
//! the numbers are a protocol: never reuse one.

/// Output the terminal parsed, its queries answered.
pub const OUTPUT: u8 = 1;
/// Output read while no terminal was there to parse it.
pub const DETACHED: u8 = 2;
/// Columns and lines as `u32`, cell width and height as `f32`.
pub const RESIZE: u8 = 3;
/// A terminal took over: the detached output before it was answered.
pub const ATTACHED: u8 = 4;
pub const CLEAR_AND_RESET: u8 = 5;
pub const CLEAR_HISTORY: u8 = 6;

pub const HEADER: usize = 5;

pub fn header(kind: u8, len: usize) -> [u8; HEADER] {
    let len = (len as u32).to_le_bytes();
    [kind, len[0], len[1], len[2], len[3]]
}

/// The complete records of `journal`. A record cut short, by a process
/// killed while it wrote one, ends the iteration.
pub fn iter(mut journal: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || {
        let header = journal.get(..HEADER)?;
        let len = u32::from_le_bytes(header[1..].try_into().ok()?) as usize;
        let payload = journal.get(HEADER..HEADER.checked_add(len)?)?;
        let kind = header[0];
        journal = &journal[HEADER + len..];
        Some((kind, payload))
    })
}
