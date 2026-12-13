//! A QR code of the frontend join link as a PNG picture (TASK-097), for the
//! private chat that issues the link. The symbol comes from `qrcodegen`; the
//! PNG is written here: 8-bit grayscale, one `IDAT` of stored (uncompressed)
//! deflate blocks, so there is no compressor to depend on. A version 10
//! symbol (a link of about 170 bytes) is 520 px square, about 265 KiB.

use qrcodegen::{QrCode, QrCodeEcc};

/// Pixels per module.
const SCALE: usize = 8;
/// Light modules around the symbol, as the standard asks.
const QUIET: usize = 4;
/// Longest stored deflate block.
const BLOCK: usize = 65_535;

/// The QR code of `text` as a PNG; `None` when the text does not fit a QR
/// code.
pub fn png(text: &str) -> Option<Vec<u8>> {
    bounded_png(text, |_| true)
}

/// Reserve the scanlines, zlib buffer and complete PNG before allocating
/// any of them. The symbol is bounded by the maximum QR version.
pub(super) fn bounded_png(text: &str, reserve: impl FnOnce(usize) -> bool) -> Option<Vec<u8>> {
    let code = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let modules = usize::try_from(code.size()).ok()?;
    let side = (modules + 2 * QUIET) * SCALE;
    let size = side * (side + 1);
    if !reserve(3 * size + (128 << 10)) {
        return None;
    }
    let mut raw = Vec::with_capacity(size);
    for y in 0..side {
        raw.push(0); // filter: none
        let module_y = (y / SCALE) as i32 - QUIET as i32;
        for x in 0..side {
            let module_x = (x / SCALE) as i32 - QUIET as i32;
            // Outside the symbol `get_module` is light.
            raw.push(if code.get_module(module_x, module_y) {
                0x00
            } else {
                0xFF
            });
        }
    }
    let side = u32::try_from(side).ok()?;
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&side.to_be_bytes());
    header.extend_from_slice(&side.to_be_bytes());
    // Bit depth 8, grayscale, deflate, no filter set, no interlace.
    header.extend_from_slice(&[8, 0, 0, 0, 0]);

    let mut out = Vec::with_capacity(raw.len() + raw.len() / BLOCK * 5 + 128);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib_stored(&raw));
    chunk(&mut out, b"IEND", &[]);
    Some(out)
}

/// Length, type, data and the CRC-32 of type and data.
fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).expect("a chunk is far below 4 GiB");
    out.extend_from_slice(&len.to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// A zlib stream of stored deflate blocks.
fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / BLOCK * 5 + 16);
    out.extend_from_slice(&[0x78, 0x01]);
    let mut blocks = raw.chunks(BLOCK).peekable();
    if blocks.peek().is_none() {
        // An empty stream is one empty final block.
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    }
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let len = u16::try_from(block.len()).expect("a block is at most 65535 bytes");
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "cctg://join?v=1&agent=hub.example.org%3A52191&hook=hub.example.org%3A52192&pin=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&code=ABCD-EFGH-JKMN-PQRS";

    fn be32(bytes: &[u8]) -> u32 {
        u32::from_be_bytes(bytes.try_into().unwrap())
    }

    /// The chunks of a PNG, their CRCs checked.
    fn chunks(png: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut rest = &png[8..];
        let mut found = Vec::new();
        while !rest.is_empty() {
            let len = be32(&rest[..4]) as usize;
            let body = &rest[4..8 + len];
            assert_eq!(be32(&rest[8 + len..12 + len]), crc32(body), "crc");
            found.push((body[..4].try_into().unwrap(), body[4..].to_vec()));
            rest = &rest[12 + len..];
        }
        found
    }

    /// The raw data of a zlib stream of stored blocks.
    fn inflate_stored(zlib: &[u8]) -> Vec<u8> {
        assert_eq!(&zlib[..2], &[0x78, 0x01]);
        assert_eq!(((u16::from(zlib[0]) << 8) | u16::from(zlib[1])) % 31, 0);
        let mut at = 2;
        let mut raw = Vec::new();
        loop {
            let last = zlib[at];
            assert!(last <= 1, "a stored block");
            let len = u16::from_le_bytes([zlib[at + 1], zlib[at + 2]]);
            let nlen = u16::from_le_bytes([zlib[at + 3], zlib[at + 4]]);
            assert_eq!(nlen, !len);
            raw.extend_from_slice(&zlib[at + 5..at + 5 + usize::from(len)]);
            at += 5 + usize::from(len);
            if last == 1 {
                break;
            }
        }
        assert_eq!(be32(&zlib[at..at + 4]), adler32(&raw));
        assert_eq!(at + 4, zlib.len());
        raw
    }

    #[test]
    fn the_png_shows_the_symbol_module_by_module() {
        let png = png(LINK).unwrap();
        let code = QrCode::encode_text(LINK, QrCodeEcc::Medium).unwrap();
        let modules = code.size() as usize;
        let side = (modules + 2 * QUIET) * SCALE;
        let found = chunks(&png);
        let kinds: Vec<&[u8]> = found.iter().map(|(kind, _)| &kind[..]).collect();
        assert_eq!(kinds, [&b"IHDR"[..], b"IDAT", b"IEND"]);
        let header = &found[0].1;
        assert_eq!(be32(&header[..4]) as usize, side);
        assert_eq!(be32(&header[4..8]) as usize, side);
        assert_eq!(&header[8..], &[8, 0, 0, 0, 0]);
        let raw = inflate_stored(&found[1].1);
        assert!(raw.len() > BLOCK, "several blocks");
        assert_eq!(raw.len(), side * (side + 1));
        for (y, row) in raw.chunks(side + 1).enumerate() {
            assert_eq!(row[0], 0, "filter of row {y}");
            for (x, &pixel) in row[1..].iter().enumerate() {
                let dark = code.get_module(
                    (x / SCALE) as i32 - QUIET as i32,
                    (y / SCALE) as i32 - QUIET as i32,
                );
                assert_eq!(pixel, if dark { 0x00 } else { 0xFF }, "({x}, {y})");
            }
        }
        // The quiet zone is light.
        assert!(raw[1..=QUIET * SCALE].iter().all(|&pixel| pixel == 0xFF));
        assert!(png.len() < 10 * 1024 * 1024, "far below sendPhoto's limit");
    }

    #[test]
    fn text_too_long_for_a_qr_code_gives_none() {
        assert_eq!(png(&"x".repeat(3000)), None);
    }

    #[test]
    fn checksums_match_known_values() {
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }
}
