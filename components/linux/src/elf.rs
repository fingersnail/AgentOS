use super::gate::ServiceState;
use super::mapping::{AT_REGION_COUNT, AT_REGIONS, Mapper, Regions};
use super::memory::{Frame, ImagePages, Memory};
use agent_base::sync::ThreadLock;
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use iface_domain::{
    AddressSpace, Domains, Execution, PAGE_SIZE, Protection, RegionMode, Registers,
    USER_TOP,
};
use iface_environment::ImageRegionMappings;
use iface_platform::Entropy;
use iface_platform::{Locked, user_memory};

pub const PAGE: u64 = PAGE_SIZE as u64;
const STACK_TOP: u64 = USER_TOP - 0x20_0000;
pub(super) const STACK_LEN: usize = 8 << 20;
pub const PIE_BASE: u64 = 0x4000_0000;
pub type Error = &'static str;
pub(super) const PAGE_ALLOCATION: Error = "ELF page allocation failed";

pub(super) fn object_error(error: Error) -> iface_object::ObjectError {
    if error == PAGE_ALLOCATION {
        iface_object::ObjectError::OutOfMemory
    } else {
        iface_object::ObjectError::InvalidData
    }
}

fn domain_error(error: iface_domain::Error, context: Error) -> Error {
    if error == iface_domain::Error::Exhausted {
        PAGE_ALLOCATION
    } else {
        context
    }
}

/// The initial stack belongs to a fresh address space which is published only
/// after exec succeeds. Write tables there without a full-size kernel copy.
struct InitialStack<'a> {
    top: u64,
    bottom: u64,
    memory: &'a mut Memory,
    space: &'a dyn AddressSpace,
}

impl InitialStack<'_> {
    fn reserve(&mut self, len: usize, alignment: u64) -> Result<u64, Error> {
        let start = self.top.checked_sub(len as u64).ok_or("arguments exceed stack")?
            & !(alignment - 1);
        if start < self.bottom {
            return Err("arguments exceed stack");
        }
        self.memory
            .prepare(self.space, start, len, iface_domain::Access::Write)
            .map_err(|e| domain_error(e, "fault initial stack"))?;
        self.top = start;
        Ok(start)
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<u64, Error> {
        let start = self.reserve(bytes.len(), 1)?;
        self.space
            .write(start, bytes)
            .map_err(|e| domain_error(e, "write initial stack"))?;
        Ok(start)
    }

    fn words(&mut self, words: &[u64], alignment: u64) -> Result<u64, Error> {
        let start = self.reserve(core::mem::size_of_val(words), alignment)?;
        let mut encoded = [0u8; 1024];
        let mut address = start;
        for chunk in words.chunks(encoded.len() / 8) {
            let bytes = &mut encoded[..core::mem::size_of_val(chunk)];
            for (dst, word) in bytes.chunks_exact_mut(8).zip(chunk) {
                dst.copy_from_slice(&word.to_le_bytes());
            }
            self.space
                .write(address, bytes)
                .map_err(|e| domain_error(e, "write initial stack"))?;
            address += bytes.len() as u64;
        }
        Ok(start)
    }
}

pub fn page_end(n: u64) -> Option<u64> {
    Some(n.checked_add(PAGE - 1)? & !(PAGE - 1))
}
fn array<const N: usize>(b: &[u8], p: usize) -> Result<[u8; N], Error> {
    b.get(p..)
        .and_then(|s| s.first_chunk())
        .copied()
        .ok_or("truncated ELF")
}
fn u16_at(b: &[u8], p: usize) -> Result<u16, Error> {
    Ok(u16::from_le_bytes(array(b, p)?))
}
fn u32_at(b: &[u8], p: usize) -> Result<u32, Error> {
    Ok(u32::from_le_bytes(array(b, p)?))
}
fn u64_at(b: &[u8], p: usize) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(array(b, p)?))
}

pub struct Image {
    pub profile: super::profile::Handle,
    pub gate: Arc<super::gate::Gate>,
    pub space: Arc<dyn AddressSpace>,
    pub thread: Box<dyn Execution>,
    pub heap: u64,
    pub memory: Arc<ThreadLock<Memory>>,
    pub regions: Arc<ServiceState<Box<Regions>>>,
}

