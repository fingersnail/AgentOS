use super::*;
use core::fmt;
use iface_environment::{AtomicAdmission, AtomicRegionStep};

#[derive(Clone)]
pub(super) struct AtomicProgress {
    publication: RetiredPublication,
    ordinary: crate::interpret::PendingWords,
    pages: crate::mixed::MixedPages,
    started: bool,
    // Retain the terminal result if snapshot publication needs to be retried.
    boundary: Option<Result<NativeStop, StreamError>>,
}

impl AtomicProgress {
    pub(super) fn at_boundary(&self) -> bool { self.boundary.is_some() }
    pub(super) fn discard_deleted(&mut self, removed: &[bool], counts: &mut [usize]) {
        for (i, written) in self.publication.written.iter_mut().enumerate() {
            if removed[i] {
                counts[i] += written.len();
                written.clear();
            }
        }
    }
}

impl fmt::Debug for AtomicProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicProgress")
            .field("written", &self.publication.written)
            .field("boundary", &self.boundary)
            .finish_non_exhaustive()
    }
}

impl PartialEq for AtomicProgress {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.publication.regions, &other.publication.regions)
            && self.started == other.started
            && self.publication.written == other.publication.written
            && self.pages == other.pages
            && self.ordinary == other.ordinary
            && self.boundary == other.boundary
    }
}

impl Eq for AtomicProgress {}

fn admission_error(error: iface_environment::EnvironmentError) -> StreamError {
    match error {
        iface_environment::EnvironmentError::Busy => StreamError::Running,
        iface_environment::EnvironmentError::Unknown => StreamError::UnknownObject,
        other => fault(other),
    }
}

