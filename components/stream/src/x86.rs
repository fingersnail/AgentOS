//! Copy opcode stencils, patch register fields and little-endian immediates,
//! then resolve intra-image rel32 branches. No host or object address is embedded.

use crate::{
    ir::*,
    native::{NativeImage, NativeStop},
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};
use iface_stream::pages::{ConstantPage, ConstantSite};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranslationError {
    BranchOutOfRange,
    ViewTableTooLarge,
}

const BELOW: u8 = 0x82;
const EQUAL: u8 = 0x84;
const NOT_EQUAL: u8 = 0x85;
const ABOVE: u8 = 0x87;

fn jcc(condition: Condition) -> u8 {
    match condition {
        Condition::Equal => EQUAL,
        Condition::NotEqual => NOT_EQUAL,
        Condition::Below => BELOW,
        Condition::AboveEqual => 0x83,
        Condition::Less => 0x8c,
        Condition::GreaterEqual => 0x8d,
    }
}

fn shift_group(op: WordOp) -> u8 {
    match op {
        WordOp::ShiftLeft => 4,
        WordOp::ShiftRight => 5,
        WordOp::ShiftArithmetic => 7,
        _ => unreachable!("shift opcode"),
    }
}

fn modrm(bytes: &mut Vec<u8>, template: &[u8], reg: u8, rm: u8) {
    bytes.extend_from_slice(template);
    // The fixed last byte supplies the addressing mode; fields are only frame indices.
    *bytes.last_mut().expect("nonempty stencil") |= (reg << 3) | rm;
}

fn relative(bytes: &mut Vec<u8>, condition: Option<u8>) -> usize {
    match condition {
        Some(cc) => bytes.extend_from_slice(&[0x0f, cc]),
        None => bytes.push(0xe9),
    }
    let field = bytes.len();
    bytes.extend_from_slice(&[0; 4]);
    field
}

fn patch(bytes: &mut [u8], field: usize, target: usize) -> Result<(), TranslationError> {
    let delta = target as i128 - (field + 4) as i128;
    let displacement = i32::try_from(delta).map_err(|_| TranslationError::BranchOutOfRange)?;
    bytes[field..field + 4].copy_from_slice(&displacement.to_le_bytes());
    Ok(())
}

// Eight GPRs use disp8. The first four XMM registers use disp8 and
// the last four use disp32. Only the direction and base register vary.
const FRAME_BYTES: usize = 8 * 4 + 4 * 5 + 4 * 8;

const fn frame_stencil(load: bool, base: u8) -> [u8; FRAME_BYTES] {
    let mut bytes = [0; FRAME_BYTES];
    let mut tail = bytes.as_mut_slice();
    let word_opcode = if load { 0x8b } else { 0x89 };
    let xmm_opcode = if load { 0x6f } else { 0x7f };
    let mut r = 0;
    while r < 8 {
        let (op, rest) = tail.split_at_mut(4);
        op.copy_from_slice(&[0x4c, word_opcode, 0x40 | (r << 3) | base, r * 8]);
        tail = rest;
        r += 1;
    }
    let mut x = 0;
    while x < 8 {
        let short = x < 4;
        let (op, rest) = tail.split_at_mut(if short { 5 } else { 8 });
        let mode = if short { 0x40 } else { 0x80 };
        op.first_chunk_mut::<4>().unwrap().copy_from_slice(&[0xf3, 0x0f, xmm_opcode, mode | (x << 3) | base]);
        // The remaining high displacement bytes were initialized to zero.
        op[4] = 64 + x * 16;
        tail = rest;
        x += 1;
    }
    bytes
}

const LOAD_RDI: [u8; FRAME_BYTES] = frame_stencil(true, 7);
const STORE_RDI: [u8; FRAME_BYTES] = frame_stencil(false, 7);
const STORE_RDX: [u8; FRAME_BYTES] = frame_stencil(false, 2);

#[derive(Clone, Copy)]
enum Target {
    Body(u32),
    Stop(NativeStop),
}

struct Emitter {
    direct: bool,
    profile: bool,
    report_writes: bool,
    bytes: Vec<u8>,
    body: Vec<usize>,
    fixups: Vec<(usize, Target)>,
    stops: BTreeMap<NativeStop, usize>,
    resumes: BTreeSet<u32>,
    address_entries: Vec<(u32, usize)>,
    constants: ConstantLayout,
    dynamic: Option<dynamic::Window>,
    misses: Vec<dynamic::Miss>,
}

#[derive(Clone, Copy)]
struct ConstantAccess {
    anchor_field: i32,
    displacement: u16,
    register: Option<u8>,
}

#[derive(Default)]
struct ConstantLayout {
    groups: Vec<ConstantPage>,
    accesses: Vec<Option<ConstantAccess>>,
    preloads: Vec<(i32, u8)>,
}

