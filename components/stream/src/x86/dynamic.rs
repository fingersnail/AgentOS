use super::*;

// The architectural words and vectors are live in registers during a body.
// These two spill-frame slots are free until the next complete frame save.
const BASE: u8 = 112;
const LIMIT: u8 = 120;

#[derive(Clone, Copy)]
pub(super) struct Window {
    width: u8,
    writable: bool,
    origin_field: i32,
}

impl Window {
    pub(super) fn for_sites(sites: &[MemorySite]) -> Option<Self> {
        let first = sites.first()?;
        if !sites.iter().all(|s| {
            s.name == first.name
                && s.width == first.width
                && !s.atomic
                && matches!(s.offset, Offset::Register(_))
        }) {
            return None;
        }
        Some(Self {
            width: first.width,
            writable: sites.iter().any(|s| s.write),
            origin_field: i32::try_from(sites.len().checked_mul(16)?).ok()?,
        })
    }

    /// Prepare the entire flat view or the first mapped page of a paged view.
    /// An exclusive offset limit of zero sends even offset zero to the normal
    /// resolver. It distinguishes open slots, short regions, COW and page splits.
    pub(super) fn enter(self, b: &mut Vec<u8>) {
        let bind = |b: &mut Vec<u8>, field| {
            let here = b.len();
            patch(b, field, here).expect("fixed window prelude");
        };
        b.extend_from_slice(&[0x48, 0x8b, 0x16, 0x48, 0x8b, 0x46, 8]); // rdx=start; rax=length
        if self.origin_field > 16 {
            // Low-level callers can pass distinct subregions for two use sites.
            // Share the window only if their complete descriptors agree.
            b.extend_from_slice(&[0x51, 0x53, 0xb9, 16, 0, 0, 0]);
            let next = b.len();
            b.extend_from_slice(&[0x48, 0x3b, 0x14, 0x0e]); // cmp rdx,[rsi+rcx]
            let different_base = relative(b, Some(NOT_EQUAL));
            b.extend_from_slice(&[0x48, 0x3b, 0x44, 0x0e, 8]); // cmp rax,[rsi+rcx+8]
            let different_length = relative(b, Some(NOT_EQUAL));
            b.extend_from_slice(&[0x48, 0x85, 0xc0]);
            let no_origin = relative(b, Some(0x89)); // flat descriptors have no second table
            b.extend_from_slice(&[0x48, 0x8b, 0x9e]);
            b.extend_from_slice(&self.origin_field.to_le_bytes());
            b.extend_from_slice(&[0x48, 0x3b, 0x9c, 0x0e]);
            b.extend_from_slice(&self.origin_field.to_le_bytes());
            let different_origin = relative(b, Some(NOT_EQUAL));
            bind(b, no_origin);
            b.extend_from_slice(&[0x83, 0xc1, 16, 0x81, 0xf9]);
            b.extend_from_slice(&self.origin_field.to_le_bytes());
            let again = relative(b, Some(BELOW));
            patch(b, again, next).expect("fixed descriptor loop");
            let equal = relative(b, None);
            for field in [different_base, different_length, different_origin] {
                bind(b, field);
            }
            b.extend_from_slice(&[0x31, 0xd2]); // disable the shared window
            bind(b, equal);
            b.extend_from_slice(&[0x5b, 0x59]);
        }
        b.extend_from_slice(&[0x48, 0x85, 0xd2]);
        let absent = relative(b, Some(EQUAL));
        b.extend_from_slice(&[0x48, 0x0f, 0xba, 0xf0, 63]); // btr rax,63: paged tag to carry
        let flat = relative(b, Some(0x83)); // jnc
        b.extend_from_slice(&[0x48, 0x83, 0xf8, self.width]);
        let short = relative(b, Some(BELOW)); // no table dereference for an empty view
        b.extend_from_slice(&[0x48, 0x89, 0x47, LIMIT, 0x51]); // save length and checkpoint
        b.extend_from_slice(&[0x48, 0x8b, 0x8e]); // rcx=region origin
        b.extend_from_slice(&self.origin_field.to_le_bytes());
        b.extend_from_slice(&[0x48, 0x89, 0xc8, 0x48, 0xc1, 0xe8, 12]);
        b.extend_from_slice(&[0x48, 0x8b, 0x14, 0xc2]); // rdx=table[origin / PAGE_SIZE]
        if self.writable {
            b.extend_from_slice(&[0xf6, 0xc2, 1]); // published pages cannot be written
            let private = relative(b, Some(NOT_EQUAL));
            b.extend_from_slice(&[0x48, 0xc7, 0x47, LIMIT, 0, 0, 0, 0]);
            bind(b, private);
        }
        b.extend_from_slice(&[0x48, 0x83, 0xe2, 0xfe, 0x81, 0xe1, 0xff, 0x0f, 0, 0]);
        b.extend_from_slice(&[0x48, 0x01, 0xca, 0xb8, 0, 0x10, 0, 0, 0x48, 0x29, 0xc8]);
        b.extend_from_slice(&[0x48, 0x3b, 0x47, LIMIT, 0x48, 0x0f, 0x47, 0x47, LIMIT, 0x59]);
        let check_length = b.len();
        b.extend_from_slice(&[0x48, 0x83, 0xe8, self.width]); // length-width
        let too_small = relative(b, Some(BELOW));
        b.extend_from_slice(&[0x48, 0xff, 0xc0]); // exclusive limit
        let ready = relative(b, None);
        for field in [absent, short, too_small] {
            bind(b, field);
        }
        // A flat view has no private-page tag. Its stores must reach the
        // resolver that reports each completed write to the live transaction.
        let flat_target = if self.writable { b.len() } else { check_length };
        patch(b, flat, flat_target).expect("fixed window prelude");
        b.extend_from_slice(&[0x31, 0xc0]);
        bind(b, ready);
        b.extend_from_slice(&[0x48, 0x89, 0x47, LIMIT, 0x48, 0x89, 0x57, BASE]);
    }
}