impl Image {
    pub fn share(&self, regs: Registers) -> Result<Self, iface_domain::Error> {
        Ok(Self {
            profile: self.profile.clone(),
            gate: self.gate.clone(),
            space: self.space.clone(),
            thread: self.space.clone().execution(regs)?,
            heap: self.heap,
            memory: self.memory.clone(),
            regions: self.regions.clone(),
        })
    }
    /// Linux fork gives the child private memory and a zero syscall return.
    /// The stopped parent owns its mappings throughout this snapshot.
    pub fn copy_process(&self, domains: &dyn Domains) -> Result<Self, iface_domain::Error> {
        let space = domains.create()?;
        let (memory, regions) = self.regions.with(|r| {
            // Acquire the file map first so a lease publication never stretches
            // the interval in which parent user threads cannot enter.
            let _snapshot = self.gate.pause();
            let memory = self.memory.with(|m| m.fork(&*self.space))?;
            Ok::<_, iface_domain::Error>((memory, r.fork(&*self.space, &*space)?))
        })?;
        let mut regs = self.thread.registers();
        regs.rax = 0;
        let thread = space.clone().execution(regs)?;
        Ok(Self {
            profile: self.profile.clone(),
            gate: regions.gate.clone(),
            space,
            thread,
            heap: self.heap,
            memory: Arc::new(ThreadLock::new(memory)),
            regions: Arc::new(ServiceState::new(Box::new(regions))),
        })
    }
}
struct Load<'a> {
    address: u64,
    size: usize,
    protection: Protection,
    initial: &'a [u8],
}
struct Headers<'a> {
    interpreter: Option<&'a str>,
    bias: u64,
    entry: u64,
    loads: Vec<Load<'a>>,
    phdr: u64,
    count: u16,
    phbytes: &'a [u8],
    heap: u64,
}
impl<'a> Headers<'a> {
    fn parse(b: &'a [u8], pie_base: u64) -> Result<Self, Error> {
        if b.get(..7) != Some(b"\x7fELF\x02\x01\x01")
            || u16_at(b, 18)? != 62
            || u32_at(b, 20)? != 1
            || u16_at(b, 52)? != 64
            || u16_at(b, 54)? != 56
        {
            return Err("expected x86-64 ELF64");
        }
        let bias = match u16_at(b, 16)? {
            2 => 0,
            3 => pie_base,
            _ => return Err("unsupported ELF type"),
        };
        let entry = u64_at(b, 24)?.checked_add(bias).ok_or("invalid entry")?;
        let off = u64_at(b, 32)? as usize;
        let count = u16_at(b, 56)?;
        let end = off
            .checked_add(usize::from(count) * 56)
            .ok_or("invalid program headers")?;
        let phbytes = b.get(off..end).ok_or("invalid program headers")?;
        let mut loads = Vec::new();
        let mut phdr = 0;
        let mut heap = 0;
        let mut executable = false;
        let mut interpreter = None;
        for h in phbytes.chunks_exact(56) {
            match u32_at(h, 0)? {
                3 => {
                    let at = usize::try_from(u64_at(h, 8)?).map_err(|_| "invalid interpreter")?;
                    let len = usize::try_from(u64_at(h, 32)?).map_err(|_| "invalid interpreter")?;
                    if interpreter.is_some() || !(2..=4096).contains(&len) {
                        return Err("invalid interpreter");
                    }
                    let name = b
                        .get(at..at.checked_add(len).ok_or("invalid interpreter")?)
                        .and_then(|raw| raw.strip_suffix(&[0]))
                        .ok_or("invalid interpreter")?;
                    let name = core::str::from_utf8(name).map_err(|_| "invalid interpreter")?;
                    if !name.starts_with('/') || name.as_bytes().contains(&0) {
                        return Err("invalid interpreter");
                    }
                    interpreter = Some(name);
                    continue;
                }
                1 => {}
                _ => continue,
            }
            let flags = u32_at(h, 4)?;
            let file = u64_at(h, 8)?;
            let va = u64_at(h, 16)?
                .checked_add(bias)
                .ok_or("invalid segment address")?;
            let filesz = u64_at(h, 32)?;
            let mem = u64_at(h, 40)?;
            let align = u64_at(h, 48)?;
            let last = va.checked_add(mem).ok_or("segment overflow")?;
            let file_end = file.checked_add(filesz).ok_or("file overflow")?;
            if filesz > mem
                || file_end > b.len() as u64
                || va % PAGE != file % PAGE
                || align > 1 && (!align.is_power_of_two() || va % align != file % align)
                || last > USER_TOP
            {
                return Err("invalid load extent");
            }
            if mem == 0 {
                continue;
            }
            let address = va & !(PAGE - 1);
            let finish = page_end(last).ok_or("segment overflow")?;
            if address == 0 || finish > STACK_TOP - STACK_LEN as u64 {
                return Err("segment outside user image");
            }
            let protection = match flags & 3 {
                0 => Protection::Read,
                1 => Protection::ReadExecute,
                2 => Protection::ReadWrite,
                _ => return Err("writable executable segment"),
            };
            if protection == Protection::ReadExecute && (va..last).contains(&entry) {
                executable = true;
            }
            if file <= off as u64 && end as u64 <= file_end {
                phdr = va + (off as u64 - file);
            }
            let initial = if filesz == 0 {
                &b[..0]
            } else {
                &b[(file - va % PAGE) as usize..file_end as usize]
            };
            user_memory::try_reserve(&mut loads, 1).map_err(|_| PAGE_ALLOCATION)?;
            loads.push(Load {
                address,
                size: (finish - address) as usize,
                protection,
                initial,
            });
            heap = heap.max(finish);
        }
        if !executable {
            return Err("entry is outside executable text");
        }
        Ok(Self {
            interpreter,
            bias,
            entry,
            loads,
            phdr,
            count,
            phbytes,
            heap,
        })
    }
}