impl ConstantLayout {
    fn new(sites: &[MemorySite]) -> Result<Self, TranslationError> {
        let mut by_page = BTreeMap::new();
        let mut layout = Self::default();
        layout.accesses.resize(sites.len(), None);
        for (i, site) in sites.iter().enumerate() {
            if let Offset::Constant(offset) = site.offset {
                let size = iface_object::PAGE_SIZE as u64;
                let within = offset % size;
                let crossing =
                    (within + u64::from(site.width) > size).then_some((within, site.width));
                let group = by_page
                    .entry((site.name, offset / size, crossing))
                    .or_insert_with(|| {
                        layout.groups.push(ConstantPage(Vec::new()));
                        layout.groups.len() - 1
                    });
                layout.groups[*group].0.push(ConstantSite {
                    index: i,
                    displacement: (offset % size) as u16,
                    atomic: site.atomic,
                });
            }
        }
        for group in &layout.groups {
            let anchor = group.0[0].index;
            let field = i32::try_from(
                anchor
                    .checked_mul(16)
                    .ok_or(TranslationError::ViewTableTooLarge)?,
            )
            .map_err(|_| TranslationError::ViewTableTooLarge)?;
            let register = (group.0.len() > 1 && layout.preloads.len() < 6).then(|| {
                let xmm = 9 + layout.preloads.len() as u8;
                layout.preloads.push((field, xmm));
                xmm
            });
            for site in &group.0 {
                layout.accesses[site.index] = Some(ConstantAccess {
                    anchor_field: field,
                    displacement: site.displacement,
                    register,
                });
            }
        }
        Ok(layout)
    }
}

impl Emitter {
    fn branch(&mut self, condition: Option<u8>, target: Target) {
        let field = relative(&mut self.bytes, condition);
        if let Target::Stop(stop) = target {
            self.stops.entry(stop).or_insert(0);
        }
        self.fixups.push((field, target));
    }

    fn patch_here(&mut self, field: usize) -> Result<(), TranslationError> {
        let here = self.bytes.len();
        patch(&mut self.bytes, field, here)
    }

    fn word(&mut self, pc: u32, op: WordOp, dst: Gpr, src: Gpr) {
        let template: &[u8] = match op {
            WordOp::Move => &[0x4d, 0x89, 0xc0],
            WordOp::Add => &[0x4d, 0x01, 0xc0],
            WordOp::Sub => &[0x4d, 0x29, 0xc0],
            WordOp::And => &[0x4d, 0x21, 0xc0],
            WordOp::Or => &[0x4d, 0x09, 0xc0],
            WordOp::Xor => &[0x4d, 0x31, 0xc0],
            WordOp::Compare => &[0x4d, 0x39, 0xc0],
            WordOp::Test => &[0x4d, 0x85, 0xc0],
            WordOp::ShiftLeft | WordOp::ShiftRight | WordOp::ShiftArithmetic => {
                // Variable shifts use CL. RCX holds the checkpoint flag pointer.
                self.bytes.extend_from_slice(&[0x48, 0x89, 0xc8]);
                modrm(&mut self.bytes, &[0x4c, 0x89, 0xc0], src.0, 1);
                modrm(&mut self.bytes, &[0x49, 0xd3, 0xc0], shift_group(op), dst.0);
                self.bytes.extend_from_slice(&[0x48, 0x89, 0xc1]);
                return;
            }
            WordOp::Mul => {
                modrm(&mut self.bytes, &[0x4d, 0x0f, 0xaf, 0xc0], dst.0, src.0);
                return;
            }
            WordOp::Div => {
                self.resumes.insert(pc);
                modrm(&mut self.bytes, &[0x4d, 0x85, 0xc0], src.0, src.0); // test divisor
                self.branch(Some(EQUAL), Target::Stop(NativeStop::DivideByZero(pc)));
                modrm(&mut self.bytes, &[0x4c, 0x89, 0xc0], dst.0, 0); // rax = dividend
                self.bytes.extend_from_slice(&[0x31, 0xd2]); // rdx = 0
                modrm(&mut self.bytes, &[0x49, 0xf7, 0xc0], 6, src.0); // div r/m64
                modrm(&mut self.bytes, &[0x49, 0x89, 0xc0], 0, dst.0);
                return;
            }
        };
        modrm(&mut self.bytes, template, src.0, dst.0);
    }

