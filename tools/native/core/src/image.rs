//! File type inspection and image viewing. Never hand the host a path to open.
use super::*;
use sha2::{Digest, Sha256};
use zune_core::{bytestream::ZCursor, options::DecoderOptions};

const DECODE_LIMIT: usize = 8 * MAX_BYTES;
const PNG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn png_crc(bytes: &[u8]) -> [u8; 4] {
    let mut crc = !0u32;
    for b in bytes {
        crc ^= *b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & (crc & 1).wrapping_neg());
        }
    }
    (!crc).to_be_bytes()
}

// Like file(1), identify the format from the header without allocating the
// raster. Only view_image validates the full stream and decodes the pixels.
pub(super) fn png_description(bytes: &[u8]) -> Option<String> {
    let header = bytes.strip_prefix(PNG)?.get(..25)?;
    if &header[..8] != b"\0\0\0\rIHDR" || png_crc(&header[4..21]) != header[21..] {
        return None;
    }
    let width = u32::from_be_bytes(header[8..12].try_into().ok()?);
    let height = u32::from_be_bytes(header[12..16].try_into().ok()?);
    if !(1..=0x7fff_ffff).contains(&width) || !(1..=0x7fff_ffff).contains(&height) {
        return None;
    }
    let depth = header[16];
    let kind = match (header[17], depth) {
        (0, 1 | 2 | 4 | 8 | 16) => " grayscale",
        (2, 8 | 16) => "/color RGB",
        (3, 1 | 2 | 4 | 8) => " colormap",
        (4, 8 | 16) => " gray+alpha",
        (6, 8 | 16) => "/color RGBA",
        _ => return None,
    };
    let order = match header[18..21] {
        [0, 0, 0] => "non-interlaced",
        [0, 0, 1] => "interlaced",
        _ => return None,
    };
    Some(format!(
        "PNG image data, {width} x {height}, {depth}-bit{kind}, {order}"
    ))
}

// Check all chunks, including IDAT. A decoder may finish before consuming
// a stream's trailing chunks or ignore a checksum on compressed data.
fn png_checksums(mut bytes: &[u8]) -> bool {
    while bytes.len() >= 12 {
        let n = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        if n > bytes.len() - 12 {
            return false;
        }
        if png_crc(&bytes[4..n + 8]) != bytes[n + 8..n + 12] {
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
    let (format, width, height) = if data.starts_with(PNG) && data.ends_with(b"IEND\xaeB\x60\x82") {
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
fn identify_png_from_ihdr_only() {
    let mut image = decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAACCAIAAAAW4yFwAAAAC0lEQVR4nGNggAAAAAgAAbdYc5UAAAAASUVORK5CYII=").unwrap();
    let expected = Some("PNG image data, 1 x 2, 8-bit/color RGB, non-interlaced");
    assert_eq!(png_description(&image).as_deref(), expected);
    assert_eq!(png_description(&image[..33]).as_deref(), expected);
    assert!(view(image[..33].to_vec(), true).is_err());
    for n in 0..33 {
        assert_eq!(png_description(&image[..n]), None);
    }
    image[29] ^= 1;
    assert_eq!(png_description(&image), None);
    for (offset, value) in [(19, 0), (24, 1), (25, 5), (26, 1), (27, 1), (28, 2)] {
        let mut bad = image.clone();
        bad[offset] = value;
        let crc = png_crc(&bad[12..29]);
        bad[29..33].copy_from_slice(&crc);
        assert_eq!(png_description(&bad), None);
    }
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
