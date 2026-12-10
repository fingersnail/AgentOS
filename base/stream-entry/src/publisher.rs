extern crate alloc;

use agent_base::native::{Executable, RegisterFrame, WritableCode};
use alloc::{sync::Arc, vec::Vec};
use iface_stream::{ExecuteError, NativeExecutor, NativePublisher, View};
use stream::{NativeFrame, NativeImage, NativeStop, Offset, VerifiedFragment};

pub struct KernelPublisher;

pub struct Published {
    pub(crate) code: Executable,
    pub(crate) image: Arc<NativeImage>,
    constant_widths: Vec<Option<usize>>,
    atomic_words_only: bool,
    mixed: Option<(usize, stream::MixedImage)>,
    #[cfg(feature = "diagnostics")]
    probe: Option<stream::MemoryProbeImage>,
}

impl NativePublisher for KernelPublisher {
    type Image = Arc<NativeImage>;
    type Proof = VerifiedFragment;
    type Program = Published;

    fn publish(&self, image: Self::Image, proof: &Self::Proof) -> Result<Published, ExecuteError> {
        let staged = Staged::new(image, proof)?;
        let mut writable = WritableCode::allocate(staged.size)?;
        staged.copy_into(writable.bytes_mut());
        Ok(staged.finish(writable.seal()))
    }
}

struct Staged {
    image: Arc<NativeImage>,
    size: usize,
    constant_widths: Vec<Option<usize>>,
    atomic_words_only: bool,
    mixed: Option<(usize, stream::MixedImage)>,
    #[cfg(feature = "diagnostics")]
    probe: Option<stream::MemoryProbeImage>,
}

impl Staged {
    fn new(image: Arc<NativeImage>, proof: &VerifiedFragment) -> Result<Self, ExecuteError> {
        if image.hash() != proof.hash() || image.view_count() != proof.memory().len() {
            return Err(ExecuteError::MismatchedImage);
        }
        let mut constant_widths = Vec::new();
        constant_widths
            .try_reserve_exact(image.view_count())
            .map_err(|_| ExecuteError::Exhausted)?;
        for site in proof.memory() {
            let width = match site.offset {
                Offset::Constant(_) => Some(usize::from(site.width)),
                Offset::Register(_) => None,
            };
            constant_widths.push(width);
        }
        let size = image.bytes().len();
        #[cfg(feature = "diagnostics")]
        let probe = (image.supports_pages() && image.view_count() != 0)
            .then(|| stream::MemoryProbeImage::new(proof))
            .transpose()
            .map_err(|_| ExecuteError::Exhausted)?;
        #[cfg(feature = "diagnostics")]
        let size = size
            .checked_add(probe.as_ref().map_or(0, |p| p.bytes().len()))
            .ok_or(ExecuteError::Exhausted)?;
        let mixed = stream::MixedImage::new(proof).map_err(|_| ExecuteError::Exhausted)?
            .map(|mixed| (size, mixed));
        let size = size.checked_add(mixed.as_ref().map_or(0, |(_, m)| m.bytes().len()))
            .ok_or(ExecuteError::Exhausted)?;
        Ok(Self {
            image,
            size,
            constant_widths,
            mixed,
            atomic_words_only: proof.memory().iter().all(|site| site.atomic && site.width == 8),
            #[cfg(feature = "diagnostics")]
            probe,
        })
    }

    fn copy_into(&self, bytes: &mut [u8]) {
        let size = self.image.bytes().len();
        bytes[..size].copy_from_slice(self.image.bytes());
        #[cfg(feature = "diagnostics")]
        if let Some(probe) = &self.probe {
            bytes[size..size+probe.bytes().len()].copy_from_slice(probe.bytes());
        }
        if let Some((base, mixed)) = &self.mixed {
            bytes[*base..self.size].copy_from_slice(mixed.bytes());
        }
    }

    fn finish(self, code: Executable) -> Published {
        Published {
            code,
            image: self.image,
            constant_widths: self.constant_widths,
            atomic_words_only: self.atomic_words_only,
            mixed: self.mixed,
            #[cfg(feature = "diagnostics")]
            probe: self.probe,
        }
    }
}