    fn word_immediate(&mut self, pc: u32, op: WordOp, dst: Gpr, value: u64) {
        let signed = i32::try_from(value as i64);
        let (opcode, group) = match op {
            WordOp::ShiftLeft | WordOp::ShiftRight | WordOp::ShiftArithmetic => {
                modrm(&mut self.bytes, &[0x49, 0xc1, 0xc0], shift_group(op), dst.0);
                self.bytes.push((value & 63) as u8);
                return;
            }
            WordOp::Div => {
                if value == 0 {
                    self.resumes.insert(pc);
                    self.branch(None, Target::Stop(NativeStop::DivideByZero(pc)));
                } else {
                    self.bytes.extend_from_slice(&[0x51, 0x48, 0xb9]); // save RCX, load divisor
                    self.bytes.extend_from_slice(&value.to_le_bytes());
                    modrm(&mut self.bytes, &[0x4c, 0x89, 0xc0], dst.0, 0);
                    self.bytes.extend_from_slice(&[0x31, 0xd2, 0x48, 0xf7, 0xf1, 0x59]);
                    modrm(&mut self.bytes, &[0x49, 0x89, 0xc0], 0, dst.0);
                }
                return;
            }
            WordOp::Mul => {
                if let Ok(n) = signed {
                    modrm(&mut self.bytes, &[0x4d, 0x69, 0xc0], dst.0, dst.0);
                    self.bytes.extend_from_slice(&n.to_le_bytes());
                } else {
                    self.bytes.extend_from_slice(&[0x48, 0xb8]);
                    self.bytes.extend_from_slice(&value.to_le_bytes());
                    modrm(&mut self.bytes, &[0x4c, 0x0f, 0xaf, 0xc0], dst.0, 0);
                }
                return;
            }
            WordOp::Add => (0x01, 0), WordOp::Or => (0x09, 1),
            WordOp::And => (0x21, 4), WordOp::Sub => (0x29, 5),
            WordOp::Xor => (0x31, 6), WordOp::Compare => (0x39, 7),
            WordOp::Test => (0x85, 0),
            WordOp::Move => unreachable!("moves have their own immediate stencil"),
        };
        if let Ok(n) = signed {
            let immediate_opcode = if op == WordOp::Test { 0xf7 } else { 0x81 };
            modrm(&mut self.bytes, &[0x49, immediate_opcode, 0xc0], group, dst.0);
            self.bytes.extend_from_slice(&n.to_le_bytes());
        } else {
            self.bytes.extend_from_slice(&[0x48, 0xb8]);
            self.bytes.extend_from_slice(&value.to_le_bytes());
            modrm(&mut self.bytes, &[0x49, opcode, 0xc0], 0, dst.0);
        }
    }

    fn lea(&mut self, dst: Gpr, address: EffectiveAddress) {
        // SIB mode 10 uses a signed 32-bit displacement for every base.
        let (rex, index) = match address.index {
            Some((index, scale)) => (0x4f, ((scale.trailing_zeros() as u8) << 6) | index.0 << 3),
            None => (0x4d, 4 << 3),
        };
        modrm(&mut self.bytes, &[rex, 0x8d, 0x80], dst.0, 4);
        self.bytes.push(index | address.base.0);
        self.bytes.extend_from_slice(&address.displacement.to_le_bytes());
    }

    fn vector(&mut self, op: VectorOp, dst: Xmm, src: Xmm) {
        let template = match op {
            VectorOp::Move => [0xf3, 0x0f, 0x6f, 0xc0],
            VectorOp::AddScalar => [0xf2, 0x0f, 0x58, 0xc0],
            VectorOp::SubScalar => [0xf2, 0x0f, 0x5c, 0xc0],
            VectorOp::MulScalar => [0xf2, 0x0f, 0x59, 0xc0],
            VectorOp::DivScalar => [0xf2, 0x0f, 0x5e, 0xc0],
            VectorOp::AddLanes => [0x66, 0x0f, 0xd4, 0xc0],
            VectorOp::Xor => [0x66, 0x0f, 0xef, 0xc0],
        };
        modrm(&mut self.bytes, &template, dst.0, src.0);
    }

    fn view_field(&mut self, reg: u8, displacement: i32) {
        modrm(&mut self.bytes, &[0x48, 0x8b, 0x80], reg, 6); // mov reg,[rsi+disp32]
        self.bytes.extend_from_slice(&displacement.to_le_bytes());
    }

    fn memory_instruction(&mut self, op: MemoryOp) {
        self.memory_displaced(op, 0);
    }

    fn memory_displaced(&mut self, op: MemoryOp, displacement: u16) {
        let mut base = 0; // RAX normally holds the checked address.
        let (template, reg): (&[u8], u8) = match op {
            MemoryOp::LoadByte(r) => (&[0x44, 0x0f, 0xb6, 0], r.0), // movzx r32, byte [rax]
            MemoryOp::StoreByte(r) => (&[0x44, 0x88, 0], r.0),      // mov [rax], r8b..r11b
            MemoryOp::Load(r) => (&[0x4c, 0x8b, 0], r.0),
            MemoryOp::Store(r) => (&[0x4c, 0x89, 0], r.0),
            MemoryOp::LoadScalar(x) => (&[0xf2, 0x0f, 0x10, 0], x.0),
            MemoryOp::StoreScalar(x) => (&[0xf2, 0x0f, 0x11, 0], x.0),
            MemoryOp::LoadVector(x) => (&[0xf3, 0x0f, 0x6f, 0], x.0),
            MemoryOp::StoreVector(x) => (&[0xf3, 0x0f, 0x7f, 0], x.0),
            MemoryOp::AtomicAdd(r) => (&[0xf0, 0x4c, 0x0f, 0xc1, 0], r.0),
            MemoryOp::AtomicSwap(r) => (&[0x4c, 0x87, 0], r.0),
            MemoryOp::AtomicCompareExchange { expected, replacement } => {
                self.bytes.extend_from_slice(&[0x48, 0x89, 0xc2]); // RDX = checked address
                modrm(&mut self.bytes, &[0x4c, 0x89, 0xc0], expected.0, 0);
                base = 2;
                (&[0xf0, 0x4c, 0x0f, 0xb1, 0], replacement.0)
            }
        };
        match displacement {
            0 => modrm(&mut self.bytes, template, reg, base),
            1..=127 => {
                modrm(&mut self.bytes, template, reg, 0x40 | base);
                self.bytes.push(displacement as u8);
            }
            _ => {
                modrm(&mut self.bytes, template, reg, 0x80 | base);
                self.bytes
                    .extend_from_slice(&i32::from(displacement).to_le_bytes());
            }
        }
        if let MemoryOp::AtomicCompareExchange { expected, .. } = op {
            modrm(&mut self.bytes, &[0x49, 0x89, 0xc0], 0, expected.0);
        }
    }

