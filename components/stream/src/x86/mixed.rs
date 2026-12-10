//! Verified memory-site leaves for mixed images. Each site has one fixed native
//! operation. Branches, registers and all non-memory instructions stay in the image.
use super::*;
use iface_stream::{ExecuteError, RegisterFrame, View, mixed::MixedAccess};

type Leaf = extern "C" fn(&mut RegisterFrame, &mut MixedEntry<'_, '_, '_>, usize) -> u64;

#[repr(C)]
pub(super) struct Site {
    leaf: Leaf,
    pc: u32,
    offset: Offset,
    width: usize,
    reg: usize,
    replacement: usize,
}

// The stubs read the table pointer at offset zero. Every other field is used
// only by Rust. The table and its immutable leaf addresses come from the proof.
#[repr(C)]
pub struct MixedEntry<'a, 'b, 'words> {
    table: *const Site,
    sites: &'a [Site],
    access: &'a mut MixedAccess<'b, 'words>,
}

pub struct MixedImage {
    image: NativeImage,
    sites: Vec<Site>,
}

#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
enum Kind {
    LoadByte,
    StoreByte,
    Load,
    Store,
    LoadScalar,
    StoreScalar,
    LoadVector,
    StoreVector,
    Add,
    Swap,
    Cas,
}

impl MixedImage {
    pub fn new(f: &VerifiedFragment) -> Result<Option<Self>, TranslationError> {
        if !(f.memory().iter().any(|s| s.atomic) && f.memory().iter().any(|s| !s.atomic)) {
            return Ok(None);
        }
        let image = assemble(f, ImageMode::Mixed).map_err(|(_, e)| e)?;
        let mut sites = Vec::with_capacity(f.memory().len());
        use MemoryOp::*;
        for (index, site) in f.memory().iter().enumerate() {
            let Op::Memory { op, site: actual } = f.instructions()[site.pc as usize].op else {
                unreachable!()
            };
            assert_eq!(actual, index);
            let (leaf, reg, replacement): (Leaf, usize, usize) = match op {
                LoadByte(r) => (execute::<{ Kind::LoadByte as u8 }>, r.index(), 0),
                StoreByte(r) => (execute::<{ Kind::StoreByte as u8 }>, r.index(), 0),
                Load(r) => (execute::<{ Kind::Load as u8 }>, r.index(), 0),
                Store(r) => (execute::<{ Kind::Store as u8 }>, r.index(), 0),
                LoadScalar(r) => (execute::<{ Kind::LoadScalar as u8 }>, r.index(), 0),
                StoreScalar(r) => (execute::<{ Kind::StoreScalar as u8 }>, r.index(), 0),
                LoadVector(r) => (execute::<{ Kind::LoadVector as u8 }>, r.index(), 0),
                StoreVector(r) => (execute::<{ Kind::StoreVector as u8 }>, r.index(), 0),
                AtomicAdd(r) => (execute::<{ Kind::Add as u8 }>, r.index(), 0),
                AtomicSwap(r) => (execute::<{ Kind::Swap as u8 }>, r.index(), 0),
                AtomicCompareExchange {
                    expected,
                    replacement,
                } => (
                    execute::<{ Kind::Cas as u8 }>,
                    expected.index(),
                    replacement.index(),
                ),
            };
            sites.push(Site {
                leaf,
                pc: site.pc,
                offset: site.offset,
                width: op.width() as usize,
                reg,
                replacement,
            });
        }
        Ok(Some(Self { image, sites }))
    }

    pub fn bytes(&self) -> &[u8] {
        self.image.bytes()
    }

    pub fn entry_offset(&self, pc: u32) -> Option<usize> {
        self.image.entry_offset(pc)
    }

    /// Map a fault in the secondary image into the published fragment's source map.
    pub fn primary_offset(&self, mixed_offset: usize, primary: &NativeImage) -> Option<usize> {
        let pc = self.image.source.as_ref()?.pc(mixed_offset)?;
        primary.source.as_ref()?.starts.get(pc as usize).copied()
    }

    pub fn entry<'a, 'b, 'words>(
        &'a self,
        access: &'a mut MixedAccess<'b, 'words>,
    ) -> Result<MixedEntry<'a, 'b, 'words>, ExecuteError> {
        if self.sites.len() != access.views.len()
            || self
                .sites
                .iter()
                .zip(access.views)
                .any(|(site, view)| match (site.offset, view) {
                    (Offset::Constant(_), View::Region { length, .. }) => *length != site.width,
                    (Offset::Register(_), View::Bounds) => true,
                    _ => false,
                })
        {
            return Err(ExecuteError::InvalidView);
        }
        Ok(MixedEntry {
            table: self.sites.as_ptr(),
            sites: &self.sites,
            access,
        })
    }
}