impl BindingFrame {
    pub(super) fn enter_atomic(
        &self,
        program: &dyn NativeExecutor<Frame = NativeFrame, Stop = NativeStop>,
        source: Option<&crate::native::SourceMap>,
        mixed: Option<&crate::interpret::Interpreter>,
        env: &ObjectId,
        pins: &dyn RegionPins,
        holder: Option<&ObjectId>,
        cursor: &mut Cursor,
        observer: &mut Option<&mut dyn FnMut(bool)>,
        on_pin: &mut impl FnMut(EntryEvent),
    ) -> Result<NativeStop, StreamError> {
        // Interpreter continuation PCs are ISA indices, including after a store.
        let source = source.filter(|_| mixed.is_none());
        if cursor.atomic.is_none() {
            let regions = match pins
                .begin_atomic_step(env, &self.objects, holder)
                .map_err(admission_error)?
            {
                AtomicAdmission::Unsupported => {
                    return Err(StreamError::Fault(
                        "provider does not support shared atomic access".into(),
                    ));
                }
                AtomicAdmission::Contended(pin) => {
                    cursor.contended = Some(pin);
                    return Err(StreamError::Running);
                }
                AtomicAdmission::Granted(regions) => regions,
            };
            for view in &self.views {
                if let View::Region {
                    buffer,
                    offset,
                    length,
                } = *view
                    && offset
                        .checked_add(length)
                        .is_none_or(|end| end > regions.byte_len(buffer))
                {
                    return Err(fault(iface_stream::ExecuteError::InvalidView));
                }
            }
            if program.supports_mixed() {
                cursor.shared_writes.prepare(
                    self.objects
                        .iter()
                        .enumerate()
                        .map(|(i, pin)| if pin.write { regions.byte_len(i) } else { 0 }),
                );
            }
            cursor.atomic = Some(AtomicProgress {
                pages: Default::default(),
                publication: RetiredPublication {
                    regions,
                    written: alloc::vec![WrittenPages::new(); self.objects.len()],
                },
                ordinary: Default::default(),
                started: false,
                boundary: None,
            });
        }
        let progress = cursor.atomic.as_mut().unwrap();
        if progress.boundary.is_none() {
            let timed = program.supports_mixed() && agent_base::timing::active();
            let step_start = if timed { agent_base::timing::now() } else { 0 };
            let mut retry_started = 0;
            let mut address = None;
            let mut entry = cursor.pc;
            let mut result = Err(StreamError::Conflict);
            let mut entries = 0;
            let regions = progress.publication.regions.clone();
            regions
                .with_operands(&mut |operands| {
                    if !progress.started {
                        progress.started = true;
                        if let Some(observe) = observer {
                            observe(true);
                        }
                    }
                    on_pin(EntryEvent::Enter);
                    let mut execute = |interpreted: Option<(
                        &crate::interpret::Interpreter,
                        &core::sync::atomic::AtomicU8,
                    )>| loop {
                        entries += 1;
                        let stop = if let Some((interpreter, flag)) = interpreted {
                            interpreter.enter_mixed(
                                entry,
                                &mut cursor.frame,
                                operands,
                                &self.views,
                                &mut progress.ordinary,
                                flag,
                            )
                        } else if program.supports_mixed() {
                            let mut ticks = iface_stream::mixed::RetryTicks {
                                retry: retry_started != 0,
                                ..Default::default()
                            };
                            let mut access = iface_stream::mixed::MixedAccess {
                                operands,
                                views: &self.views,
                                pages: &mut progress.pages,
                                written: &mut cursor.shared_writes,
                                timing: timed.then_some(&mut ticks),
                                missing: None,
                            };
                            let stop = program.enter_mixed(entry, &mut cursor.frame, &mut access);
                            let missing = access.missing;
                            if ticks.resumed != 0 {
                                agent_base::timing::mark(
                                    "stream.mixed_retry_ticks",
                                    ticks.resumed.saturating_sub(retry_started),
                                    1,
                                );
                            }
                            if let Ok(NativeStop::PrivatePage(pc)) = stop {
                                let Some((buffer, start, width)) = missing else {
                                    break Err(StreamError::Conflict);
                                };
                                match progress.pages.prepare_store(buffer, start, width) {
                                    Ok(0) => break Err(StreamError::Conflict),
                                    Ok(count) => {
                                        retry_started = ticks.stopped;
                                        agent_base::timing::mark(
                                            "stream.mixed_private_pages",
                                            count as u64,
                                            1,
                                        );
                                        cursor.pc = pc;
                                        entry = pc;
                                        continue;
                                    }
                                    Err(e) => break Err(fault(e)),
                                }
                            }
                            stop
                        } else {
                            iface_object::AtomicOperand::with_writable(operands, |words| {
                                program.enter_atomic_words(
                                    entry,
                                    &mut cursor.frame,
                                    words,
                                    &self.views,
                                )
                            })
                            .unwrap_or(Err(iface_stream::ExecuteError::InvalidView))
                        };
                        match stop {
                            Ok(NativeStop::WriteAddress(site)) => {
                                address = self.store_address(site, &cursor.frame);
                                entry = crate::native::ADDRESS_ENTRY | site;
                            }
                            Ok(NativeStop::Written(site)) => {
                                match self.written_site(
                                    site,
                                    &cursor.frame,
                                    address.take(),
                                    &mut progress.publication.written,
                                ) {
                                    Ok(next) => {
                                        cursor.pc = next;
                                        entry = next;
                                    }
                                    Err(error) => break Err(error),
                                }
                            }
                            Ok(stop) => break Ok(stop),
                            Err(error) => {
                                break Err(execution_error(error, source, &mut cursor.pc));
                            }
                        }
                    };
                    result = if let Some(interpreter) = mixed {
                        crate::interpret::with_interpreter_checkpoint(|flag| {
                            execute(Some((interpreter, flag)))
                        })
                        .map_err(|error| execution_error(error, source, &mut cursor.pc))
                        .and_then(|result| result)
                    } else {
                        execute(None)
                    };
                    if program.supports_mixed() {
                        cursor.shared_writes.drain(|buffer, page| {
                            progress.publication.written[buffer].insert(page);
                        });
                        if !matches!(result, Ok(NativeStop::Yield(_)) | Err(StreamError::Running)) {
                            if let Err(error) = progress.pages.publish(operands, |buffer, page| {
                                progress.publication.written[buffer].insert(page);
                            }) {
                                result = Err(fault(error));
                            }
                        }
                    }
                    if mixed.is_some()
                        && !matches!(result, Ok(NativeStop::Yield(_)) | Err(StreamError::Running))
                    {
                        progress
                            .ordinary
                            .finish(operands, &mut progress.publication.written);
                    }
                    on_pin(if mixed.is_some() {
                        EntryEvent::Mixed(entries)
                    } else {
                        EntryEvent::Primary(entries)
                    });
                })
                .map_err(|error| match error {
                    iface_environment::EnvironmentError::Busy => StreamError::Running,
                    other => fault(other),
                })?;
            if timed {
                let end = agent_base::timing::now();
                agent_base::timing::at(
                    end,
                    "stream.mixed_step_ns",
                    end.saturating_sub(step_start),
                    entries,
                );
                agent_base::timing::at(
                    end,
                    "stream.mixed_bitmap_bytes",
                    cursor.shared_writes.heap_bytes() as u64,
                    0,
                );
            }
            match result {
                Ok(NativeStop::Yield(next)) => {
                    cursor.pc = next;
                    return Ok(NativeStop::Yield(next));
                }
                Err(StreamError::Running) => return Err(StreamError::Running),
                terminal => {
                    progress.boundary = Some(terminal);
                    if let Some(observe) = observer {
                        observe(false);
                    }
                }
            }
        }
        let dirty = progress
            .publication
            .written
            .iter()
            .map(WrittenPages::len)
            .sum();
        if dirty != 0 {
            progress.publication.publish().map_err(admission_error)?;
        }
        cursor.published_pages = dirty;
        cursor.atomic.take().unwrap().boundary.unwrap()
    }
}

/// Shared admission and dirty pages that outlive a cancelled activity.
#[derive(Clone)]
pub struct RetiredPublication {
    regions: Arc<dyn AtomicRegionStep>,
    written: Vec<WrittenPages>,
}

impl RetiredPublication {
    pub fn publish(&self) -> Result<(), iface_environment::EnvironmentError> {
        self.regions.publish(&self.written)
    }

    fn is_dirty(&self) -> bool {
        self.written.iter().any(|pages| !pages.is_empty())
    }
}

impl Cursor {
    /// Trial teardown can be retried by its caller with the same cursor.
    pub(crate) fn finish_atomic(&mut self) -> Result<(), StreamError> {
        if let Some(step) = &self.atomic
            && step.publication.is_dirty()
        {
            step.publication.publish().map_err(admission_error)?;
        }
        self.atomic = None;
        Ok(())
    }

    pub(crate) fn retired_publication(&mut self) -> Option<RetiredPublication> {
        let publication = self.atomic.take()?.publication;
        publication.is_dirty().then_some(publication)
    }
}

#[cfg(not(target_os = "none"))]
pub fn retry_publication_on_host(dirty: RetiredPublication) {
    extern crate std;
    std::thread::spawn(move || {
        while dirty.publish().is_err() {
            std::thread::sleep(core::time::Duration::from_millis(10));
        }
    });
}