    fn constant_memory(
        &mut self,
        op: MemoryOp,
        site: &MemorySite,
        access: ConstantAccess,
    ) -> Result<usize, TranslationError> {
        // Both constant tags are above any ordinary descriptor at this site.
        self.bytes.extend_from_slice(&[0x48, 0x83, 0xbe]); // cmp qword [rsi+disp32],-2
        self.bytes
            .extend_from_slice(&(access.anchor_field + 8).to_le_bytes());
        self.bytes.push(0xfe);
        let ordinary = relative(&mut self.bytes, Some(BELOW));
        if let Some(xmm) = access.register {
            modrm(
                &mut self.bytes,
                &[0x66, if xmm >= 8 { 0x4c } else { 0x48 }, 0x0f, 0x7e, 0xc0],
                xmm & 7,
                0,
            ); // movq rax,xmm
        } else {
            self.view_field(0, access.anchor_field);
        }
        if site.write {
            self.branch(Some(EQUAL), Target::Stop(NativeStop::PrivatePage(site.pc)));
        }
        self.memory_displaced(op, access.displacement);
        self.sample_end(usize::from(site.write), 5 + u8::from(site.write));
        let done = relative(&mut self.bytes, None);
        self.patch_here(ordinary)?;
        Ok(done)
    }

    fn page_address(&mut self, site: &MemorySite) {
        if site.write {
            self.bytes.extend_from_slice(&[0xa8, 1]); // test al, private bit
            self.branch(Some(EQUAL), Target::Stop(NativeStop::PrivatePage(site.pc)));
        }
        self.bytes.extend_from_slice(&[0x48, 0x83, 0xe0, 0xfe]); // and rax,-2
    }

    /// RDX holds the tagged view length. RDI still points at the register spill
    /// area, available as scratch until the common stop spills the live registers.
    fn paged_memory(
        &mut self,
        op: MemoryOp,
        site: &MemorySite,
        length_field: i32,
    ) -> Result<(), TranslationError> {
        if let Offset::Register(offset) = site.offset {
            self.bytes.extend_from_slice(&[0x48, 0x0f, 0xba, 0xf2, 63]); // btr rdx,63
            self.bytes
                .extend_from_slice(&[0x48, 0x83, 0xea, site.width]);
            self.branch(Some(BELOW), Target::Stop(NativeStop::Bounds(site.pc)));
            modrm(&mut self.bytes, &[0x49, 0x39, 0xc0], 2, offset.0);
            self.branch(Some(ABOVE), Target::Stop(NativeStop::Bounds(site.pc)));
        }
        self.view_field(0, length_field - 8);
        let origin_base = i32::try_from(self.constants.accesses.len() * 16)
            .map_err(|_| TranslationError::ViewTableTooLarge)?;
        self.view_field(
            2,
            origin_base
                .checked_add(length_field - 8)
                .ok_or(TranslationError::ViewTableTooLarge)?,
        );
        if let Offset::Register(offset) = site.offset {
            modrm(&mut self.bytes, &[0x4c, 0x01, 0xc0], offset.0, 2);
        }
        if op.atomic() {
            self.bytes.extend_from_slice(&[0xf6, 0xc2, 7]); // test dl,7
            self.branch(
                Some(NOT_EQUAL),
                Target::Stop(NativeStop::Unaligned(site.pc)),
            );
        }
        self.bytes
            .extend_from_slice(&[0x66, 0x4c, 0x0f, 0x6e, 0xc2]); // movq xmm8,rdx
        self.bytes.extend_from_slice(&[0x48, 0xc1, 0xea, 12]); // shr rdx,12
        self.bytes.extend_from_slice(&[0x48, 0x8b, 0x04, 0xd0]); // mov rax,[rax+rdx*8]
        self.page_address(site);
        self.bytes
            .extend_from_slice(&[0x66, 0x44, 0x0f, 0x7e, 0xc2, 0x81, 0xe2]); // movd edx,xmm8; and edx,4095
        self.bytes
            .extend_from_slice(&(iface_object::PAGE_SIZE as u32 - 1).to_le_bytes());
        self.bytes.extend_from_slice(&[0x48, 0x01, 0xd0]); // add rax,rdx
        // Count the opcodes emitted on the selected path, including branches.
        // REP counts once per instruction, independently of the span length.
        let dynamic = matches!(site.offset, Offset::Register(_));
        let row = usize::from(dynamic) * 2 + usize::from(site.write);
        let guard = if dynamic { 0 } else { 2 }; // rejected constant tag
        let prefix = guard + 3 // paged tag load, test, branch
            + 6 * u8::from(dynamic) // bounds checks and offset addition
            + 2 + 2 * u8::from(op.atomic()) // descriptor pair and alignment
            + 3 + 1 + 2 * u8::from(site.write) // table index and private bit
            + 3; // intra-page offset and address
        if site.width == 1 || op.atomic() {
            self.memory_instruction(op);
            self.sample_end(row, prefix + 2); // access and outer jump
            return Ok(());
        }
        self.bytes.extend_from_slice(&[0x81, 0xfa]); // cmp edx,last offset which fits
        self.bytes.extend_from_slice(
            &(iface_object::PAGE_SIZE as u32 - u32::from(site.width)).to_le_bytes(),
        );
        let split = relative(&mut self.bytes, Some(ABOVE));
        self.memory_instruction(op);
        self.sample_end(row, prefix + 5); // split check, access, two jumps
        let done = relative(&mut self.bytes, None);
        self.patch_here(split)?;
        self.split_access(op, site, length_field)?;
        self.sample_end(row, prefix + 30 + 2 * u8::from(site.write));
        self.patch_here(done)
    }

