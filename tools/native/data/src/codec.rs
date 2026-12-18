//! Byte-oriented codecs. Gzip uses raw DEFLATE with validated RFC 1952 members.
use super::*;
use alloc::boxed::Box;
use miniz_oxide::{
    DataFormat,
    deflate::core::{CompressorOxide, TDEFLFlush, TDEFLStatus, compress},
    inflate::{
        TINFLStatus,
        core::{DecompressorOxide, decompress, inflate_flags},
    },
};

const BLOCK: usize = 16384;
pub fn gzip(bytes: &[u8], level: u8) -> Result<Vec<u8>> {
    gzip_checked(bytes, level, &|| false)
}
fn gzip_checked(bytes: &[u8], level: u8, cancel: Cancel) -> Result<Vec<u8>> {
    if level > 9 || bytes.len() > LIMIT {
        return Err("invalid gzip parameters".into());
    }
    let mut b = vec![
        31,
        139,
        8,
        0,
        0,
        0,
        0,
        0,
        if level == 9 {
            2
        } else if level == 1 {
            4
        } else {
            0
        },
        3,
    ];
    // compress_to_vec places a 64 KiB LZ buffer in its stack frame.
    // A release AgentOS carrier has 64 KiB for the entire call chain.
    let mut encoder = Box::<CompressorOxide>::default();
    encoder.set_format_and_level(DataFormat::Raw, level);
    let mut rest = bytes;
    let mut block = vec![0; BLOCK];
    let mut crc = crc32fast::Hasher::new();
    loop {
        // Output alone does not bound work for highly compressible input.
        check_cancel(cancel)?;
        let end = rest.len().min(BLOCK);
        let flush = if end == rest.len() {
            TDEFLFlush::Finish
        } else {
            TDEFLFlush::None
        };
        let (state, consumed, produced) = compress(&mut encoder, &rest[..end], &mut block, flush);
        crc.update(&rest[..consumed]);
        extend(&mut b, &block[..produced])?;
        rest = &rest[consumed..];
        match state {
            TDEFLStatus::Done if rest.is_empty() => break,
            TDEFLStatus::Okay if consumed != 0 || produced != 0 => (),
            _ => return Err("compression failed".into()),
        }
    }
    extend(&mut b, &crc.finalize().to_le_bytes())?;
    extend(&mut b, &(bytes.len() as u32).to_le_bytes())?;
    Ok(b)
}
fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, tail) = b.split_at_checked(n).ok_or("unexpected end of file")?;
    *b = tail;
    Ok(head)
}
pub fn gunzip(bytes: &[u8]) -> Result<Vec<u8>> {
    gunzip_checked(bytes, &|| false)
}
fn gunzip_checked(bytes: &[u8], cancel: Cancel) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    gunzip_into(bytes, LIMIT, cancel, |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

/// Inflate gzip members into a bounded sink. Each chunk is at most 16 KiB.
/// Stage writes until success: the CRC and length follow the payload, and a
/// later member may fail. The caller supplies the destination's byte budget.
pub fn gunzip_into(
    mut bytes: &[u8],
    max_output: usize,
    cancelled: &dyn Fn() -> bool,
    mut sink: impl FnMut(&[u8]) -> Result<()>,
) -> Result<usize> {
    check_cancel(cancelled)?;
    if bytes.is_empty() || bytes.len() > LIMIT {
        return Err("invalid gzip input".into());
    }
    const WINDOW: usize = 32768;
    let mut data = vec![0; WINDOW * 2];
    let mut total = 0;
    let mut members = 0;
    while !bytes.is_empty() {
        members += 1;
        if members > 1024 {
            return Err("gzip member limit".into());
        }
        let start = bytes;
        let head = take(&mut bytes, 10)?;
        let flags = head[3];
        if head[..3] != [31, 139, 8] || flags & 0xe0 != 0 {
            return Err("not in gzip format".into());
        }
        if flags & 4 != 0 {
            let n = u16::from_le_bytes(take(&mut bytes, 2)?.try_into().unwrap());
            take(&mut bytes, n as usize)?;
        }
        for bit in [8, 16] {
            if flags & bit != 0 {
                loop {
                    check_cancel(cancelled)?;
                    let n = bytes.len().min(BLOCK);
                    if n == 0 {
                        return Err("unterminated gzip header".into());
                    }
                    if let Some(end) = bytes[..n].iter().position(|b| *b == 0) {
                        take(&mut bytes, end + 1)?;
                        break;
                    }
                    take(&mut bytes, n)?;
                }
            }
        }
        if flags & 2 != 0 {
            let mut crc = crc32fast::Hasher::new();
            for chunk in start[..start.len() - bytes.len()].chunks(BLOCK) {
                check_cancel(cancelled)?;
                crc.update(chunk);
            }
            let check = crc.finalize() as u16;
            if check.to_le_bytes() != take(&mut bytes, 2)? {
                return Err("header crc error".into());
            }
        }
        let mut d = Box::<DecompressorOxide>::default();
        let mut pos = 0;
        let mut crc = crc32fast::Hasher::new();
        let member_start = total;
        loop {
            check_cancel(cancelled)?;
            // DEFLATE distances never exceed 32 KiB. Keep non-wrapping
            // validation (a distance before the start of a member is invalid).
            if pos == data.len() {
                data.copy_within(WINDOW.., 0);
                pos = WINDOW;
            }
            let limit = (pos + BLOCK).min(data.len());
            let end = bytes.len().min(BLOCK);
            let more = if end < bytes.len() {
                inflate_flags::TINFL_FLAG_HAS_MORE_INPUT
            } else {
                0
            };
            let (status, consumed, written) = decompress(
                &mut d,
                &bytes[..end],
                &mut data[..limit],
                pos,
                inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF | more,
            );
            bytes = &bytes[consumed..];
            if written > max_output - total {
                return Err("decompression limit".into());
            }
            if written > 0 {
                let chunk = &data[pos..pos + written];
                crc.update(chunk);
                check_cancel(cancelled)?;
                sink(chunk)?;
                total += written;
                pos += written;
            }
            match status {
                TINFLStatus::Done => break,
                TINFLStatus::NeedsMoreInput if more != 0 && consumed > 0 => continue,
                TINFLStatus::HasMoreOutput if written > 0 => continue,
                _ => return Err("corrupt deflate stream".into()),
            }
        }
        if crc.finalize().to_le_bytes() != take(&mut bytes, 4)?
            || ((total - member_start) as u32).to_le_bytes() != take(&mut bytes, 4)?
        {
            return Err("invalid compressed data: crc or length error".into());
        }
        check_cancel(cancelled)?;
        if bytes.first() == Some(&0) {
            for chunk in bytes.chunks(BLOCK) {
                check_cancel(cancelled)?;
                if chunk.iter().any(|b| *b != 0) {
                    return Err("not in gzip format".into());
                }
            }
            break;
        }
    }
    Ok(total)
}

pub(super) struct Archive<'a> {
    decompress: bool,
    stdout: bool,
    force: bool,
    keep: bool,
    test: bool,
    level: u8,
    direct: bool,
    files: Vec<&'a str>,
}
impl<'a> Archive<'a> {
    pub(super) fn parse(cmd: &'a str, a: &[&'a str]) -> Result<Self> {
        let mut decompress = cmd != "gzip";
        let mut stdout = cmd == "zcat";
        let mut force = false;
        let mut keep = false;
        let mut test = false;
        let mut level = 6;
        let mut direct = true;
        let mut files = vec![];
        for &s in a {
            if !s.starts_with('-') || s == "-" {
                files.push(s);
                continue;
            }
            for b in match s {
                "--decompress" => "d",
                "--stdout" => "c",
                "--keep" => "k",
                "--force" => "f",
                "--test" => "t",
                "--no-name" => "n",
                _ => &s[1..],
            }
            .bytes()
            {
                match b {
                    b'c' => {
                        stdout = true;
                        continue;
                    }
                    b'd' => {
                        decompress = true;
                        continue;
                    }
                    b'k' => keep = true,
                    b'n' => (),
                    b'f' => force = true,
                    b't' => {
                        test = true;
                        decompress = true
                    }
                    b'1'..=b'9' => level = b - 48,
                    _ => return Err("invalid option".into()),
                }
                // Only -d and -c can use the larger redirect budget.
                direct = false;
            }
        }

        Ok(Self {
            decompress,
            stdout,
            force,
            keep,
            test,
            level,
            direct,
            files,
        })
    }
    pub(super) fn inputs(&self) -> Inputs<'a> {
        Inputs::data(&self.files)
    }
    pub(super) fn redirect_input(&self) -> Option<&'a str> {
        if !self.decompress || !self.direct {
            return None;
        }
        match self.files.as_slice() {
            [] | ["-"] => Some("-"),
            &[p] if self.stdout && !p.is_empty() => Some(p),
            _ => None,
        }
    }
}
impl Archive<'_> {
    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        let Self {
            decompress,
            stdout,
            force,
            keep,
            test,
            level,
            files,
            ..
        } = self;
        for path in operands(files) {
            let (data, target) = c.operand(path)?;
            if test {
                gunzip_into(&data, LIMIT, c.cancel, |_| Ok(()))?;
                continue;
            }
            let out = if decompress {
                gunzip_checked(&data, c.cancel)?
            } else {
                gzip_checked(&data, level, c.cancel)?
            };
            let Some((src, mode)) = target.filter(|_| !stdout) else {
                c.append(out)?;
                continue;
            };
            let to = if decompress {
                if let Some(prefix) = path.strip_suffix(".tgz") {
                    format!("{prefix}.tar")
                } else {
                    path.strip_suffix(".gz")
                        .ok_or("unknown suffix")?
                        .to_string()
                }
            } else {
                format!("{path}.gz")
            };
            let dst = c.path(&to)?;
            if !force && c.file(&dst).is_some() {
                return Err(format!("{to} already exists"));
            }
            c.write_at(&to, dst, out, mode, true)?;
            if !keep {
                c.writes.remove(&src);
                c.removes.insert(src);
            }
        }
        Ok(())
    }
}