#[cfg(test)]
fn entry(bytes: &[u8]) -> Result<u64, Error> {
    Ok(Headers::parse(bytes, PIE_BASE)?.entry)
}

fn load_pages<T>(
    bytes: &[u8],
    page: impl Fn(&[u8]) -> Result<Arc<T>, iface_object::ObjectError>,
) -> Result<Vec<Arc<T>>, Error> {
    let mut pages = Vec::new();
    user_memory::try_reserve_exact(&mut pages, bytes.len().div_ceil(PAGE_SIZE)).map_err(|_| PAGE_ALLOCATION)?;
    for chunk in bytes.chunks(PAGE_SIZE) {
        pages.push(page(chunk).map_err(|_| PAGE_ALLOCATION)?);
    }
    Ok(pages)
}
struct Segment {
    address: u64,
    size: usize,
    protection: Protection,
    initial: Arc<ImagePages>,
}
pub struct Prepared {
    interpreter: Option<String>,
    bias: u64,
    pub entry: u64,
    loads: Vec<Segment>,
    phdr: u64,
    count: u16,
    phbytes: Box<[u8]>,
    heap: u64,
}
impl Prepared {
    pub(super) fn mapped(&self) -> bool {
        self.loads.iter().any(|seg| Arc::strong_count(&seg.initial) > 1)
    }