    /// RAX points at the first byte and EDX is its offset within that page.
    /// Check both pages before writing either. A scalar or vector spanning
    /// disjoint physical pages uses at most 16 bytes of frame scratch.
    fn split_access(
        &mut self,
        op: MemoryOp,
        site: &MemorySite,
        length_field: i32,
    ) -> Result<(), TranslationError> {
        self.bytes.extend_from_slice(&[0x48, 0x89, 0x47, 40, 0xb8]); // first address; mov eax,PAGE_SIZE
        self.bytes
            .extend_from_slice(&(iface_object::PAGE_SIZE as u32).to_le_bytes());
        self.bytes
            .extend_from_slice(&[0x29, 0xd0, 0x48, 0x89, 0x47, 48]); // first-page byte count
        self.view_field(0, length_field - 8);
        self.bytes
            .extend_from_slice(&[0x66, 0x4c, 0x0f, 0x7e, 0xc2, 0x48, 0xc1, 0xea, 12]);
        self.bytes.extend_from_slice(&[0x48, 0x8b, 0x44, 0xd0, 8]); // second page entry
        self.page_address(site);
        self.bytes.extend_from_slice(&[0x48, 0x89, 0x47, 56]); // second base
        if site.write {
            self.bytes.extend_from_slice(&[0x48, 0x8d, 0x47, 64]); // frame scratch
            self.memory_instruction(op);
        }
        // Copy exactly the two verified spans. REP carries the end of the
        // scratch span into the second copy. The checkpoint and view pointers
        // are live across the instruction, including when entered by a group.
        self.bytes.extend_from_slice(&[
            0x51, 0x56, 0x57, // push rcx, rsi, rdi
            0x48, 0x89, 0xfa, // mov rdx,rdi
            0x8b, 0x4a, 48, // mov ecx,[rdx+48]
        ]);
        if site.write {
            self.bytes
                .extend_from_slice(&[0x48, 0x8d, 0x72, 64, 0x48, 0x8b, 0x7a, 40]);
        } else {
            self.bytes
                .extend_from_slice(&[0x48, 0x8b, 0x72, 40, 0x48, 0x8d, 0x7a, 64]);
        }
        self.bytes.extend_from_slice(&[0xf3, 0xa4, 0xb9]); // rep movsb; mov ecx,width
        self.bytes
            .extend_from_slice(&u32::from(site.width).to_le_bytes());
        self.bytes.extend_from_slice(&[0x2b, 0x4a, 48]); // sub ecx,[rdx+48]
        self.bytes
            .extend_from_slice(&[0x48, 0x8b, if site.write { 0x7a } else { 0x72 }, 56]);
        self.bytes
            .extend_from_slice(&[0xf3, 0xa4, 0x5f, 0x5e, 0x59]); // copy; pop rdi,rsi,rcx
        if !site.write {
            self.bytes.extend_from_slice(&[0x48, 0x8d, 0x47, 64]);
            self.memory_instruction(op);
        }
        Ok(())
    }