pub(super) struct Base64<'a> {
    decode: bool,
    ignore: bool,
    wrap: usize,
    file: Option<&'a str>,
}
impl<'a> Base64<'a> {
    pub(super) fn parse(a: &[&'a str]) -> Result<Self> {
        let mut decode = false;
        let mut ignore = false;
        let mut wrap = 76;
        let mut file = None;
        let mut it = a.iter().copied();
        let mut end = false;
        while let Some(s) = it.next() {
            if !end && s == "--" {
                end = true;
                continue;
            }
            if end || s == "-" || !s.starts_with('-') {
                if file.replace(s).is_some() {
                    return Err("extra operand".into());
                }
                continue;
            }
            let flags = match s {
                "--decode" => "d",
                "--ignore-garbage" => "i",
                "--wrap" => "w",
                _ if s.starts_with("--wrap=") => {
                    wrap = s[7..].parse().map_err(|_| "invalid width")?;
                    continue;
                }
                _ => &s[1..],
            };
            for (k, ch) in flags.char_indices() {
                match ch {
                    'd' => decode = true,
                    'i' => ignore = true,
                    'w' => {
                        let value = if k + 1 == flags.len() {
                            it.next().ok_or("missing width")?
                        } else {
                            &flags[k + 1..]
                        };
                        wrap = value.parse().map_err(|_| "invalid width")?;
                        break;
                    }
                    _ => return Err("invalid option".into()),
                }
            }
        }
        Ok(Self {
            decode,
            ignore,
            wrap,
            file,
        })
    }
    pub(super) fn inputs(&self) -> Inputs<'a> {
        Inputs::data(self.file.as_slice())
    }
}
impl Base64<'_> {
    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        let Self {
            decode,
            ignore,
            wrap,
            file,
        } = self;
        let data = c.input(file.unwrap_or("-"))?;
        let mut budget = Budget::new(c.cancel);
        if decode {
            // Filtering does not require a mutable copy of the input. Carry at
            // most one incomplete quartet across cancellation boundaries.
            let mut quartet = [0; 4];
            let mut used = 0;
            for block in data.chunks(16384) {
                check_cancel(c.cancel)?;
                for &byte in block {
                    if byte == b'\n'
                        || ignore && !(byte.is_ascii_alphanumeric() || b"+/=".contains(&byte))
                    {
                        continue;
                    }
                    quartet[used] = byte;
                    used += 1;
                    if used == 4 {
                        decode_group(c, &quartet)?;
                        used = 0;
                    }
                }
            }
            if used > 0 {
                decode_group(c, &quartet[..used])?;
            }
        } else {
            let mut encoded = String::with_capacity(data.len().div_ceil(3) * 4);
            for chunk in data.chunks(3 * 4096) {
                check_cancel(c.cancel)?;
                B64.encode_string(chunk, &mut encoded);
            }
            if wrap == 0 {
                return c.append(encoded.into_bytes());
            }
            for part in encoded.as_bytes().chunks(wrap) {
                budget.tick()?;
                c.emit(part)?;
                c.emit(b"\n")?
            }
        }
        Ok(())
    }
}
fn decode_group(c: &mut Context, q: &[u8]) -> Result<()> {
    let mut bytes = [0; 3];
    if let Ok(n) = B64.decode_slice(q, &mut bytes) {
        return c.emit(&bytes[..n]);
    }
    let n = q
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'+' || **b == b'/')
        .count();
    if n > 1 {
        let mut padded = [b'='; 4];
        padded[..n].copy_from_slice(&q[..n]);
        if let Ok(n) = B64.decode_slice(padded, &mut bytes) {
            c.emit(&bytes[..n])?;
        }
    }
    Err("invalid input".into())
}
/// Visit decoded records. Fields borrow the current unescaped record only.
pub fn csv_rows(
    mut data: &[u8],
    delimiter: u8,
    mut visit: impl FnMut(&[&[u8]]) -> Result<()>,
) -> Result<()> {
    use csv_core::{ReadRecordResult as R, ReaderBuilder};
    if data.len() > LIMIT {
        return Err("input limit".into());
    }
    let mut reader = ReaderBuilder::new().delimiter(delimiter).build();
    let mut buf = vec![0; data.len() + 1];
    let mut ends = vec![0; 4096];
    let (mut size, mut count) = (0, 0);
    loop {
        let (res, n, m, k) = reader.read_record(data, &mut buf[size..], &mut ends[count..]);
        data = &data[n..];
        size += m;
        count += k;
        match res {
            R::InputEmpty => continue,
            R::End => break,
            R::Record => {
                let mut start = 0;
                let cols: Vec<_> = ends[..count]
                    .iter()
                    .map(|&end| {
                        let s = &buf[start..end];
                        start = end;
                        s
                    })
                    .collect();
                visit(&cols)?;
                size = 0;
                count = 0;
            }
            _ => return Err("CSV record limit".into()),
        }
    }
    Ok(())
}

