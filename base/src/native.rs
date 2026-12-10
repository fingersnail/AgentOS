//! W^X storage, region pins, checkpoint interrupts and scoped fault recovery.
use crate::{frames::PAGE, memory::Pages, sync::IrqSpinLock, traps::TrapFrame};
use alloc::{sync::Arc, vec::Vec};
use core::{
    arch::{asm, global_asm},
    sync::atomic::{AtomicU8, AtomicU64, Ordering},
};
use iface_platform::Locked;

global_asm!(include_str!("native.S"), options(att_syntax));

use iface_stream::pages::{NativeView as RawView, PagedInvocation};
pub use iface_stream::{ExecuteError, FaultKind, HardwareFault, View};

/// Count same-CPU allocations from argument preparation until the builtin returns or suspends.
#[inline]
pub fn measure_builtin<R>(call: impl FnOnce() -> R) -> R {
    #[cfg(feature = "workload-trace")]
    if crate::timing::active()
        && let Some((cpu, before)) = crate::heap_traffic::local_allocations()
    {
        let answer = call();
        if let Some((after_cpu, after)) = crate::heap_traffic::local_allocations()
            && after_cpu == cpu
        {
            crate::timing::mark(
                crate::timing::tracepoint::stream::BUILTIN_ALLOCATIONS,
                after.wrapping_sub(before),
                1,
            );
        }
        return answer;
    }
    call()
}

pub use iface_stream::RegisterFrame;

pub struct WritableCode {
    pages: Pages,
    size: usize,
}

impl WritableCode {
    pub fn allocate(size: usize) -> Result<Self, ExecuteError> {
        if size == 0 {
            return Err(ExecuteError::Empty);
        }
        let pages = Pages::for_code(size.div_ceil(PAGE)).ok_or(ExecuteError::Exhausted)?;
        Ok(Self { pages, size })
    }
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.pages.as_mut_slice()[..self.size]
    }
    pub fn seal(self) -> Executable {
        let before = crate::timing::active().then(crate::smp::broadcasts);
        self.pages.set_executable(true);
        if let Some(before) = before {
            // Each shootdown of the shared direct map is one broadcast round.
            let rounds = crate::smp::broadcasts().wrapping_sub(before);
            crate::timing::mark(crate::timing::tracepoint::mm::CODE_PUBLISH_NMIS, rounds as u64, self.size as u64);
        }
        Executable {
            base: self.pages.address(),
            pages: Arc::new(SealedPages(self.pages)),
            size: self.size,
        }
    }
}

struct SealedPages(Pages);

pub struct Executable {
    pages: Arc<SealedPages>,
    base: usize,
    size: usize,
}

#[derive(Clone, Copy)]
pub struct ImageRange {
    base: usize,
    end: usize,
}

impl Drop for SealedPages {
    fn drop(&mut self) {
        self.0.set_executable(false);
    }
}

unsafe extern "C" {
    fn base_enter_native(
        entry: usize,
        frame: *mut RegisterFrame,
        views: *const RawView,
        checkpoint: *const u8,
        landing: *mut usize,
    ) -> u64;
    fn base_native_landing();
}

struct Active {
    base: usize,
    end: usize,
    ranges: usize,
    range_count: usize,
    frame: usize,
    landing: usize,
    fault: Option<HardwareFault>,
}

enum ActiveExecution {
    Native(Active),
    Interpreted,
}

// A checkpoint request belongs to the execution currently registered on this CPU.
static ACTIVE: [IrqSpinLock<Option<ActiveExecution>>; crate::smp::MAX_CPUS] =
    [const { crate::sync::irq_lock!(None, recover) }; crate::smp::MAX_CPUS];
static CHECKPOINT: [AtomicU8; crate::smp::MAX_CPUS] =
    [const { AtomicU8::new(0) }; crate::smp::MAX_CPUS];

pub(crate) fn request_checkpoint() -> bool {
    ACTIVE[crate::smp::current() as usize].with(|slot| {
        if slot.is_some() {
            CHECKPOINT[crate::smp::current() as usize].store(1, Ordering::Release);
            true
        } else {
            false
        }
    })
}