    fn memory(
        &mut self,
        op: MemoryOp,
        site_index: usize,
        site: &MemorySite,
    ) -> Result<(), TranslationError> {
        let length_field = site_index
            .checked_mul(16)
            .and_then(|d| d.checked_add(8))
            .and_then(|d| i32::try_from(d).ok())
            .ok_or(TranslationError::ViewTableTooLarge)?;
        let pc = site.pc;
        if self.profile {
            if site_index == 0 {
                self.sample_start();
                self.sample_end(4, 0);
            }
            self.sample_start();
        }
        self.resumes.insert(pc);
        let constant_done = match self.constants.accesses.get(site_index).copied().flatten() {
            Some(access) => Some(self.constant_memory(op, site, access)?),
            None => None,
        };
        let paged_done = if self.report_writes {
            self.view_field(2, length_field);
            self.bytes.extend_from_slice(&[0x48, 0x85, 0xd2]); // test rdx,rdx
            let flat = relative(&mut self.bytes, Some(0x89)); // jns contiguous
            self.paged_memory(op, site, length_field)?;
            let done = relative(&mut self.bytes, None);
            self.patch_here(flat)?;
            Some(done)
        } else {
            None
        };
        if self.report_writes && op.exchanges_offset(site.offset) {
            self.branch(None, Target::Stop(NativeStop::WriteAddress(pc)));
            self.address_entries.push((pc, self.bytes.len()));
        }
        self.view_field(0, length_field - 8); // rax = pinned base
        self.bytes.extend_from_slice(&[0x48, 0x85, 0xc0]); // test rax,rax
        match site.offset {
            Offset::Constant(_) => {
                // A non-null entry is already the exact, proved subrange.
                let bound = relative(&mut self.bytes, Some(NOT_EQUAL));
                self.view_field(2, length_field);
                self.bytes.extend_from_slice(&[0x48, 0x85, 0xd2]); // null descriptor tag
                self.branch(Some(EQUAL), Target::Stop(NativeStop::OpenRegion(pc)));
                self.branch(None, Target::Stop(NativeStop::Bounds(pc)));
                self.patch_here(bound)?;
            }
            Offset::Register(offset) => {
                self.branch(Some(EQUAL), Target::Stop(NativeStop::OpenRegion(pc)));
                self.view_field(2, length_field);
                self.bytes
                    .extend_from_slice(&[0x48, 0x83, 0xea, site.width]); // sub rdx,width
                self.branch(Some(BELOW), Target::Stop(NativeStop::Bounds(pc))); // unsigned borrow
                modrm(&mut self.bytes, &[0x49, 0x39, 0xc0], 2, offset.0); // cmp offset,rdx
                self.branch(Some(ABOVE), Target::Stop(NativeStop::Bounds(pc)));
                modrm(&mut self.bytes, &[0x4c, 0x01, 0xc0], offset.0, 0); // add rax,offset
            }
        }
        if op.atomic() {
            self.bytes.extend_from_slice(&[0xa8, 7]); // test al,7 on the final address
            self.branch(Some(NOT_EQUAL), Target::Stop(NativeStop::Unaligned(pc)));
        }
        self.memory_instruction(op);
        if self.report_writes && site.write {
            // CMPXCHG writes only on success. An ordinary store counts even
            // when it leaves the bytes unchanged.
            let condition = matches!(op, MemoryOp::AtomicCompareExchange { .. }).then_some(EQUAL);
            self.resumes.insert(pc + 1);
            self.branch(condition, Target::Stop(NativeStop::Written(pc)));
        }
        if let Some(done) = paged_done {
            self.patch_here(done)?;
        }
        if let Some(done) = constant_done {
            self.patch_here(done)?;
        }
        Ok(())
    }

    fn jump(
        &mut self,
        target: u32,
        condition: Option<Condition>,
        checkpoint: bool,
    ) -> Result<(), TranslationError> {
        let cc = condition.map(jcc);
        if !checkpoint {
            self.branch(cc, Target::Body(target));
            return Ok(());
        }
        self.resumes.insert(target);
        // Consume the comparison before polling, and poll only the taken edge.
        let fallthrough = cc.map(|cc| relative(&mut self.bytes, Some(cc ^ 1)));
        if cfg!(all(target_os = "none", feature = "force-checkpoints")) {
            self.branch(None, Target::Stop(NativeStop::Yield(target)));
        } else {
            self.bytes.extend_from_slice(&[0x80, 0x39, 0]); // cmp byte ptr [rcx],0
            self.branch(Some(NOT_EQUAL), Target::Stop(NativeStop::Yield(target)));
            self.branch(None, Target::Body(target));
        }
        if let Some(field) = fallthrough {
            self.patch_here(field)?;
        }
        Ok(())
    }