impl KernelPublisher {
    /// Verify and copy all fragments before flipping any code permissions.
    pub(crate) fn batch(
        images: &[(Arc<NativeImage>, &VerifiedFragment)],
        mut observer: stream::direct::PublicationObserver<'_>,
    ) -> Result<Vec<Published>, ExecuteError> {
        if images.is_empty() {
            return Ok(Vec::new());
        }
        let mut total = 0usize;
        let mut staged = Vec::with_capacity(images.len());
        for (image, proof) in images {
            let part = Staged::new(image.clone(), proof)?;
            // Keep entry alignment independent of the preceding translation.
            let start = total
                .checked_next_multiple_of(16)
                .ok_or(ExecuteError::Exhausted)?;
            total = start
                .checked_add(part.size)
                .ok_or(ExecuteError::Exhausted)?;
            staged.push((start..total, part));
        }
        use stream::direct::PublicationStage;
        let mut mark = |stage| {
            if let Some(record) = observer.as_mut() {
                record(stage);
            }
        };
        mark(PublicationStage::Allocating);
        let mut writable = WritableCode::allocate(total)?;
        mark(PublicationStage::Writable);
        for (range, part) in &staged {
            part.copy_into(&mut writable.bytes_mut()[range.clone()]);
        }
        mark(PublicationStage::Copied);
        let slab = writable.seal();
        mark(PublicationStage::Sealed);
        if agent_base::timing::active() {
            agent_base::timing::mark(
                agent_base::timing::tracepoint::stream::CODE_BATCH_FRAGMENTS,
                images.len() as u64,
                total as u64,
            );
        }
        staged
            .into_iter()
            .map(|(range, part)| {
                Ok(part.finish(slab.slice(range).ok_or(ExecuteError::InvalidEntry)?))
            })
            .collect()
    }
}

impl NativeExecutor for Published {
    type Frame = NativeFrame;
    type Stop = NativeStop;

    fn enter(
        &self,
        pc: u32,
        frame: &mut NativeFrame,
        buffers: &mut [&mut [u8]],
        views: &[View],
    ) -> Result<NativeStop, ExecuteError> {
        let offset = self.checked_entry(pc, views)?;
        let mut cpu_frame = RegisterFrame {
            words: frame.words,
            vectors: frame.vectors,
        };
        // The private NativeImage admits only the verified translator's code
        // and entry stubs. Constant sites above have their exact access width.
        // Dynamic sites check offsets in the template. Layer zero pins and
        // range-checks every backing slice before making pointers visible.
        let result = unsafe {
            self.code
                .enter_verified(offset, &mut cpu_frame, buffers, views)
        };
        frame.words = cpu_frame.words;
        frame.vectors = cpu_frame.vectors;
        NativeStop::decode(result?).ok_or(ExecuteError::InvalidStop)
    }
    fn mixed_image_bytes(&self) -> usize {
        self.mixed.as_ref().map_or(0, |(_, m)| m.bytes().len())
    }

    fn supports_mixed(&self) -> bool { self.mixed.is_some() }

    fn enter_mixed(&self, pc: u32, frame: &mut NativeFrame, access: &mut iface_stream::mixed::MixedAccess<'_, '_>) -> Result<NativeStop, ExecuteError> {
        let (base, mixed) = self.mixed.as_ref().ok_or(ExecuteError::InvalidView)?;
        let entry = mixed.entry_offset(pc).ok_or(ExecuteError::InvalidEntry)?;
        let mut context = mixed.entry(access)?;
        // Both the stubs and their immutable leaf table were produced from this proof.
        let stop = unsafe { self.code.enter_verified_mixed(base + entry, frame, &mut context) }
            .map_err(|err| match err {
                ExecuteError::Fault(mut f) => {
                    f.offset = f.offset.checked_sub(*base)
                        .and_then(|offset| mixed.primary_offset(offset, &self.image))
                        .unwrap_or(usize::MAX);
                    ExecuteError::Fault(f)
                }
                other => other,
            })?;
        NativeStop::decode(stop).ok_or(ExecuteError::InvalidStop)
    }

    fn supports_atomic_words(&self) -> bool {
        self.atomic_words_only
    }

    fn enter_atomic_words(
        &self,
        pc: u32,
        frame: &mut NativeFrame,
        buffers: &[&[core::sync::atomic::AtomicU64]],
        views: &[View],
    ) -> Result<NativeStop, ExecuteError> {
        if !self.atomic_words_only {
            return Err(ExecuteError::InvalidView);
        }
        let offset = self.checked_entry(pc, views)?;
        // The proof covers every memory site, including paths reached after
        // resumption. Each atomic template checks the final address alignment.
        let stop = unsafe { self.code.enter_verified_atomic_words(offset, frame, buffers, views) }?;
        NativeStop::decode(stop).ok_or(ExecuteError::InvalidStop)
    }

    fn supports_links(&self) -> bool {
        self.image.view_count() == 0
    }

    fn enter_linked(
        &self,
        entry: u32,
        frame: &mut NativeFrame,
        guards: [&iface_stream::BoundaryRevision; 2],
        trace: &mut iface_stream::LinkTrace,
    ) -> Result<NativeStop, ExecuteError> {
        if !self.image.is_linked() || self.image.view_count() != 0 {
            return Err(ExecuteError::InvalidView);
        }
        let offset = self
            .image
            .entry_offset(entry)
            .ok_or(ExecuteError::InvalidEntry)?;
        let mut cpu = RegisterFrame {
            words: frame.words,
            vectors: frame.vectors,
        };
        // Only the trusted translator constructs linked images and their entry table.
        let result = unsafe {
            self.code
                .enter_verified_links(offset, &mut cpu, guards, trace)
        };
        frame.words = cpu.words;
        frame.vectors = cpu.vectors;
        NativeStop::decode(result?).ok_or(ExecuteError::InvalidStop)
    }

