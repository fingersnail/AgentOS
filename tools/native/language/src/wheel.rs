//! Offline installation of a single pure Python wheel. Validate the entire
//! archive and destination before publishing any changes to the workspace.
use super::*;
use alloc::borrow::Cow;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

mod native;
const NO_MATCH: &str = "ERROR: No matching offline pure Python distribution";
const BAD: &str = "ValueError: invalid wheel";
const UNSUPPORTED: &str = "NotImplementedError: requires a pure py3-none-any wheel";
pub(super) const SITE: &str = ".native/site-packages";

// A worker's private home survives cd and is shared by its Python processes.
// Standalone requests without an absolute home retain their relative site.
pub(super) fn site(env: &BTreeMap<String, String>) -> Cow<'_, str> {
    match env.get("HOME") {
        Some(home) if home.starts_with('/') => {
            Cow::Owned(format!("{}/{SITE}", home.trim_end_matches('/')))
        }
        _ => Cow::Borrowed(SITE),
    }
}

fn le16(b: &[u8], at: usize) -> R<usize> {
    Ok(u16::from_le_bytes(b.get(at..at + 2).ok_or(BAD)?.try_into().unwrap()) as usize)
}
fn le32(b: &[u8], at: usize) -> R<usize> {
    Ok(u32::from_le_bytes(b.get(at..at + 4).ok_or(BAD)?.try_into().unwrap()) as usize)
}
fn text(b: &[u8]) -> R<&str> {
    core::str::from_utf8(b).map_err(|_| BAD.into())
}
fn digest(b: &[u8]) -> String {
    format!("sha256={}", URL_SAFE_NO_PAD.encode(Sha256::digest(b)))
}
// Distribution names are case-insensitive. Each run of '.', '_' and '-'
// compares as one separator, including in the wheel's METADATA.
fn normalized(name: &str) -> impl Iterator<Item = u8> + '_ {
    let mut separator = false;
    name.bytes().filter_map(move |c| {
        let previous = separator;
        separator = matches!(c, b'.' | b'_' | b'-');
        match (previous, separator) {
            (true, true) => None,
            (_, true) => Some(b'-'),
            _ => Some(c.to_ascii_lowercase()),
        }
    })
}
fn filename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}
fn wheel_info(name: &str) -> R<(&str, &str)> {
    let mut pieces = name.strip_suffix(".whl").ok_or(UNSUPPORTED)?.split('-');
    let package = pieces.next().ok_or(BAD)?;
    let version = pieces.next().ok_or(BAD)?;
    if !matches!(pieces.next(), Some("py3" | "py2.py3"))
        || pieces.next() != Some("none")
        || pieces.next() != Some("any")
        || pieces.next().is_some()
    {
        return Err(UNSUPPORTED.into());
    }
    if [package, version].iter().any(|s| {
        s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+".contains(&b))
    }) {
        return Err(BAD.into());
    }
    Ok((package, version))
}
fn read_archive(data: &[u8], cancelled: &dyn Fn() -> bool) -> R<BTreeMap<String, Vec<u8>>> {
    let end = data.len().checked_sub(22).ok_or(BAD)?;
    if le32(data, end)? != 0x06054b50 || le32(data, end + 4)? != 0 || le16(data, end + 20)? != 0 {
        return Err(BAD.into());
    }
    let entries = le16(data, end + 10)?;
    let mut pos = le32(data, end + 16)?;
    if entries != le16(data, end + 8)? || pos + le32(data, end + 12)? != end {
        return Err(BAD.into());
    }
    limited(entries, 1024)?;
    let mut total = 0;
    let mut files = BTreeMap::new();
    let central = pos;
    for _ in 0..entries {
        if cancelled() {
            return Err("KeyboardInterrupt".into());
        }
        if le32(data, pos)? != 0x02014b50 {
            return Err(BAD.into());
        }
        let flags = le16(data, pos + 8)?;
        let method = le16(data, pos + 10)?;
        let crc = le32(data, pos + 16)?;
        let packed = le32(data, pos + 20)?;
        let size = le32(data, pos + 24)?;
        let n = le16(data, pos + 28)?;
        let off = le32(data, pos + 42)?;
        if flags & !0x808 != 0
            || !matches!(le32(data, pos + 38)? >> 28, 0 | 4 | 8)
            || le32(data, off)? != 0x04034b50
            || le16(data, off + 6)? != flags
            || le16(data, off + 8)? != method
            || le16(data, off + 26)? != n
        {
            return Err(BAD.into());
        }
        let name = text(data.get(pos + 46..pos + 46 + n).ok_or(BAD)?)?;
        pos += 46 + n + le16(data, pos + 30)? + le16(data, pos + 32)?;
        let start = off + 30 + n + le16(data, off + 28)?;
        if start + packed > central
            || data.get(off + 30..off + 30 + n) != Some(name.as_bytes())
            || name.is_empty()
            || name.len() > 1024
            || name.contains(['\\', '\0', '\n', '\r', ',', '"'])
            || !valid(&format!("/{}", name.trim_end_matches('/')))
        {
            return Err(BAD.into());
        }
        if name.ends_with('/') && size == 0 {
            continue;
        }
        if name.contains(".data/")
            || name.ends_with(".pth")
            || name.ends_with(".so")
            || name.ends_with(".pyc")
            || name.ends_with(".pyd")
        {
            return Err(UNSUPPORTED.into());
        }
        total += size;
        limited(total, MAX)?;
        let raw = &data[start..start + packed];
        let bytes = match method {
            0 if size == packed => raw.to_vec(),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(raw, size.max(1))
                .map_err(|_| BAD)?,
            _ => return Err("NotImplementedError: ZIP compression".into()),
        };
        if bytes.starts_with(b"\x7fELF") {
            return Err(UNSUPPORTED.into());
        }
        if size != bytes.len()
            || crc32fast::hash(&bytes) as usize != crc
            || files.insert(name.into(), bytes).is_some()
        {
            return Err(BAD.into());
        }
    }
    if pos != end {
        return Err(BAD.into());
    }
    Ok(files)
}
fn prepare(
    data: &[u8],
    package: &str,
    version: &str,
    no_deps: bool,
    cancelled: &dyn Fn() -> bool,
) -> R<BTreeMap<String, Vec<u8>>> {
    let mut files = read_archive(data, cancelled)?;
    let info = format!("{package}-{version}.dist-info");
    let member = |name: &str| format!("{info}/{name}");
    let get = |name: &str| text(files.get(&member(name)).ok_or(BAD)?);
    let wheel = get("WHEEL")?;
    if !wheel
        .lines()
        .any(|l| l.eq_ignore_ascii_case("Root-Is-Purelib: true"))
        || !wheel.lines().any(|l| l == "Tag: py3-none-any")
        || !wheel.lines().any(|l| l.starts_with("Wheel-Version: 1."))
    {
        return Err(UNSUPPORTED.into());
    }
    let metadata = get("METADATA")?;
    let mut name_ok = false;
    let mut version_ok = false;
    for line in metadata.lines().take_while(|l| !l.is_empty()) {
        if let Some(s) = line.strip_prefix("Name: ") {
            name_ok = normalized(s).eq(normalized(package))
        }
        if let Some(s) = line.strip_prefix("Version: ") {
            version_ok = s == version
        }
        if !no_deps && line.starts_with("Requires-Dist:") {
            return Err("NotImplementedError: dependency resolution".into());
        }
    }
    if !name_ok || !version_ok || files.contains_key(&member("entry_points.txt")) {
        return Err(UNSUPPORTED.into());
    }
    let manifest = member("RECORD");
    let mut seen = BTreeSet::new();
    for row in codec::csv_rows(get("RECORD")?, ',')? {
        let [path, hash, size] = row.as_slice() else {
            return Err(BAD.into());
        };
        let file = files.get(path).ok_or(BAD)?;
        if !seen.insert(path.clone())
            || (path == &manifest && (!hash.is_empty() || !size.is_empty()))
            || (path != &manifest
                && (*hash != digest(file) || size.parse::<usize>().ok() != Some(file.len())))
        {
            return Err("ValueError: invalid wheel RECORD".into());
        }
    }
    if seen.len() != files.len() {
        return Err("ValueError: incomplete wheel RECORD".into());
    }
    record(&mut files, &info, true)?;
    Ok(files)
}