    fn finish(mut self, f: &VerifiedFragment) -> Result<NativeImage, (usize, TranslationError)> {
        // Cold paths share one spill block. Each stopping location keeps its own payload.
        let body_end = self.bytes.len();
        let cold = self.emit_misses(f)?;
        let memory = !f.memory().is_empty();
        let mut spills = Vec::with_capacity(self.stops.len());
        for (stop, address) in &mut self.stops {
            *address = self.bytes.len();
            self.bytes.extend_from_slice(&[0x48, 0xb8]);
            self.bytes.extend_from_slice(&stop.encode().to_le_bytes());
            spills.push(relative(&mut self.bytes, None));
        }
        let spill = self.bytes.len();
        if self.direct {
            // Memory bodies need RSI for views. XMM15 holds the dispatcher
            // across memory instructions, including their split-page paths.
            if memory {
                self.bytes
                    .extend_from_slice(&[0x66, 0x4c, 0x0f, 0x7e, 0xfe]); // movq rsi,xmm15
            }
            self.bytes
                .extend_from_slice(&[0x48, 0x85, 0xf6, 0x74, 0x02, 0xff, 0x26]);
        }
        self.bytes.extend_from_slice(&STORE_RDI);
        self.bytes.push(0xc3);
        for field in spills {
            // The shared spill stub belongs to the entire image; report its entry.
            patch(&mut self.bytes, field, spill).map_err(|e| (0, e))?;
        }

        let mut entries = Vec::with_capacity(self.resumes.len());
        let mut group_entries = Vec::new();
        for pc in self.resumes {
            if self.direct && memory {
                group_entries.push((pc, self.bytes.len()));
                // Only the group adapter enters these stubs. Registers are
                // already live, and Dispatch owns checked views for each node.
                self.bytes
                    .extend_from_slice(&[0x66, 0x4c, 0x0f, 0x6e, 0xfe]); // movq xmm15,rsi
                if f.memory().iter().any(|site| site.write) {
                    self.bytes.extend_from_slice(&[0x48, 0x8b, 0x56, 48]); // mov rdx,[rsi+restart]
                    self.bytes.extend_from_slice(&STORE_RDX);
                }
                self.bytes.extend_from_slice(&[
                    0x48, 0x8b, 0x46, 24, // mov rax,[rsi+trace]
                    0x48, 0x8b, 0x40, 16, // mov rax,[rax+current]
                    0x48, 0x8b, 0x76, 40, // mov rsi,[rsi+views]
                    0x48, 0x8b, 0x34, 0xc6, // mov rsi,[rsi+rax*8]
                ]);
                preload_pages(&mut self.bytes, &self.constants.preloads);
                if let Some(window) = self.dynamic {
                    window.enter(&mut self.bytes);
                }
                let jump = relative(&mut self.bytes, None);
                patch(&mut self.bytes, jump, self.body[pc as usize])
                    .map_err(|e| (pc as usize, e))?;
            }
            if pc == 0 {
                entries.push((0, 0));
            } else {
                entries.push((pc, self.bytes.len()));
                entry_frame(
                    &mut self.bytes,
                    &self.constants.preloads,
                    self.direct.then_some(memory),
                    self.dynamic,
                );
                let field = relative(&mut self.bytes, None);
                patch(&mut self.bytes, field, self.body[pc as usize])
                    .map_err(|e| (pc as usize, e))?;
            }
        }
        for (pc, target) in self.address_entries {
            entries.push((crate::native::ADDRESS_ENTRY | pc, self.bytes.len()));
            entry_frame(
                &mut self.bytes,
                &self.constants.preloads,
                self.direct.then_some(memory),
                self.dynamic,
            );
            let field = relative(&mut self.bytes, None);
            patch(&mut self.bytes, field, target).map_err(|e| (pc as usize, e))?;
        }
        for (field, target) in self.fixups {
            let to = match target {
                Target::Body(pc) => self.body[pc as usize],
                Target::Stop(stop) => self.stops[&stop],
            };
            patch(&mut self.bytes, field, to)
                .map_err(|e| (self.body.partition_point(|start| *start <= field) - 1, e))?;
        }
        Ok(NativeImage {
            hash: f.hash(),
            bytes: self.bytes,
            entries,
            view_count: f.memory.len(),
            constant_pages: self.constants.groups.into(),
            linked: false,
            direct: self.direct,
            group_entries,
            link_exits: if self.report_writes && f.names().is_empty() {
                self.stops
                    .iter()
                    .filter_map(|(&stop, &offset)| {
                        let NativeStop::ExitAt(pc) = stop else {
                            return None;
                        };
                        let Op::Exit(number) = f.code[pc as usize].op else {
                            return None;
                        };
                        Some((number, offset, stop))
                    })
                    .collect()
            } else {
                Vec::new()
            },
            source: self.report_writes.then(|| {
                Arc::new(crate::native::SourceMap {
                    starts: self.body,
                    end: body_end,
                    cold,
                })
            }),
        })
    }
}

pub fn translate(f: &VerifiedFragment) -> Result<NativeImage, TranslationError> {
    assemble(f, ImageMode::Plain).map_err(|(_, error)| error)
}

fn translation_report(
    f: &VerifiedFragment,
    pc: usize,
    error: TranslationError,
) -> alloc::string::String {
    let (reason, repair) = match error {
        TranslationError::BranchOutOfRange => (
            "Machine code relative jump exceeds rel32 range",
            "Split the long jump into shorter fragments and connect them with exits.",
        ),
        TranslationError::ViewTableTooLarge => (
            "Memory access site exceeds the addressing range of the machine code view table",
            "Split fragments with a large number of memory access sites into shorter fragments.",
        ),
    };
    Diagnostic::new(f.code[pc].line, reason)
        .in_source(&f.text)
        .report(&f.text, repair)
}

#[cfg(test)]
#[test]
fn translation_limits_report_the_source_instruction_and_repair() {
    let f = crate::verify(".entry e\ne:\nmov r8,1\nmov r9,[data+0]\nret", &[]).unwrap();
    for error in [
        TranslationError::ViewTableTooLarge,
        TranslationError::BranchOutOfRange,
    ] {
        let message = translation_report(&f, 1, error);
        assert!(
            message.contains("line 4")
                && message.contains("mov r9,[data+0]")
                && message.contains("Split")
        );
    }
}

pub(crate) fn translate_tracked(
    f: &VerifiedFragment,
) -> Result<NativeImage, alloc::string::String> {
    assemble(f, ImageMode::Tracked).map_err(|(pc, e)| translation_report(f, pc, e))
}

pub(crate) fn translate_direct(f: &VerifiedFragment) -> Result<NativeImage, alloc::string::String> {
    assemble(f, ImageMode::Direct).map_err(|(pc, e)| translation_report(f, pc, e))
}

fn preload_pages(bytes: &mut Vec<u8>, preloads: &[(i32, u8)]) {
    for &(field, xmm) in preloads {
        bytes.push(0xf3);
        if xmm >= 8 {
            bytes.push(0x44);
        }
        modrm(bytes, &[0x0f, 0x7e, 0x80], xmm & 7, 6); // movq xmm,[rsi+field]
        bytes.extend_from_slice(&field.to_le_bytes());
    }
}

