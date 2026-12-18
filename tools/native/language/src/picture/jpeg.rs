//! Baseline sequential JFIF. Encode one MCU at a time so memory stays
//! bounded and interruption is possible before publishing a file.
use super::tables::{HUFFMAN, QUANT, ZIGZAG};
use super::{Picture, R, Vec, push};

type Block = [[i32; 8]; 8];

// Separable Loeffler transform with 13-bit fixed-point constants. Keep
// two extra bits between passes. The final coefficients have scale 8.
fn transform(x: [i32; 8], shift: u32) -> [i32; 8] {
    let [a, b, c, d] = core::array::from_fn(|i| x[i] + x[7 - i]);
    let [u, t, s, r] = core::array::from_fn(|i| x[i] - x[7 - i]);
    let even = (a - d + b - c) * 4433;
    let ru = -(r + u) * 7373;
    let st = -(s + t) * 20995;
    let odd = (r + t + s + u) * 9633;
    let rt = odd - (r + t) * 16069;
    let su = odd - (s + u) * 3196;
    [
        (a + b + c + d) * 8192,
        u * 12299 + ru + su,
        even + (a - d) * 6270,
        t * 25172 + st + rt,
        (a - b - c + d) * 8192,
        s * 16819 + st + su,
        even - (b - c) * 15137,
        r * 2446 + ru + rt,
    ]
    .map(|n| (n + (1 << (shift - 1))) >> shift)
}

fn coefficients(block: Block, quant: &[u8; 64]) -> [i32; 64] {
    let rows = block.map(|row| transform(row, 11));
    let cols: Block = core::array::from_fn(|x| transform(core::array::from_fn(|y| rows[y][x]), 15));
    core::array::from_fn(|k| {
        let i = ZIGZAG[k];
        let d = cols[i % 8][i / 8];
        let divisor = 8 * i32::from(quant[k]);
        // Exact half-away-from-zero rounding. A short reciprocal can
        // cross the half-step even when the numerator falls just below it.
        d.signum() * ((d.abs() + divisor / 2) / divisor)
    })
}

fn quantizers(quality: i64) -> [[u8; 64]; 2] {
    let q = quality.clamp(1, 100) as u32;
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    QUANT.map(|table| table.map(|v| ((u32::from(v) * scale + 50) / 100).clamp(1, 255) as u8))
}

fn header(out: &mut Vec<u8>, marker: u8, data: &[u8]) {
    out.extend_from_slice(&[0xff, marker]);
    out.extend_from_slice(&(data.len() as u16 + 2).to_be_bytes());
    out.extend_from_slice(data);
}

#[derive(Clone, Copy, Default)]
struct Code {
    bits: u16,
    len: u8,
}