extern "C" fn execute<const K: u8>(
    frame: &mut RegisterFrame,
    entry: &mut MixedEntry<'_, '_, '_>,
    index: usize,
) -> u64 {
    let site = &entry.sites[index];
    let access = &mut entry.access;
    let (buffer, base, length) = match access.views[index] {
        View::Open => return NativeStop::OpenRegion(site.pc).encode(),
        View::Bounds => return NativeStop::Bounds(site.pc).encode(),
        View::Region {
            buffer,
            offset,
            length,
        } => (buffer, offset, length),
    };
    let relative = match site.offset {
        Offset::Constant(_) => 0,
        Offset::Register(r) => frame.words[r.index()] as usize,
    };
    let bounds = NativeStop::Bounds(site.pc).encode();
    if relative.checked_add(site.width).is_none_or(|e| e > length) {
        return bounds;
    }
    let Some(start) = base.checked_add(relative) else {
        return bounds;
    };
    let Some(last) = start.checked_add(site.width - 1) else {
        return bounds;
    };
    let Some(&op) = access.operands.get(buffer) else {
        return bounds;
    };
    let r = site.reg;
    if K == Kind::Add as u8 || K == Kind::Swap as u8 || K == Kind::Cas as u8 {
        if !start.is_multiple_of(8) {
            return NativeStop::Unaligned(site.pc).encode();
        }
        let Some(word) = op.writable().and_then(|words| words.get(start / 8)) else {
            return bounds;
        };
        let page = start / iface_object::PAGE_SIZE;
        if !access.written.contains_page(buffer, page) {
            return bounds;
        }
        let value = frame.words[r];
        let replacement = frame.words[site.replacement];
        use iface_stream::mixed::WordUpdate;
        let operation = if K == Kind::Add as u8 {
            WordUpdate::Add(value)
        } else if K == Kind::Swap as u8 {
            WordUpdate::Swap(value)
        } else {
            WordUpdate::CompareExchange { expected: value, replacement }
        };
        let (old, wrote) = access.pages.update(word, buffer, start, operation);
        frame.words[r] = old;
        if wrote {
            access.written.mark(buffer, page);
        }
    } else if K == Kind::Store as u8
        || K == Kind::StoreByte as u8
        || K == Kind::StoreScalar as u8
        || K == Kind::StoreVector as u8
    {
        if op.writable().is_none_or(|w| last / 8 >= w.len()) {
            return bounds;
        }
        let bytes = frame.words[r].to_le_bytes();
        let src = if K == Kind::StoreScalar as u8 || K == Kind::StoreVector as u8 {
            &frame.vectors[r][..site.width]
        } else {
            &bytes[..site.width]
        };
        #[cfg(target_os = "none")]
        if let Some(t) = access.timing.as_deref_mut()
            && core::mem::take(&mut t.retry)
        {
            t.resumed = agent_base::apic::tsc();
        }
        match access.pages.store(buffer, start, src) {
            Ok(true) => (),
            Ok(false) => {
                #[cfg(target_os = "none")]
                if let Some(t) = access.timing.as_deref_mut() {
                    t.stopped = agent_base::apic::tsc();
                }
                access.missing = Some((buffer, start, site.width));
                return NativeStop::PrivatePage(site.pc).encode();
            }
            Err(_) => return bounds,
        }
    } else {
        let mut bytes = [0; 16];
        if access
            .pages
            .load(op, buffer, start, &mut bytes[..site.width])
            .is_err()
        {
            return bounds;
        }
        if K == Kind::LoadScalar as u8 || K == Kind::LoadVector as u8 {
            frame.vectors[r] = bytes;
        } else {
            frame.words[r] = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        }
    }
    0
}

impl Emitter {
    pub(super) fn mixed_site(&mut self, index: usize, pc: u32) -> Result<(), TranslationError> {
        let displacement = i32::try_from(
            index
                .checked_mul(size_of::<Site>())
                .ok_or(TranslationError::ViewTableTooLarge)?,
        )
        .map_err(|_| TranslationError::ViewTableTooLarge)?;
        self.resumes.insert(pc);
        self.bytes.extend_from_slice(&STORE_RDI);
        self.bytes
            .extend_from_slice(&[0x57, 0x56, 0x51, 0x48, 0x8b, 0x06, 0xba]); // preserve frame, context and checkpoint; load table
        self.bytes.extend_from_slice(&(index as u32).to_le_bytes());
        self.bytes.extend_from_slice(&[0xff, 0x90]); // call [rax + site.leaf]
        self.bytes.extend_from_slice(&displacement.to_le_bytes());
        self.bytes
            .extend_from_slice(&[0x59, 0x5e, 0x5f, 0x48, 0x85, 0xc0, 0x74, 0x01, 0xc3]);
        self.bytes.extend_from_slice(&LOAD_RDI);
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn shared_entry_requires_a_mixed_proof_and_its_view_shapes() {
    for op in ["mov r8,[data+0]", "xadd [data+0],r8"] {
        let f = crate::verify(&alloc::format!(".entry e\ne:\n{op}\nret"), &[]).unwrap();
        assert!(MixedImage::new(&f).unwrap().is_none());
    }
    let f = crate::verify(".entry e\ne:\nxadd [data+0],r8\nmov r9,[data+r8]\nret", &[]).unwrap();
    let mixed = MixedImage::new(&f).unwrap().unwrap();
    let mut access = MixedAccess {
        operands: &[],
        views: &[
            View::Region {
                buffer: 0,
                offset: 0,
                length: 16,
            },
            View::Open,
        ],
        pages: &mut crate::mixed::MixedPages::default(),
        written: &mut crate::mixed::SharedWrites::default(),
        timing: None,
        missing: None,
    };
    assert!(matches!(
        mixed.entry(&mut access),
        Err(ExecuteError::InvalidView)
    ));
    access.views = &[View::Open, View::Bounds];
    assert!(matches!(
        mixed.entry(&mut access),
        Err(ExecuteError::InvalidView)
    ));
}
