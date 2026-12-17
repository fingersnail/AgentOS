//! Decode before reporting metadata. Never hand the host a path to open.
use super::*;
use sha2::{Digest, Sha256};
use zune_core::{bytestream::ZCursor, options::DecoderOptions};

const DECODE_LIMIT: usize = 8 * MAX_BYTES;

// Check all chunks, including IDAT. A decoder may finish before consuming
// a stream's trailing chunks or ignore a checksum on compressed data.
fn png_checksums(mut bytes: &[u8]) -> bool {
    while bytes.len() >= 12 {
        let n = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        if n > bytes.len() - 12 {
            return false;
        }
        let mut crc = !0u32;
        for b in &bytes[4..n + 8] {
            crc ^= *b as u32;
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb88320 & (crc & 1).wrapping_neg());
            }
        }
        if (!crc).to_be_bytes() != bytes[n + 8..n + 12] {
            return false;
        }
        if &bytes[4..8] == b"IEND" {
            return n == 0 && bytes.len() == 12;
        }
        bytes = &bytes[12 + n..];
    }
    false
}

fn size(bytes: Option<usize>) -> Result<usize> {
    bytes
        .filter(|v| (1..=DECODE_LIMIT).contains(v))
        .ok_or_else(|| "view_image: decoded size limit".into())
}
pub(super) fn view(data: Vec<u8>, metadata: bool) -> Result<Vec<u8>> {
    let options = DecoderOptions::new_safe()
        .set_strict_mode(true)
        .set_max_width(4096)
        .set_max_height(4096)
        .inflate_set_limit(DECODE_LIMIT)
        .jpeg_set_max_scans(128);
    let input = ZCursor::new(&data[..]);
    let (format, width, height) =
        if data.starts_with(b"\x89PNG\r\n\x1a\n") && data.ends_with(b"IEND\xaeB\x60\x82") {
            let bad = "view_image: invalid PNG";
            if !png_checksums(&data[8..]) {
                return Err(bad.into());
            }
            let mut d = zune_png::PngDecoder::new_with_options(input, options);
            d.decode_headers().map_err(|_| bad)?;
            let (w, h) = d.dimensions().ok_or(bad)?;
            let mut pixels = vec![0; size(d.output_buffer_size())?];
            d.decode_into(&mut pixels).map_err(|_| bad)?;
            ("PNG", w, h)
        } else if data.starts_with(b"\xff\xd8\xff") && data.ends_with(b"\xff\xd9") {
            let bad = "view_image: invalid JPEG";
            let mut d = zune_jpeg::JpegDecoder::new_with_options(input, options);
            d.decode_headers().map_err(|_| bad)?;
            let info = d.info().ok_or(bad)?;
            let mut pixels = vec![0; size(d.output_buffer_size())?];
            d.decode_into(&mut pixels).map_err(|_| bad)?;
            ("JPEG", info.width as usize, info.height as usize)
        } else {
            return Err("view_image: expected complete PNG or JPEG".into());
        };
    if !metadata {
        return Ok(data);
    }
    let sha256 = format!("{:x}", Sha256::digest(&data));
    serde_json::to_vec(
        &serde_json::json!({"format":format,"width":width,"height":height,"sha256":sha256}),
    )
    .map_err(|_| "view_image: metadata encoding failed".into())
}

#[test]
fn verify_pixels_before_returning_image() {
    let image=decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").unwrap();
    let v: serde_json::Value = serde_json::from_slice(&view(image.clone(), true).unwrap()).unwrap();
    assert_eq!(v["width"], 1);
    assert_eq!(v["height"], 1);
    assert_eq!(v["format"], "PNG");
    assert_eq!(view(image.clone(), false).unwrap(), image);
    let mut broken = image;
    broken[42] ^= 1;
    assert!(view(broken, true).is_err());
    assert!(view(b"\xff\xd8\xff\x00\xff\xd9".to_vec(), false).is_err());
}