struct Scan {
    out: Vec<u8>,
    codes: Vec<[Code; 256]>,
    pending: u32,
    count: u8,
    last: [i32; 3],
    quant: [[u8; 64]; 2],
}
impl Scan {
    fn new(im: &Picture, color: bool, quality: i64) -> Self {
        let mut out = vec![0xff, 0xd8];
        header(&mut out, 0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        let quant = quantizers(quality);
        let tables = if color { 2 } else { 1 };
        for (i, q) in quant.iter().take(tables).enumerate() {
            let mut data = [0u8; 65];
            data[0] = i as u8;
            data[1..].copy_from_slice(q);
            header(&mut out, 0xdb, &data);
        }
        let components = if color { 3 } else { 1 };
        let mut frame = vec![8];
        frame.extend_from_slice(&(im.height as u16).to_be_bytes());
        frame.extend_from_slice(&(im.width as u16).to_be_bytes());
        frame.push(components);
        let mut scan = vec![components];
        for id in 1..=components {
            let sample = if id == 1 && color { 0x22 } else { 0x11 };
            let index = u8::from(id != 1);
            frame.extend_from_slice(&[id, sample, index]);
            scan.extend_from_slice(&[id, index * 0x11]);
        }
        header(&mut out, 0xc0, &frame);
        let mut codes = vec![[Code::default(); 256]; 2 * tables];
        for (lookup, table) in codes.iter_mut().zip(HUFFMAN) {
            header(&mut out, 0xc4, table);
            let mut symbols = table[17..].iter();
            let mut bits = 0u32;
            for (len, &count) in table.iter().enumerate().take(17).skip(1) {
                for _ in 0..count {
                    lookup[*symbols.next().unwrap() as usize] = Code {
                        bits: bits as u16,
                        len: len as u8,
                    };
                    bits += 1;
                }
                bits <<= 1;
            }
        }
        scan.extend_from_slice(&[0, 63, 0]);
        header(&mut out, 0xda, &scan);
        Self {
            out,
            codes,
            pending: 0,
            count: 0,
            last: [0; 3],
            quant,
        }
    }
    fn bits(&mut self, bits: u32, len: u8) -> R<()> {
        self.pending = (self.pending << len) | bits;
        self.count += len;
        while self.count >= 8 {
            self.count -= 8;
            let byte = (self.pending >> self.count) as u8;
            if byte == 0xff {
                push(&mut self.out, &[byte, 0])?;
            } else {
                push(&mut self.out, &[byte])?;
            }
        }
        Ok(())
    }
    fn symbol(&mut self, table: usize, run: usize, value: i32) -> R<()> {
        let n = (32 - value.unsigned_abs().leading_zeros()) as u8;
        let code = self.codes[table][(run << 4) | n as usize];
        debug_assert!(code.len > 0);
        self.bits(u32::from(code.bits), code.len)?;
        let mask = (1 << n) - 1;
        self.bits((value - i32::from(value < 0)) as u32 & mask, n)
    }
    fn block(&mut self, channel: usize, block: Block) -> R<()> {
        let i = usize::from(channel != 0);
        let coeff = coefficients(block, &self.quant[i]);
        self.symbol(2 * i, 0, coeff[0] - self.last[channel])?;
        self.last[channel] = coeff[0];
        let mut run = 0;
        for &value in &coeff[1..] {
            if value == 0 {
                run += 1;
                continue;
            }
            while run >= 16 {
                self.symbol(2 * i + 1, 15, 0)?;
                run -= 16;
            }
            self.symbol(2 * i + 1, run, value)?;
            run = 0;
        }
        if run != 0 {
            self.symbol(2 * i + 1, 0, 0)?;
        }
        Ok(())
    }
    fn finish(mut self) -> R<Vec<u8>> {
        let pad = (8 - self.count) % 8;
        self.bits((1 << pad) - 1, pad)?;
        push(&mut self.out, &[0xff, 0xd9])?;
        Ok(self.out)
    }
}

fn block(mut sample: impl FnMut(usize, usize) -> i32) -> Block {
    core::array::from_fn(|y| core::array::from_fn(|x| sample(x, y) - 128))
}

fn color_mcu(scan: &mut Scan, im: &Picture, x: usize, y: usize) -> R<()> {
    let pixel = |u: usize, v: usize| {
        let i = 3 * (v.min(im.height - 1) * im.width + u.min(im.width - 1));
        (im.data[i], im.data[i + 1], im.data[i + 2])
    };
    for j in [y, y + 8] {
        for i in [x, x + 8] {
            if i >= im.width || j >= im.height {
                // Completely absent luma block repeats the previous DC only.
                scan.symbol(0, 0, 0)?;
                scan.symbol(1, 0, 0)?;
            } else {
                scan.block(
                    0,
                    block(|u, v| {
                        let (r, g, b) = pixel(i + u, j + v);
                        super::luma(r, g, b) as i32
                    }),
                )?;
            }
        }
    }
    // 4:2:0 extends columns before filtering and pads the *filtered*
    // rows at the bottom. Alternate bias to avoid a systematic tint.
    let mut cb = [[0; 8]; 8];
    let mut cr = [[0; 8]; 8];
    for v in 0..8 {
        let row = (y + 2 * v).min((im.height - 1) & !1);
        for u in 0..8 {
            let mut a = 1 + (u as i32 & 1);
            let mut b = a;
            for j in row..row + 2 {
                for i in x + 2 * u..x + 2 * u + 2 {
                    let (r, g, blue) = pixel(i, j);
                    let (_, p, q) = jpeg_encoder::rgb_to_ycbcr(r, g, blue);
                    a += i32::from(p);
                    b += i32::from(q);
                }
            }
            cb[v][u] = a / 4 - 128;
            cr[v][u] = b / 4 - 128;
        }
    }
    scan.block(1, cb)?;
    scan.block(2, cr)
}

pub(super) fn encode(im: &Picture, quality: i64, mut check: impl FnMut() -> R<()>) -> R<Vec<u8>> {
    let color = match im.mode {
        "RGB" => true,
        "L" => false,
        _ => return Err("OSError: cannot write alpha to JPEG".into()),
    };
    let size = if color { 16 } else { 8 };
    let mut scan = Scan::new(im, color, quality);
    for y in (0..im.height).step_by(size) {
        for x in (0..im.width).step_by(size) {
            check()?;
            if color {
                color_mcu(&mut scan, im, x, y)?;
            } else {
                scan.block(
                    0,
                    block(|u, v| {
                        let i = (y + v).min(im.height - 1) * im.width + (x + u).min(im.width - 1);
                        i32::from(im.data[i])
                    }),
                )?;
            }
        }
    }
    scan.finish()
}