fn record(files: &mut BTreeMap<String, Vec<u8>>, info: &str, requested: bool) -> R<()> {
    let manifest = format!("{info}/RECORD");
    files.insert(format!("{info}/INSTALLER"), b"pip\n".to_vec());
    if requested {
        files.insert(format!("{info}/REQUESTED"), vec![]);
    }
    let mut record = String::new();
    for (path, bytes) in files.iter() {
        if path != &manifest {
            record += &format!("{path},{},{}\n", digest(bytes), bytes.len());
            limited(record.len(), MAX)?
        }
    }
    record += &format!("{manifest},,\n");
    files.insert(manifest, record.into_bytes());
    Ok(())
}
impl Fs {
    pub(crate) fn install(
        &mut self,
        root: &str,
        files: BTreeMap<String, Vec<u8>>,
        view: Option<&dyn DirectoryView>,
    ) -> R<()> {
        let available = self.space_for(root); // The install root is a directory.
        let mut total = 0;
        limited(self.files.len() + files.len(), 4096)?;
        let mut dirs = BTreeSet::new();
        let mut writes = BTreeMap::new();
        for (name, data) in files {
            // Sparse staging does not include the installed tree. Check the
            // actual destinations without reading existing file contents.
            let (path, existing) = self.resolve_entry(&format!("{root}/{name}"), view, true)?;
            if existing.is_some() || dirs.contains(&path) {
                return Err("FileExistsError: install target is occupied".into());
            }
            limited(data.len(), MAX)?;
            total += data.len();
            limited(total, available)?;
            let mut dir = parent(&path);
            while !self.dirs.contains_key(dir) {
                if writes.contains_key(dir) || self.is_file(dir) {
                    return Err("NotADirectoryError".into());
                }
                dirs.insert(dir.to_string());
                limited(dirs.len() + self.dirs.len(), 4096)?;
                dir = parent(dir)
            }
            if self.dirs[dir] & 0o300 != 0o300 {
                return Err("PermissionError: install target".into());
            }
            writes.insert(path, data);
        }
        for d in dirs {
            self.insert_dir(d, 0o755);
        }
        for (path, bytes) in writes {
            self.files.insert(path.clone(), (0o644, Arc::new(bytes)));
            self.dirty.insert(path);
        }
        Ok(())
    }
}
/// Offline selection is shared by the interpreter and input discovery.
/// Only the installer validates the archive and can publish its contents.
pub struct WheelPlan<'a> {
    pub dest: Cow<'a, str>,
    pub links: &'a str,
    pub spec: &'a str,
    pub no_deps: bool,
    pub quiet: bool,
    local: bool,
}
impl WheelPlan<'_> {
    pub fn matches(&self, filename: &str) -> bool {
        if self.spec.ends_with(".whl") {
            return filename == self.spec.rsplit('/').next().unwrap_or_default();
        }
        self.candidate(filename).is_some()
    }

    fn candidate<'a>(&self, filename: &'a str) -> Option<(&'a str, &'a str)> {
        let (name, version) = wheel_info(filename).ok()?;
        let (want, ver) = self
            .spec
            .split_once("==")
            .map_or((self.spec, None), |(name, v)| (name, Some(v)));
        (ver.is_none_or(|v| v == version) && normalized(name).eq(normalized(want)))
            .then_some((name, version))
    }
}
pub fn wheel_plan<'a>(
    args: &'a [String],
    env: &'a BTreeMap<String, String>,
) -> Result<WheelPlan<'a>, String> {
    let mut args = args.iter().map(String::as_str);
    if args.next() != Some("install") {
        return Err("NotImplementedError: expected pip install".into());
    }
    let mut dest = env.get("PIP_TARGET").map(String::as_str);
    let mut links = env.get("PIP_FIND_LINKS").map(String::as_str);
    let mut quiet = false;
    let mut no_deps = false;
    let mut spec = None;
    while let Some(x) = args.next() {
        match x {
            "--no-index" | "--no-compile" | "--disable-pip-version-check" => {}
            "--quiet" | "-q" => quiet = true,
            "--no-deps" => no_deps = true,
            "--target" | "-t" => dest = Some(args.next().ok_or("ValueError: missing target")?),
            "--find-links" | "-f" => {
                links = Some(args.next().ok_or("ValueError: missing wheel directory")?)
            }
            _ if x.starts_with("--target=") => dest = Some(&x[9..]),
            _ if x.starts_with("--find-links=") => links = Some(&x[13..]),
            _ if x.starts_with('-') || spec.is_some() => {
                return Err("NotImplementedError: pip arguments".into());
            }
            _ => spec = Some(x),
        }
    }
    let spec = spec.ok_or("ValueError: no requirement")?;
    Ok(WheelPlan {
        dest: dest.map(Cow::Borrowed).unwrap_or_else(|| site(env)),
        links: links.unwrap_or("."),
        local: links.is_none(),
        spec,
        no_deps,
        quiet,
    })
}
impl WheelPlan<'_> {
    // An explicit location is authoritative. A bad archive, ambiguous
    // selection or failed validation must never select a different source.
    fn resolve(
        &self,
        fs: &Fs,
        cancelled: &dyn Fn() -> bool,
    ) -> R<(BTreeMap<String, Vec<u8>>, String)> {
        let (path, package, version) = if self.spec.ends_with(".whl") {
            let path = fs.path(self.spec)?;
            let (name, version) = wheel_info(filename(self.spec))?;
            (path, name, version)
        } else {
            let base = fs.path(self.links)?;
            let mut names = fs
                .files
                .keys()
                .filter(|p| parent(p) == base)
                .filter_map(|p| {
                    let (name, version) = self.candidate(filename(p))?;
                    Some((p, name, version))
                });
            let Some((found, name, version)) = names.next() else {
                if self.local {
                    return native::resolve(self.spec, self.no_deps, cancelled);
                }
                return Err(NO_MATCH.into());
            };
            if names.next().is_some() {
                return Err("ValueError: pin an exact version".into());
            }
            (fs.path(found)?, name, version)
        };
        let files = prepare(
            fs.resident(&path)?,
            package,
            version,
            self.no_deps,
            cancelled,
        )?;
        Ok((files, format!("{package}-{version}")))
    }
}

impl Vm<'_> {
    pub fn pip(&mut self, args: &[String]) -> R<i32> {
        self.tick()?;
        let plan = wheel_plan(args, &self.fs.env)?;
        let (files, installed) = plan.resolve(&self.fs, self.cancelled)?;
        let quiet = plan.quiet;
        let target = plan.dest.into_owned();
        let (dest, entry) = self.fs.resolve_entry(&target, self.paths, true)?;
        if matches!(entry, Some(PathKind::File)) {
            return Err("NotADirectoryError".into());
        }
        self.tick()?;
        self.fs.install(&dest, files, self.paths)?;
        if !quiet {
            push(
                &mut self.fs.out,
                format!("Successfully installed {installed}\n").as_bytes(),
            )?;
        }
        Ok(0)
    }
}