fn entry_frame(
    bytes: &mut Vec<u8>,
    preloads: &[(i32, u8)],
    group_memory: Option<bool>,
    dynamic: Option<dynamic::Window>,
) {
    bytes.extend_from_slice(&[0x48, 0x89, 0xd1]); // preserve the yield pointer in rcx
    bytes.extend_from_slice(&LOAD_RDI);
    preload_pages(bytes, preloads);
    match group_memory {
        Some(true) => bytes.extend_from_slice(&[0x66, 0x45, 0x0f, 0xef, 0xff]), // pxor xmm15,xmm15
        Some(false) => bytes.extend_from_slice(&[0x31, 0xf6]),                  // xor esi,esi
        None => {}
    }
    if let Some(window) = dynamic {
        window.enter(bytes);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ImageMode {
    Mixed,
    Plain,
    Tracked,
    Direct,
    #[cfg(feature = "memory-profile")]
    Profile,
}

fn assemble(f: &VerifiedFragment, mode: ImageMode) -> Result<NativeImage, (usize, TranslationError)> {
    let report_writes = mode != ImageMode::Plain;
    let direct = mode == ImageMode::Direct;
    #[cfg(feature = "memory-profile")]
    let profile = mode == ImageMode::Profile;
    #[cfg(not(feature = "memory-profile"))]
    let profile = false;
    if profile && f.memory().len() > i32::MAX as usize / 32 {
        return Err((0, TranslationError::ViewTableTooLarge));
    }
    if report_writes && f.code.len() > crate::native::ADDRESS_ENTRY as usize {
        return Err((0, TranslationError::BranchOutOfRange));
    }
    let mut emitter = Emitter {
        direct,
        profile,
        report_writes,
        bytes: Vec::new(),
        body: Vec::with_capacity(f.code.len()),
        fixups: Vec::new(),
        stops: BTreeMap::new(),
        resumes: BTreeSet::from([0]),
        address_entries: Vec::new(),
        dynamic: if report_writes && !profile && mode != ImageMode::Mixed { dynamic::Window::for_sites(f.memory()) } else { None },
        misses: Vec::new(),
        constants: if report_writes && mode != ImageMode::Mixed {
            ConstantLayout::new(f.memory()).map_err(|e| (0, e))?
        } else {
            ConstantLayout::default()
        },
    };
    entry_frame(
        &mut emitter.bytes,
        &emitter.constants.preloads,
        direct.then_some(!f.memory().is_empty()),
        emitter.dynamic,
    );
    let mut checkpoints = f.checkpoints.iter().copied().peekable();
    for (index, instruction) in f.code.iter().enumerate() {
        let pc = index as u32;
        emitter.body.push(emitter.bytes.len());
        match instruction.op {
            Op::Immediate(r, n) => {
                emitter.bytes.extend_from_slice(&[0x49, 0xb8 + r.0]);
                emitter.bytes.extend_from_slice(&n.to_le_bytes());
            }
            Op::Word(op, dst, src) => emitter.word(pc, op, dst, src),
            Op::WordImmediate(op, dst, value) => emitter.word_immediate(pc, op, dst, value),
            Op::Lea(dst, address) => emitter.lea(dst, address),
            Op::Vector(op, dst, src) => emitter.vector(op, dst, src),
            Op::Memory { site, .. } if mode == ImageMode::Mixed => emitter.mixed_site(site, pc).map_err(|e| (index,e))?,
            Op::Memory { op, site } if emitter.dynamic.is_some() => {
                let Offset::Register(offset) = f.memory[site].offset else { unreachable!() };
                emitter.resumes.insert(pc);
                emitter.indexed(op, site, offset);
            }
            Op::Memory { op, site } => emitter
                .memory(op, site, &f.memory[site])
                .map_err(|e| (index, e))?,
            Op::Jump { condition, target } => emitter
                .jump(target, condition, checkpoints.next_if_eq(&pc).is_some())
                .map_err(|e| (index, e))?,
            Op::Exit(n) => {
                let stop = if report_writes {
                    // A timer can park a native graph at this transfer before
                    // edge selection. Earlier instructions have already run.
                    emitter.resumes.insert(pc);
                    NativeStop::ExitAt(pc)
                } else {
                    NativeStop::Exit(n)
                };
                emitter.branch(None, Target::Stop(stop));
            }
            Op::CallEdge { .. } => emitter.branch(None, Target::Stop(NativeStop::CallEdge(pc))),
            Op::Return => {
                emitter.resumes.insert(pc);
                emitter.branch(None, Target::Stop(NativeStop::Return(pc)));
            }
            Op::Call { .. } => {
                emitter.resumes.extend([pc, pc + 1]); // retry missing binding / completed reply
                emitter.branch(None, Target::Stop(NativeStop::Interface(pc)));
            }
        }
        if emitter.dynamic.is_some() && matches!(instruction.op,
            Op::Word(WordOp::Div, ..) | Op::WordImmediate(WordOp::Div, ..)
        ) {
            dynamic::reload_base(&mut emitter.bytes);
        }
    }
    emitter.finish(f)
}

mod mixed;
pub use mixed::MixedImage;
mod links;
mod dynamic;
mod profile;
pub(crate) use links::link_images;
#[cfg(feature = "memory-profile")]
pub use profile::MemoryProbeImage;