#[derive(Clone, Copy)]
pub(super) struct Miss {
    branch: usize,
    resume: usize,
    site: usize,
    op: MemoryOp,
}

pub(super) fn reload_base(bytes: &mut Vec<u8>) {
    bytes.extend_from_slice(&[0x48, 0x8b, 0x57, BASE]);
}

impl Emitter {
    pub(super) fn indexed(&mut self, op: MemoryOp, site: usize, offset: Gpr) {
        let (prefix, opcode, reg): (&[u8], &[u8], u8) = match op {
            MemoryOp::LoadByte(r) => (&[0x46], &[0x0f, 0xb6], r.0),
            MemoryOp::StoreByte(r) => (&[0x46], &[0x88], r.0),
            MemoryOp::Load(r) => (&[0x4e], &[0x8b], r.0),
            MemoryOp::Store(r) => (&[0x4e], &[0x89], r.0),
            MemoryOp::LoadScalar(x) => (&[0xf2, 0x42], &[0x0f, 0x10], x.0),
            MemoryOp::StoreScalar(x) => (&[0xf2, 0x42], &[0x0f, 0x11], x.0),
            MemoryOp::LoadVector(x) => (&[0xf3, 0x42], &[0x0f, 0x6f], x.0),
            MemoryOp::StoreVector(x) => (&[0xf3, 0x42], &[0x0f, 0x7f], x.0),
            _ => unreachable!("atomic access uses its checked alignment and page path"),
        };
        modrm(&mut self.bytes, &[0x4c, 0x3b, 0x40], offset.0, 7); // cmp offset,[rdi+limit]
        self.bytes.push(LIMIT);
        let branch = relative(&mut self.bytes, Some(0x83)); // jae ordinary access
        self.bytes.extend_from_slice(prefix);
        self.bytes.extend_from_slice(opcode);
        self.bytes
            .extend_from_slice(&[reg << 3 | 4, offset.0 << 3 | 2]); // [rdx+offset]
        self.misses.push(Miss {
            branch,
            resume: self.bytes.len(),
            site,
            op,
        });
    }

    pub(super) fn emit_misses(
        &mut self,
        proof: &VerifiedFragment,
    ) -> Result<Vec<(usize, usize, u32)>, (usize, TranslationError)> {
        let mut ranges = Vec::with_capacity(self.misses.len());
        for miss in core::mem::take(&mut self.misses) {
            let site = &proof.memory()[miss.site];
            let pc = site.pc as usize;
            let start = self.bytes.len();
            self.patch_here(miss.branch).map_err(|e| (pc, e))?;
            self.memory(miss.op, miss.site, site).map_err(|e| (pc, e))?;
            reload_base(&mut self.bytes);
            let field = relative(&mut self.bytes, None);
            patch(&mut self.bytes, field, miss.resume).map_err(|e| (pc, e))?;
            ranges.push((start, self.bytes.len(), site.pc));
        }
        Ok(ranges)
    }
}
