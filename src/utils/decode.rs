//! Decodes a gzip or zlib body by its magic bytes, so an upstream error stays readable.

use std::borrow::Cow;
use std::io::Read;

use flate2::read::{GzDecoder, ZlibDecoder};

/// Most bytes the decoder returns, so a compression bomb cannot grow the buffer.
const MAX_DECODED_BYTES: u64 = 256 * 1024;
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// The body unpacked when it starts with the gzip or zlib magic bytes, else the body itself.
/// A body that does not unpack is returned unchanged.
#[must_use]
pub fn decode_body(body: &[u8]) -> Cow<'_, [u8]> {
    let mut out = Vec::new();
    let read = if body.starts_with(&GZIP_MAGIC) {
        GzDecoder::new(body)
            .take(MAX_DECODED_BYTES)
            .read_to_end(&mut out)
    } else if is_zlib(body) {
        ZlibDecoder::new(body)
            .take(MAX_DECODED_BYTES)
            .read_to_end(&mut out)
    } else {
        return Cow::Borrowed(body);
    };
    match read {
        Ok(_) if !out.is_empty() => Cow::Owned(out),
        _ => Cow::Borrowed(body),
    }
}

/// A zlib header: method 8 and a checksum that divides by 31.
fn is_zlib(body: &[u8]) -> bool {
    matches!(body, [first, second, ..]
        if first & 0x0f == 8 && (u16::from(*first) << 8 | u16::from(*second)) % 31 == 0)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::{GzEncoder, ZlibEncoder};

    use super::*;

    const TEXT: &[u8] = br#"{"error":{"code":429,"message":"quota exceeded"}}"#;

    #[test]
    fn gzip_body_is_decoded() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(TEXT).unwrap();
        assert_eq!(decode_body(&enc.finish().unwrap()).as_ref(), TEXT);
    }

    #[test]
    fn zlib_body_is_decoded() {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(TEXT).unwrap();
        assert_eq!(decode_body(&enc.finish().unwrap()).as_ref(), TEXT);
    }

    #[test]
    fn plain_and_broken_bodies_stay_as_they_are() {
        assert_eq!(decode_body(TEXT).as_ref(), TEXT);
        let broken = [0x1f, 0x8b, 0x08, 0x00, 0x01];
        assert_eq!(decode_body(&broken).as_ref(), broken);
        assert_eq!(decode_body(b"").as_ref(), b"");
    }

    #[test]
    fn output_is_capped() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&vec![b'a'; 600 * 1024]).unwrap();
        let out = decode_body(&enc.finish().unwrap()).into_owned();
        assert_eq!(out.len() as u64, MAX_DECODED_BYTES);
    }
}