/// Run a synchronous instruction loop with the same scheduling requests as
/// translated code. The callback runs on this CPU and must not block. Only
/// native registrations have a hardware fault landing.
pub fn with_interpreter_checkpoint<R>(run: impl FnOnce(&AtomicU8) -> R) -> Result<R, ExecuteError> {
    let irq = crate::sync::IrqGuard::new();
    if !irq.was_enabled() {
        return Err(ExecuteError::Busy);
    }
    let cpu = crate::smp::current() as usize;
    ACTIVE[cpu].with(|slot| {
        if slot.is_some() {
            return Err(ExecuteError::Busy);
        }
        CHECKPOINT[cpu].store(0, Ordering::Release);
        *slot = Some(ActiveExecution::Interpreted);
        Ok(())
    })?;
    drop(irq);
    let result = run(&CHECKPOINT[cpu]);
    let expired = ACTIVE[cpu].with(|slot| {
        debug_assert!(matches!(slot, Some(ActiveExecution::Interpreted)));
        *slot = None;
        CHECKPOINT[cpu].swap(0, Ordering::AcqRel) != 0
    });
    if expired {
        crate::carriers::yield_now();
    }
    Ok(result)
}

pub(crate) fn recover(trap: &mut TrapFrame, address: usize) -> bool {
    let kind = match trap.vector {
        0 => FaultKind::Divide,
        6 => FaultKind::InvalidInstruction,
        14 => FaultKind::Page,
        _ => return false,
    };
    ACTIVE[crate::smp::current() as usize].with(|slot| {
        let Some(ActiveExecution::Native(active)) = slot else {
            return false;
        };
        let pc = trap.rip as usize;
        let base = if (active.base..active.end).contains(&pc) {
            active.base
        } else {
            // The synchronous invocation borrows this slice and pins all of
            // its executable images until ACTIVE is cleared on this CPU.
            let ranges = unsafe {
                core::slice::from_raw_parts(active.ranges as *const ImageRange, active.range_count)
            };
            let Some(range) = ranges.iter().find(|r| (r.base..r.end).contains(&pc)) else {
                return false;
            };
            range.base
        };
        unsafe {
            let frame = &mut *(active.frame as *mut RegisterFrame);
            for (word, saved) in frame.words.iter_mut().zip(trap.gp[..8].iter().rev()) {
                *word = *saved;
            }
            let fxsave = ((trap as *const TrapFrame).addr() & !15) - 512;
            core::ptr::copy_nonoverlapping(
                (fxsave + 160) as *const u8,
                frame.vectors.as_mut_ptr().cast(),
                core::mem::size_of_val(&frame.vectors),
            );
            // The trampoline stored this pointer before entering the RX range.
            trap.rsp = *(active.landing as *const usize) as u64;
        }
        active.fault = Some(HardwareFault {
            kind,
            offset: pc - base,
            error_code: trap.error,
            address: (kind == FaultKind::Page).then_some(address),
        });
        trap.rip = base_native_landing as *const () as u64;
        trap.gp[14] = 0;
        true
    })
}

impl Executable {
    /// A fragment owns only its own entry and fault range. Its siblings keep
    /// the entire sealed allocation RX until the last handle drops.
    pub fn slice(&self, range: core::ops::Range<usize>) -> Option<Self> {
        if range.is_empty() || range.end > self.size {
            return None;
        }
        Some(Self {
            pages: self.pages.clone(),
            base: self.base + range.start,
            size: range.len(),
        })
    }

    pub fn range(&self) -> ImageRange {
        let base = self.base;
        ImageRange {
            base,
            end: base + self.size,
        }
    }

    pub fn address_at(&self, offset: usize) -> Option<usize> {
        (offset < self.size).then(|| self.base + offset)
    }