    fn supports_pages(&self) -> bool {
        self.image.supports_pages()
    }

    fn enter_pages(
        &self,
        pc: u32,
        frame: &mut NativeFrame,
        pages: &mut iface_stream::pages::PagedInvocation<'_>,
    ) -> Result<NativeStop, ExecuteError> {
        if !self.supports_pages() {
            return Err(ExecuteError::InvalidView);
        }
        let offset = self.checked_entry(pc, pages.views())?;
        pages.bind_constants(self.image.constant_pages());
        let mut cpu_frame = RegisterFrame {
            words: frame.words,
            vectors: frame.vectors,
        };
        // Both images check bounds and page ownership before the first store.
        let ordinary =
            |frame: &mut RegisterFrame, pages: &mut iface_stream::pages::PagedInvocation<'_>| unsafe {
                self.code.enter_verified_pages(offset, frame, pages)
            };
        #[cfg(feature = "diagnostics")]
        let result = match &self.probe {
            Some(p) if agent_base::timing::active() => self.sample(p, pc, &mut cpu_frame, pages),
            _ => ordinary(&mut cpu_frame, pages),
        };
        #[cfg(not(feature = "diagnostics"))]
        let result = ordinary(&mut cpu_frame, pages);
        frame.words = cpu_frame.words;
        frame.vectors = cpu_frame.vectors;
        NativeStop::decode(result?).ok_or(ExecuteError::InvalidStop)
    }
}

impl Published {
    #[cfg(feature = "diagnostics")]
    fn sample(
        &self,
        probe: &stream::MemoryProbeImage,
        pc: u32,
        frame: &mut RegisterFrame,
        pages: &mut iface_stream::pages::PagedInvocation<'_>,
    ) -> Result<u64, ExecuteError> {
        use agent_base::timing::mark;
        let base = self.image.bytes().len();
        let offset = probe.entry_offset(pc).ok_or(ExecuteError::InvalidEntry)?;
        let mut profile = iface_stream::pages::MemoryProfile::default();
        // The secondary image receives the additional profile descriptor only
        // through this adapter. Fault recovery still refers to the source PC.
        let result = unsafe {
            self.code
                .enter_profiled_pages(base + offset, frame, pages, &mut profile)
        };
        let hz = agent_base::apic::timer_rates_hz().0;
        for (i, [ticks, instructions, count]) in profile.rows.into_iter().enumerate() {
            if count == 0 || hz == 0 {
                continue;
            }
            let ns =
                (u128::from(ticks) * 1_000_000_000 / (u128::from(hz) * u128::from(count))) as u64;
            if i == 4 {
                mark(agent_base::timing::tracepoint::stream::MEMORY_PROBE_OVERHEAD_NS, ns, count);
                continue;
            }
            let name = [
                agent_base::timing::tracepoint::stream::CONSTANT_READ_NS,
                agent_base::timing::tracepoint::stream::CONSTANT_WRITE_NS,
                agent_base::timing::tracepoint::stream::INDEXED_READ_NS,
                agent_base::timing::tracepoint::stream::INDEXED_WRITE_NS,
            ][i];
            mark(name, ns, count);
            mark(agent_base::timing::tracepoint::stream::MEMORY_OP_NS, ns, count);
            mark(
                agent_base::timing::tracepoint::stream::INSTRUCTIONS_PER_MEMORY_OP,
                instructions / count,
                count,
            );
        }
        result.map_err(|e| match e {
            ExecuteError::Fault(mut f) => {
                f.offset = f
                    .offset
                    .checked_sub(base)
                    .and_then(|o| probe.ordinary_offset(o, &self.image))
                    .unwrap_or(usize::MAX);
                ExecuteError::Fault(f)
            }
            e => e,
        })
    }

    pub(super) fn checked_entry(&self, pc: u32, views: &[View]) -> Result<usize, ExecuteError> {
        if self.image.is_linked() {
            return Err(ExecuteError::InvalidView);
        }
        let offset = self
            .image
            .entry_offset(pc)
            .ok_or(ExecuteError::InvalidEntry)?;
        if views.len() != self.constant_widths.len() {
            return Err(ExecuteError::InvalidView);
        }
        for (&width, &view) in self.constant_widths.iter().zip(views) {
            match (width, view) {
                (Some(w), View::Region { length, .. }) if length != w => {
                    return Err(ExecuteError::InvalidView);
                }
                (None, View::Bounds) => return Err(ExecuteError::InvalidView),
                _ => {}
            }
        }
        Ok(offset)
    }
}