pub(super) struct Csv<'a> {
    cmd: &'a str,
    delimiter: u8,
    names: Option<&'a str>,
    files: Vec<&'a str>,
}
impl<'a> Csv<'a> {
    pub(super) fn parse(cmd: &'a str, args: &[&'a str]) -> Result<Self> {
        let mut it = args.iter().copied();
        let mut delimiter = b',';
        let mut names = None;
        let mut files = vec![];
        while let Some(arg) = it.next() {
            match arg {
                "-c" | "--columns" if cmd == "csvcut" => {
                    names = Some(it.next().ok_or("missing column list")?)
                }
                "-t" => delimiter = b'\t',
                "-d" | "--delimiter" => {
                    let s = it.next().ok_or("missing delimiter")?;
                    if s.len() != 1 {
                        return Err("invalid delimiter".into());
                    }
                    delimiter = s.as_bytes()[0]
                }
                x if x == "-" || !x.starts_with('-') => files.push(x),
                _ => return Err("invalid option".into()),
            }
        }
        if files.len() > 1 {
            return Err("extra file".into());
        }

        Ok(Self {
            cmd,
            delimiter,
            names,
            files,
        })
    }
    pub(super) fn inputs(&self) -> Inputs<'a> {
        Inputs::data(&self.files)
    }
}
impl Csv<'_> {
    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        let Self {
            cmd,
            delimiter,
            names,
            files,
        } = self;
        let data = c.input(files.first().unwrap_or(&"-"))?;
        let mut header: Vec<String> = vec![];
        let mut indices = vec![];
        let mut first = true;
        if cmd == "csvjson" {
            c.emit(b"[")?
        }
        let mut budget = Budget::new(c.cancel);
        csv_rows(&data, delimiter, |cols| {
            budget.tick()?;
            if header.is_empty() {
                for col in cols {
                    header.push(
                        core::str::from_utf8(col)
                            .map_err(|_| "invalid header")?
                            .to_string(),
                    )
                }
                if let Some(list) = names {
                    for key in list.split(',') {
                        let idx = header
                            .iter()
                            .position(|x| x == key)
                            .or_else(|| key.parse::<usize>().ok()?.checked_sub(1))
                            .filter(|v| *v < header.len())
                            .ok_or("unknown column")?;
                        indices.push(idx)
                    }
                } else {
                    indices.extend(0..cols.len())
                }
                if cmd == "csvjson" {
                    return Ok(());
                }
            }
            if cmd == "csvjson" {
                if !first {
                    c.emit(b", ")?
                }
                first = false;
                c.emit(b"{")?;
                for (i, name) in header.iter().enumerate() {
                    if i > 0 {
                        c.emit(b", ")?
                    }
                    c.emit(&serde_json::to_vec(name).map_err(|_| "invalid name")?)?;
                    c.emit(b": ")?;
                    let val = core::str::from_utf8(cols.get(i).copied().unwrap_or_default())
                        .map_err(|_| "invalid field")?;
                    c.emit(&serde_json::to_vec(val).map_err(|_| "invalid field")?)?
                }
                c.emit(b"}")
            } else {
                for (i, &k) in indices.iter().enumerate() {
                    if i > 0 {
                        c.emit(b",")?
                    }
                    let val = cols.get(k).copied().unwrap_or_default();
                    if val.iter().any(|v| b",\"\r\n".contains(v)) {
                        c.emit(b"\"")?;
                        for &b in val {
                            if b == 34 {
                                c.emit(b"\"")?
                            }
                            c.emit(&[b])?
                        }
                        c.emit(b"\"")?
                    } else {
                        c.emit(val)?
                    }
                }
                c.emit(b"\n")
            }
        })?;
        if cmd == "csvjson" {
            c.emit(b"]\n")?
        }
        Ok(())
    }
}