    /// Enter a group of published fragments with live ISA registers.
    ///
    /// # Safety
    /// The adapter must pin all ranges and validate every body and continuation
    /// in the dispatch table. The dispatcher must bound its trace and call
    /// stack and check the generations and checkpoint before each transfer. All
    /// view and page tables referenced by group entry stubs must stay pinned.
    pub unsafe fn enter_verified_group(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        dispatch: *mut (),
        ranges: &[ImageRange],
    ) -> Result<u64, ExecuteError> {
        unsafe { self.enter_ranges(offset, frame, dispatch.cast(), ranges) }
    }
    /// Enter an image admitted by the trusted translator/assembly adapter.
    ///
    /// # Safety
    /// The image must consist entirely of verified templates. The offset must
    /// be a published entry stub, the views must correspond to this image's
    /// access sites, and every unchecked constant access must fit its bound
    /// view. Templates must follow the native frame ABI, preserve the SysV
    /// callee-saved registers and stack, and check every taken back edge.
    pub unsafe fn enter_verified(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        buffers: &mut [&mut [u8]],
        views: &[View],
    ) -> Result<u64, ExecuteError> {
        // Derive one base pointer per exclusive slice. Several site views
        // can then refer to the same bytes without creating fresh &mut aliases.
        let mut backing = Vec::new();
        backing
            .try_reserve_exact(buffers.len())
            .map_err(|_| ExecuteError::Exhausted)?;
        backing.extend(buffers.iter_mut().map(|b| (b.as_mut_ptr().cast_const(), b.len())));
        unsafe { self.enter_flat(offset, frame, views, |i| backing.get(i).copied()) }
    }

    /// # Safety
    /// The image and entry must satisfy `enter_verified`. Every memory site
    /// must use an aligned, locked word operation, including exchange, which
    /// has implicit locking on x86. No byte or SIMD access may reach a buffer.
    pub unsafe fn enter_verified_atomic_words(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        buffers: &[&[AtomicU64]],
        views: &[View],
    ) -> Result<u64, ExecuteError> {
        unsafe {
            self.enter_flat(offset, frame, views, |i| {
                buffers.get(i).map(|words| {
                    (words.as_ptr().cast::<u8>(), core::mem::size_of_val(*words))
                })
            })
        }
    }

    /// Enter a verified mixed image. Shared operands and private pages remain
    /// distinct in the scoped context. The CPU registration is the same as for
    /// the other native entries; no descriptors are allocated here.
    ///
    /// # Safety
    /// The entry stub and the context must belong to the same verified site
    /// table. Each fixed leaf checks its view, checks shared word alignment for
    /// RMW, and writes ordinary data only into the current holder's private pages.
    pub unsafe fn enter_verified_mixed<T>(
        &self, offset: usize, frame: &mut RegisterFrame, context: &mut T,
    ) -> Result<u64, ExecuteError> {
        unsafe { self.enter_ranges(offset, frame, core::ptr::from_mut(context).cast(), &[]) }
    }

    unsafe fn enter_flat(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        views: &[View],
        backing: impl Fn(usize) -> Option<(*const u8, usize)>,
    ) -> Result<u64, ExecuteError> {
        let mut pins = Vec::new();
        pins.try_reserve_exact(views.len()).map_err(|_| ExecuteError::Exhausted)?;
        for &view in views {
            let (start, length) = match view {
                View::Open => (0, 0),
                View::Bounds => (0, 1),
                View::Region {
                    buffer,
                    offset,
                    length,
                } => {
                    let (base, available) = backing(buffer).ok_or(ExecuteError::InvalidView)?;
                    let end = offset
                        .checked_add(length)
                        .ok_or(ExecuteError::InvalidView)?;
                    if end > available {
                        return Err(ExecuteError::InvalidView);
                    }
                    (base.wrapping_add(offset).expose_provenance(), length)
                }
            };
            pins.push(RawView { start, length });
        }
        unsafe { self.enter_prepared(offset, frame, &pins) }
    }

    /// # Safety
    /// The published image must implement the tagged page descriptor ABI, with
    /// checked access widths and a first-write stop before touching shared pages.
    pub unsafe fn enter_verified_pages(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        pages: &mut PagedInvocation<'_>,
    ) -> Result<u64, ExecuteError> {
        unsafe { self.enter_prepared(offset, frame, pages.descriptors()) }
    }

