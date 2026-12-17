//! Bounded 8-bit pixel buffers. No path, stream or decoder state is global.
use super::*;
use crate::builtins::arg;
use V::*;
use zune_core::{bytestream::ZCursor, options::DecoderOptions};

#[derive(Clone)]
pub(crate) struct Picture {
    pub width: usize,
    pub height: usize,
    pub mode: &'static str,
    pub data: Rc<[u8]>,
    source: Option<&'static str>,
}
fn colors(mode: &str) -> R<&'static str> {
    match mode {
        "L" => Ok("L"),
        "LA" => Ok("LA"),
        "RGB" => Ok("RGB"),
        "RGBA" => Ok("RGBA"),
        _ => Err("NotImplementedError: pixel mode".into()),
    }
}
const BAD: &str = "OSError: invalid or truncated image";
fn png_checked(mut data: &[u8]) -> R<()> {
    while !data.is_empty() {
        let n = u32::from_be_bytes(data.get(0..4).ok_or(BAD)?.try_into().unwrap()) as usize;
        let chunk = data.get(4..n + 8).ok_or(BAD)?;
        if data.get(n + 8..n + 12) != Some(crc32fast::hash(chunk).to_be_bytes().as_slice()) {
            return Err(BAD.into());
        }
        data = &data[n + 12..];
        if &chunk[..4] == b"IEND" {
            return if data.is_empty() && n == 0 {
                Ok(())
            } else {
                Err(BAD.into())
            };
        }
    }
    Err(BAD.into())
}
fn chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) -> R<()> {
    push(out, &(data.len() as u32).to_be_bytes())?;
    let i = out.len();
    push(out, tag)?;
    push(out, data)?;
    let crc = crc32fast::hash(&out[i..]);
    push(out, &crc.to_be_bytes())
}
impl Picture {
    pub fn load(b: &[u8]) -> R<Self> {
        let opt = DecoderOptions::new_safe()
            .set_strict_mode(true)
            .set_max_height(4096)
            .set_max_width(4096)
            .inflate_set_limit(2 * MAX)
            .jpeg_set_max_scans(32);
        let cursor = ZCursor::new(b);
        let (width, height, data, fmt) = if b.starts_with(b"\x89PNG\r\n\x1a\n") {
            png_checked(&b[8..])?;
            if b.get(24) != Some(&8) || !matches!(b.get(25), Some(0 | 2 | 4 | 6)) {
                return Err("NotImplementedError: PNG palette or depth".into());
            }
            let mut d = zune_png::PngDecoder::new_with_options(cursor, opt);
            d.decode_headers().map_err(|_| BAD)?;
            let (w, h) = d.dimensions().ok_or(BAD)?;
            if d.is_animated() {
                return Err("NotImplementedError: animated PNG".into());
            }
            let size = d.output_buffer_size().ok_or(BAD)?;
            limited(size, MAX)?;
            let mut pixels = vec![0; size];
            d.decode_into(&mut pixels).map_err(|_| BAD)?;
            (w, h, pixels, "PNG")
        } else if b.starts_with(b"\xff\xd8\xff") && b.ends_with(b"\xff\xd9") {
            let mut d = zune_jpeg::JpegDecoder::new_with_options(cursor, opt);
            d.decode_headers().map_err(|_| BAD)?;
            let info = d.info().ok_or(BAD)?;
            let size = d.output_buffer_size().ok_or(BAD)?;
            limited(size, MAX)?;
            let mut pixels = vec![0; size];
            d.decode_into(&mut pixels).map_err(|_| BAD)?;
            (info.width as usize, info.height as usize, pixels, "JPEG")
        } else {
            return Err(BAD.into());
        };
        if width == 0 || height == 0 || !data.len().is_multiple_of(width * height) {
            return Err(BAD.into());
        }
        let mode = match data.len() / (width * height) {
            1 => "L",
            2 => "LA",
            3 => "RGB",
            4 if fmt == "PNG" => "RGBA",
            _ => return Err(BAD.into()),
        };
        Ok(Self {
            width,
            height,
            data: data.into(),
            mode,
            source: Some(fmt),
        })
    }
    fn convert(&self, mode: &'static str) -> R<Self> {
        let n = self.width * self.height * mode.len();
        limited(n, MAX)?;
        let mut out = Vec::with_capacity(n);
        for p in self.data.chunks_exact(self.mode.len()) {
            let (r, g, b) = if p.len() < 3 {
                (p[0], p[0], p[0])
            } else {
                (p[0], p[1], p[2])
            };
            let alpha = if self.mode.ends_with('A') {
                p[p.len() - 1]
            } else {
                255
            };
            if mode.starts_with('L') {
                out.push(
                    ((19595 * r as u32 + 38470 * g as u32 + 7471 * b as u32 + 32768) >> 16) as u8,
                )
            } else {
                out.extend_from_slice(&[r, g, b])
            }
            if mode.ends_with('A') {
                out.push(alpha)
            }
        }
        Ok(Self {
            mode,
            data: out.into(),
            source: None,
            ..self.clone()
        })
    }
    fn png(&self) -> R<Vec<u8>> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = (self.width as u32).to_be_bytes().to_vec();
        header.extend_from_slice(&(self.height as u32).to_be_bytes());
        header.extend_from_slice(&[
            8,
            match self.mode {
                "L" => 0,
                "LA" => 4,
                "RGB" => 2,
                _ => 6,
            },
            0,
            0,
            0,
        ]);
        chunk(&mut out, b"IHDR", &header)?;
        let mut raw = Vec::with_capacity(self.data.len() + self.height);
        for row in self.data.chunks_exact(self.width * self.mode.len()) {
            raw.push(0);
            raw.extend_from_slice(row)
        }
        chunk(
            &mut out,
            b"IDAT",
            &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6),
        )?;
        chunk(&mut out, b"IEND", &[])?;
        Ok(out)
    }
    fn jpeg(&self, quality: i64) -> R<Vec<u8>> {
        use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
        let kind = match self.mode {
            "L" => ColorType::Luma,
            "RGB" => ColorType::Rgb,
            _ => return Err("OSError: cannot write alpha to JPEG".into()),
        };
        let mut out = Vec::new();
        let mut enc = Encoder::new(&mut out, quality.clamp(1, 100) as u8);
        if self.mode == "RGB" {
            enc.set_chroma_subsampling_method(jpeg_encoder::ChromaSubsamplingMethod::Average);
            enc.set_sampling_factor(SamplingFactor::F_2_2)
        }
        enc.encode(&self.data, self.width as u16, self.height as u16, kind)
            .map_err(|_| BAD)?;
        limited(out.len(), MAX)?;
        Ok(out)
    }
}
impl Vm<'_> {
    pub fn picture(&mut self, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        if n != "PIL.Image.open" || !kw.is_empty() || a.len() != 1 {
            return Err(format!("NotImplementedError: {n}").into());
        }
        let p = self.fs.path(arg(&a, 0)?.string()?)?;
        self.charge(2 * MAX)?;
        let image = Picture::load(self.fs.read(&p)?)?;
        self.tick()?;
        self.alloc(Object::Picture(image))
    }
    pub fn pic_attr(&mut self, i: usize, n: &str) -> R<V> {
        let Object::Picture(img) = &self.arena[i] else {
            unreachable!()
        };
        Ok(match n {
            "height" => I(img.height as i64),
            "width" => I(img.width as i64),
            "mode" => V::text(img.mode),
            "format" => img.source.map_or(Nil, V::text),
            "size" => self.alloc(Object::Seq(
                '(',
                vec![I(img.width as i64), I(img.height as i64)],
            ))?,
            "convert" | "save" | "getpixel" | "tobytes" => Method(Box::new(Obj(i)), n.into()),
            _ => return Err(format!("AttributeError: Image.{n}").into()),
        })
    }
    pub fn pic_method(&mut self, i: usize, n: &str, a: Vec<V>, mut kw: Kw) -> R<V> {
        let Object::Picture(img) = &self.arena[i] else {
            unreachable!()
        };
        let img = img.clone();
        match n {
            "convert" if a.len() == 1 && kw.is_empty() => {
                let mode = colors(a[0].string()?)?;
                self.charge(img.width * img.height * mode.len())?;
                self.alloc(Object::Picture(img.convert(mode)?))
            }
            "tobytes" if a.is_empty() && kw.is_empty() => Ok(Bytes(img.data)),
            "getpixel" if a.len() == 1 && kw.is_empty() => {
                let xy = self.items(&a[0])?;
                if xy.len() != 2 {
                    return Err("TypeError: coordinates".into());
                }
                let x = crate::builtins::idx(xy[0].int()?, img.width)?;
                let y = crate::builtins::idx(xy[1].int()?, img.height)?;
                let n = img.mode.len();
                let offset = (y * img.width + x) * n;
                if n == 1 {
                    return Ok(I(img.data[offset] as i64));
                }
                self.alloc(Object::Seq(
                    '(',
                    img.data[offset..offset + n]
                        .iter()
                        .map(|b| I(*b as i64))
                        .collect(),
                ))
            }
            "save" if a.len() == 1 => {
                let path = self.fs.path(a[0].string()?)?;
                let ext = path.rsplit('.').next().unwrap().to_ascii_lowercase();
                self.fs.access(&path, false, true, true)?;
                self.charge(img.data.len() * 2 + MAX)?;
                let bytes = match ext.as_str() {
                    "png" if kw.is_empty() => img.png()?,
                    "jpg" | "jpeg" if kw.keys().all(|k| k == "quality") => {
                        img.jpeg(kw.remove("quality").unwrap_or(I(75)).int()?)?
                    }
                    _ => return Err("NotImplementedError: image format or save options".into()),
                };
                self.tick()?;
                self.fs.write(&path, &bytes, 0, true)?;
                Ok(Nil)
            }
            _ => Err(format!("NotImplementedError: Image.{n} or its arguments").into()),
        }
    }
}