    pub fn parse(bytes: &[u8], bias: u64) -> Result<Self, Error> {
        let h = Headers::parse(bytes, bias)?;
        use iface_object::RegionPages;
        let mut loads = Vec::new();
        user_memory::try_reserve_exact(&mut loads, h.loads.len()).map_err(|_| PAGE_ALLOCATION)?;
        for seg in h.loads {
            let initial = match seg.protection {
                Protection::Read | Protection::ReadWrite =>
                    ImagePages::Data(load_pages(seg.initial, RegionPages::page_from_bytes)?),
                Protection::ReadExecute =>
                    ImagePages::Execute(load_pages(seg.initial, RegionPages::sealed_from_bytes)?),
            };
            loads.push(Segment {
                address: seg.address,
                size: seg.size,
                protection: seg.protection,
                initial: Arc::new(initial),
            });
        }
        Ok(Self {
            interpreter: h.interpreter.map(user_memory::try_string).transpose().map_err(|_| PAGE_ALLOCATION)?,
            bias: h.bias,
            entry: h.entry,
            loads,
            phdr: h.phdr,
            count: h.count,
            phbytes: user_memory::copy_bytes(h.phbytes).map_err(|_| PAGE_ALLOCATION)?.into_boxed_slice(),
            heap: h.heap,
        })
    }
}
pub fn load<S: AsRef<[u8]>>(
    domains: &dyn Domains,
    entropy: &dyn Entropy,
    h: &Prepared,
    argv: &[S],
    envp: &[S],
    mapper: Arc<Mapper>,
    bindings: ImageRegionMappings,
    vdso: Option<super::vdso::Vdso>,
    resolve: impl FnOnce(&str, u64) -> Result<Arc<Prepared>, Error>,
) -> Result<Image, Error> {
    let profile = mapper.profile.clone();
    let loader = h
        .interpreter
        .as_deref()
        .map(|path| {
            profile.timed("linux.profile.phase.interpreter.import", || {
                resolve(path, h.heap.max(0x8000_0000))
            })
        })
        .transpose()?;
    if loader.as_ref().is_some_and(|ld| ld.interpreter.is_some()) {
        return Err("nested ELF interpreter");
    }
    let space = domains.create().map_err(|e| domain_error(e, "create address space"))?;
    let mut memory = Memory::new(mapper.zero.clone(), mapper.pages.clone());
    for (image, phase) in core::iter::once((h, "linux.profile.phase.elf.segment"))
        .chain(loader.as_deref().map(|ld| (ld, "linux.profile.phase.interpreter.segment")))
    {
        for seg in &image.loads {
            let _span = profile.span(phase);
            memory.reserve_image(
                seg.address..seg.address + seg.size as u64,
                seg.protection,
                seg.initial.clone(),
            ).map_err(|_| "overlapping ELF segments")?;
        }
    }
    let phdr = if h.phdr != 0 {
        h.phdr
    } else {
        let len = page_end(h.phbytes.len() as u64).ok_or("headers too large")?;
        let va = STACK_TOP - STACK_LEN as u64 - PAGE - len;
        memory
            .reserve(va..va + len, Some(Protection::Read), false)
            .map_err(|_| "reserve program headers")?;
        let frames = load_pages(&h.phbytes, iface_object::RegionPages::page_from_bytes)?;
        space
            .map_region(
                va,
                len as usize,
                Protection::Read,
                RegionMode::CopyOnWrite,
                &frames,
            )
            .map_err(|e| domain_error(e, "map program headers"))?;
        for (i, page) in frames.into_iter().enumerate() {
            memory.initial(va + i as u64 * PAGE, Frame::Data(page));
        }
        va
    };
    let bottom = STACK_TOP - STACK_LEN as u64;
    memory
        .reserve(bottom..STACK_TOP, Some(Protection::ReadWrite), false)
        .map_err(|_| "reserve stack")?;
    let sysinfo = vdso
        .map(|v| v.install(&mut memory, &*space, STACK_TOP + PAGE))
        .transpose()?;
    let mut stack = InitialStack {
        top: STACK_TOP,
        bottom,
        memory: &mut memory,
        space: &*space,
    };
    // Store naturally aligned records in the private initial stack. The guest can
    // discover loader-assigned addresses without assuming a slot numbering scheme.
    let descriptor_count = bindings.entries().count();
    let size = descriptor_count.checked_mul(24).ok_or("arguments exceed stack")?;
    let descriptor_address = stack.reserve(size, 8)?;
    let mut address = descriptor_address;
    let mut block = [0u8; 24 * 32];
    let mut used = 0;
    let regions = Regions::layout(mapper, bindings, stack.memory, |words| {
        for word in words {
            block[used..used + 8].copy_from_slice(&word.to_le_bytes());
            used += 8;
        }
        if used == block.len() {
            space.write(address, &block).map_err(|e| if e == iface_domain::Error::Exhausted { 12 } else { 14 })?;
            address += used as u64;
            used = 0;
        }
        Ok(())
    }).map_err(|errno| if errno == 12 { PAGE_ALLOCATION } else { "region address space" })?;
    if used != 0 {
        space.write(address, &block[..used]).map_err(|e| domain_error(e, "write region descriptors"))?;
    }
    let mut random = [0; 16];
    entropy
        .fill(&mut random)
        .map_err(|_| "entropy unavailable")?;
    let random = stack.bytes(&random)?;
    let mut words = Vec::new();
    // argc, argv/envp terminators, 15 auxv pairs, optional vDSO and AT_NULL.
    let count = argv.len()
        .checked_add(envp.len())
        .and_then(|n| n.checked_add(1 + 2 + 30 + 2 + 2))
        .ok_or("arguments exceed stack")?;
    user_memory::try_reserve_exact(&mut words, count).map_err(|_| PAGE_ALLOCATION)?;
    words.push(argv.len() as u64);
    for vector in [argv, envp] {
        for s in vector {
            let bytes = s.as_ref();
            if bytes.contains(&0) {
                return Err("NUL in argument");
            }
            stack.bytes(&[0])?;
            words.push(stack.bytes(bytes)?);
        }
        words.push(0);
    }
    words.extend([
        3,
        phdr,
        4,
        56,
        5,
        u64::from(h.count),
        6,
        PAGE,
        7,
        loader.as_ref().map_or(0, |ld| ld.bias),
        9,
        h.entry,
        11,
        1000,
        12,
        1000,
        13,
        1000,
        14,
        1000,
        17,
        100,
        23,
        0,
        25,
        random,
        AT_REGIONS,
        descriptor_address,
        AT_REGION_COUNT,
        descriptor_count as u64,
    ]);
    if let Some(address) = sysinfo {
        words.extend([33, address]); // AT_SYSINFO_EHDR
    }
    words.extend([0, 0]);
    let sp = stack.words(&words, 16)?;
    let thread = space
        .clone()
        .execution(Registers {
            rip: loader.as_ref().map_or(h.entry, |ld| ld.entry),
            rsp: sp,
            rflags: 0x202,
            ..Registers::default()
        })
        .map_err(|e| domain_error(e, "create user context"))?;
    Ok(Image {
        profile,
        gate: regions.gate.clone(),
        space,
        thread,
        heap: h.heap,
        regions: Arc::new(ServiceState::new(Box::new(regions))),
        memory: Arc::new(ThreadLock::new(memory)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_reuses_live_mappings_and_discards_the_last_unmapped_image() {
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/hello"));
        let cache = super::super::images::Cache::new();
        let open = Arc::new(Prepared::parse(bytes, PIE_BASE).unwrap());
        let mapped = open.loads[0].initial.clone();
        cache.insert(0, open);
        cache.insert(1, Arc::new(Prepared::parse(bytes, PIE_BASE).unwrap()));
        cache.discard_unmapped();
        assert!(Arc::ptr_eq(&mapped, &cache.get(&0).unwrap().loads[0].initial));
        assert!(cache.get(&1).is_none());
        drop(mapped);
        cache.discard_unmapped();
        assert!(cache.get(&0).is_none());
    }

    #[test]
    fn prepared_code_preserves_file_bytes_and_zeros_the_last_page() {
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/hello"));
        let raw = Headers::parse(bytes, PIE_BASE).unwrap();
        let image = Prepared::parse(bytes, PIE_BASE).unwrap();
        let mut code = 0;
        for (load, seg) in raw.loads.iter().zip(&image.loads) {
            if let ImagePages::Execute(pages) = seg.initial.as_ref() {
                code += pages.len();
                for (i, page) in pages.iter().enumerate() {
                    for off in 0..PAGE_SIZE {
                        assert_eq!(
                            page.byte(off),
                            load.initial.get(i * PAGE_SIZE + off).copied().unwrap_or(0)
                        );
                    }
                }
            }
        }
        assert!(code > 0);
    }
    #[test]
    fn executable_and_pie_headers_and_truncated_segments() {
        for file in [
            include_bytes!(concat!(env!("OUT_DIR"), "/hello")).as_slice(),
            include_bytes!(concat!(env!("OUT_DIR"), "/hello-pie")).as_slice(),
        ] {
            assert!(entry(file).unwrap() > 0);
            assert!(entry(&file[..63]).is_err());
            let mut corrupt = file.to_vec();
            corrupt[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
            assert!(entry(&corrupt).is_err());
        }
    }

    #[test]
    fn loader_rejects_malformed_interpreter_and_writable_code() {
        let image = include_bytes!(concat!(env!("OUT_DIR"), "/hello"));
        let table = u64_at(image, 32).unwrap() as usize;
        let load = (0..usize::from(u16_at(image, 56).unwrap()))
            .map(|i| table + i * 56)
            .find(|&h| u32_at(image, h) == Ok(1) && u32_at(image, h + 4).unwrap() & 1 != 0)
            .unwrap();
        let mut bytes = image.to_vec();
        bytes[load..load + 4].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(entry(&bytes), Err("invalid interpreter"));
        bytes[load..load + 4].copy_from_slice(&1u32.to_le_bytes());
        bytes[load + 4..load + 8].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(entry(&bytes), Err("writable executable segment"));
    }
    #[test]
    fn interpreter_is_an_absolute_nul_terminated_path_inside_the_file() {
        let exe = include_bytes!("/usr/bin/grep");
        let header = Headers::parse(exe, PIE_BASE).unwrap();
        assert_eq!(header.interpreter, Some("/lib64/ld-linux-x86-64.so.2"));
        let mut bytes = exe.to_vec();
        let at = header.interpreter.unwrap().as_ptr() as usize - exe.as_ptr() as usize;
        bytes[at] = b'.';
        assert_eq!(entry(&bytes), Err("invalid interpreter"));
        bytes[at] = b'/';
        bytes[at + header.interpreter.unwrap().len()] = b'x';
        assert_eq!(entry(&bytes), Err("invalid interpreter"));
    }
}