    /// # Safety
    /// The verified diagnostic entry follows the paged ABI and only writes
    /// bounded MemoryProfile fields through the additional descriptor.
    #[cfg(feature = "diagnostics")]
    pub unsafe fn enter_profiled_pages(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        pages: &mut PagedInvocation<'_>,
        profile: &mut iface_stream::pages::MemoryProfile,
    ) -> Result<u64, ExecuteError> {
        let pinned = pages.descriptors();
        let mut descriptors = Vec::new();
        descriptors
            .try_reserve_exact(pinned.len() + 1)
            .map_err(|_| ExecuteError::Exhausted)?;
        descriptors.extend_from_slice(pinned);
        descriptors.push(RawView {
            start: core::ptr::from_mut(profile).expose_provenance(),
            length: core::mem::size_of_val(profile),
        });
        unsafe { self.enter_prepared(offset, frame, &descriptors) }
    }

    /// Enter a linked image containing only view-free verified fragments.
    ///
    /// # Safety
    /// The image must check both generations and the checkpoint before each
    /// transfer, bound every trace write and jump only to verified body starts.
    pub unsafe fn enter_verified_links(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        guards: [&iface_stream::BoundaryRevision; 2],
        trace: &mut iface_stream::LinkTrace,
    ) -> Result<u64, ExecuteError> {
        trace.count = 0;
        let descriptor = |revision: &iface_stream::BoundaryRevision| {
            let (address, expected) = revision.native_operand();
            RawView { start: address.expose_provenance(), length: expected as usize }
        };
        let descriptors = [
            descriptor(guards[0]),
            descriptor(guards[1]),
            RawView {
                start: core::ptr::from_mut(trace).expose_provenance(),
                length: iface_stream::LINK_LIMIT,
            },
        ];
        unsafe { self.enter_prepared(offset, frame, &descriptors) }
    }

    unsafe fn enter_prepared(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        pins: &[RawView],
    ) -> Result<u64, ExecuteError> {
        unsafe { self.enter_ranges(offset, frame, pins.as_ptr(), &[]) }
    }

    unsafe fn enter_ranges(
        &self,
        offset: usize,
        frame: &mut RegisterFrame,
        descriptors: *const RawView,
        ranges: &[ImageRange],
    ) -> Result<u64, ExecuteError> {
        if offset >= self.size {
            return Err(ExecuteError::InvalidEntry);
        }
        let flags: usize;
        unsafe {
            asm!("pushfq", "pop {}", out(reg) flags);
        }
        if flags & (1 << 9) == 0 {
            return Err(ExecuteError::Busy);
        }
        let base = self.base;
        let mut landing = 0usize;
        let frame_ptr = core::ptr::from_mut(frame);
        ACTIVE[crate::smp::current() as usize].with(|slot| {
            if slot.is_some() {
                return Err(ExecuteError::Busy);
            }
            CHECKPOINT[crate::smp::current() as usize].store(0, Ordering::Release);
            *slot = Some(ActiveExecution::Native(Active {
                base,
                end: base + self.size,
                ranges: ranges.as_ptr().expose_provenance(),
                range_count: ranges.len(),
                frame: frame_ptr.expose_provenance(),
                landing: (&raw mut landing).expose_provenance(),
                fault: None,
            }));
            Ok(())
        })?;
        let word = unsafe {
            base_enter_native(
                base + offset,
                frame_ptr,
                descriptors,
                CHECKPOINT[crate::smp::current() as usize].as_ptr(),
                &raw mut landing,
            )
        };
        let (fault, expired) = ACTIVE[crate::smp::current() as usize].with(|slot| {
            let Some(ActiveExecution::Native(active)) = slot.take() else { unreachable!() };
            (
                active.fault,
                CHECKPOINT[crate::smp::current() as usize].swap(0, Ordering::AcqRel) != 0,
            )
        });
        if expired {
            crate::carriers::yield_now();
        }
        match fault {
            Some(f) => Err(ExecuteError::Fault(f)),
            None => Ok(word),
        }
    }
}
