use super::*;

pub(super) const INTERVAL_NS: u64 = 100_000_000;

#[derive(Clone, Copy, Eq, PartialEq)]
enum State {
    Pending(i32),
    Publishing(i32),
    Published,
}

struct Chunk {
    state: State,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Contents {
    version: u64,
    prefix: Option<VersionHandle>,
    prefix_len: usize,
    tail: Vec<Chunk>,
}

impl Contents {
    fn append(&mut self, writer: i32, bytes: &[u8]) -> Sys<()> {
        if let Some(chunk) = self.tail.last_mut().filter(|c| c.state == State::Pending(writer)) {
            user_memory::try_reserve(&mut chunk.bytes, bytes.len()).map_err(|_| 12)?;
            chunk.bytes.extend_from_slice(bytes);
        } else {
            let data = user_memory::copy_bytes(bytes).map_err(|_| 12)?;
            user_memory::try_reserve(&mut self.tail, 1).map_err(|_| 12)?;
            self.tail.push(Chunk { state: State::Pending(writer), bytes: data });
        }
        Ok(())
    }
    fn visible_tail(&self, include: impl Fn(State) -> bool) -> Result<Vec<u8>, ObjectError> {
        let mut result = Vec::new();
        for c in &self.tail {
            if c.state == State::Published || include(c.state) {
                user_memory::try_reserve(&mut result, c.bytes.len()).map_err(|_| ObjectError::OutOfMemory)?;
                result.extend_from_slice(&c.bytes);
            }
        }
        Ok(result)
    }

    fn view(&self, include: impl Fn(State) -> bool) -> OutputView {
        OutputView {
            prefix: self.prefix.clone(),
            prefix_len: self.prefix_len,
            tail: self.visible_tail(include),
        }
    }

    fn stage(&mut self, writer: i32, id: &ObjectId) -> Result<ObjectData, ObjectError> {
        let mut offset = self.prefix_len;
        let insertions = self.tail.iter().filter_map(|c| {
            if c.state == State::Published {
                offset += c.bytes.len();
            } else if c.state == State::Pending(writer) {
                return Some((offset, c.bytes.as_slice()));
            }
            None
        });
        let command = iface_environment::region_insert::try_encode(id, self.version, insertions)?;
        for chunk in &mut self.tail {
            if chunk.state == State::Pending(writer) {
                chunk.state = State::Publishing(writer);
            }
        }
        Ok(command)
    }

    fn finish(&mut self, writer: i32, pin: Option<VersionHandle>) {
        for c in &mut self.tail {
            if c.state == State::Publishing(writer) {
                c.state = match pin {
                    Some(_) => State::Published,
                    None => State::Pending(writer),
                };
            }
        }
        if let Some(pin) = pin {
            self.version = pin.revision().version;
            self.prefix = Some(pin);
            self.discard_published_prefix();
        }
    }
    fn discard_published_prefix(&mut self) {
        let prefix = self
            .tail
            .iter()
            .take_while(|c| c.state == State::Published)
            .count();
        for chunk in self.tail.drain(..prefix) {
            self.prefix_len += chunk.bytes.len();
        }
    }
}

pub(super) struct OutputView {
    prefix: Option<VersionHandle>,
    prefix_len: usize,
    tail: Result<Vec<u8>, ObjectError>,
}

impl OutputView {
    pub fn read(self) -> Result<Vec<u8>, ObjectError> {
        let tail = self.tail?;
        if self.prefix_len == 0 {
            return Ok(tail);
        }
        let mut bytes = self.prefix.ok_or(ObjectError::Conflict)?.read()?.data.bytes;
        if bytes.len() < self.prefix_len {
            return Err(ObjectError::Conflict);
        }
        bytes.truncate(self.prefix_len);
        user_memory::try_reserve(&mut bytes, tail.len()).map_err(|_| ObjectError::OutOfMemory)?;
        bytes.extend(tail);
        Ok(bytes)
    }


}

struct Shared {
    contents: agent_base::sync::ThreadLock<Contents>,
    publication: ServiceState<()>,
}

pub(super) struct Output {
    pub id: ObjectId,
    clock: Arc<dyn Clock>,
    shared: Arc<Shared>,
    writer: i32,
    due: AtomicU64,
}

impl Output {
    pub fn new(revision: ObjectVersion, writer: i32, clock: Arc<dyn Clock>) -> Self {
        Self {
            id: revision.id,
            clock,
            shared: Arc::new(Shared {
                contents: agent_base::sync::ThreadLock::new(Contents {
                    version: revision.version,
                    ..Contents::default()
                }),
                publication: ServiceState::new(()),
            }),
            writer,
            due: AtomicU64::new(u64::MAX),
        }
    }
    pub fn child(&self, writer: i32) -> Self {
        Self {
            id: self.id.clone(),
            clock: self.clock.clone(),
            shared: self.shared.clone(),
            writer,
            due: AtomicU64::new(u64::MAX),
        }
    }
    pub fn append(&self, bytes: &[u8]) -> Sys<usize> {
        if !bytes.is_empty() {
            self.shared.contents.with(|c| {
                c.append(self.writer, bytes)?;
                if self.due.load(Ordering::Relaxed) == u64::MAX {
                    self.due.store(
                        self.clock.now_ns().saturating_add(INTERVAL_NS),
                        Ordering::Relaxed,
                    );
                }
                Ok::<(), i32>(())
            })?;
        }
        Ok(bytes.len())
    }
    pub fn due(&self, clock: &dyn Clock) -> bool {
        let at = self.due.load(Ordering::Relaxed);
        at != u64::MAX && clock.now_ns() >= at
    }
    pub fn sync(&self, objects: &dyn Objects) -> Result<(), ObjectError> {
        self.sync_with(objects, || Ok(()))
    }

    /// Stage stdout first so the lease group's checkpoint includes these bytes.
    /// The outer batch delivers notifications after both publications finish.
    pub fn sync_with(
        &self,
        objects: &dyn Objects,
        publish: impl FnOnce() -> Result<(), ObjectError>,
    ) -> Result<(), ObjectError> {
        if self.due.load(Ordering::Acquire) == u64::MAX {
            return publish();
        }
        self.shared.publication.with(|()| {
            let staged = self.shared.contents.with(|c| {
                let due = self.due.load(Ordering::Relaxed);
                if due == u64::MAX {
                    return Ok::<_, ObjectError>(None);
                }
                let command = c.stage(self.writer, &self.id)?;
                self.due.store(u64::MAX, Ordering::Relaxed);
                Ok(Some((due, command)))
            })?;
            let Some((due, delta)) = staged else {
                return publish();
            };
            let mut delta = Some(delta);
            let mut publish = Some(publish);
            let mut committed = Err(ObjectError::Storage);
            let mut pages = Ok(());
            let confirmed = objects.try_batch_changes(&mut || {
                let mut version = objects.update(&self.id, delta.take().unwrap());
                if matches!(version, Err(ObjectError::Conflict)) {
                    let view = self.view(|s| s == State::Publishing(self.writer));
                    version = view.read().and_then(|bytes| {
                        objects.update(
                            &self.id,
                            ObjectData {
                                bytes,
                                references: vec![],
                            },
                        )
                    });
                }
                committed = version.and_then(|version| {
                    objects.retain_version(&ObjectVersion {
                        id: self.id.clone(),
                        version,
                    })
                });
                if committed.is_ok() {
                    pages = publish.take().unwrap()();
                }
            });
            let pin = confirmed.and(committed);
            self.shared.contents.with(|c| {
                c.finish(self.writer, pin.as_ref().ok().cloned());
                if pin.is_err() {
                    self.due.fetch_min(due, Ordering::Relaxed);
                }
            });
            pin.and(pages)
        })
    }
    fn view(&self, include: impl Fn(State) -> bool) -> OutputView {
        self.shared.contents.with(|c| c.view(include))
    }

    #[cfg(test)]
    pub fn visible(&self) -> OutputView {
        self.view(|s| matches!(s, State::Pending(w) | State::Publishing(w) if w == self.writer))
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if self.due.load(Ordering::Relaxed) != u64::MAX {
            self.shared.contents.with(|c| {
                c.tail
                    .retain(|chunk| chunk.state != State::Pending(self.writer));
                c.discard_published_prefix()
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_reader_holds_its_published_prefix_across_later_flushes() {
        let id = ObjectId {
            kind: REGION.into(),
            random: 1,
        };
        let mut contents = Contents::default();
        let mut reader = None;
        let witness = Arc::new(());
        for (i, byte) in b"abcde".iter().enumerate() {
            contents.append(1, &[*byte]).unwrap();
            contents.stage(1, &id).unwrap();
            let revision = ObjectVersion {
                id: id.clone(),
                version: i as u64 + 1,
            };
            let row = ObjectRecord {
                revision: revision.clone(),
                data: ObjectData {
                    bytes: b"abcde"[..=i].to_vec(),
                    references: vec![],
                },
            };
            let mut pin = VersionHandle::new(revision, move || Ok(row.clone()));
            if i == 0 {
                pin = pin.with_lease(witness.clone());
            }
            contents.finish(1, Some(pin));
            if i == 0 {
                reader = Some(contents.view(|_| false));
            }
        }
        assert_eq!(Arc::strong_count(&witness), 2);
        assert_eq!(reader.unwrap().read().unwrap(), b"a");
        assert_eq!(Arc::strong_count(&witness), 1);
        assert_eq!(contents.view(|_| false).read().unwrap(), b"abcde");
    }
    #[test]
    fn continuous_writes_keep_the_first_publication_deadline() {
        struct T(AtomicU64);
        impl Clock for T {
            fn now_ns(&self) -> u64 {
                self.0.load(Ordering::Relaxed)
            }
        }
        let time = Arc::new(T(AtomicU64::new(0)));
        let stream = Output::new(
            ObjectVersion {
                id: ObjectId {
                    kind: REGION.into(),
                    random: 1,
                },
                version: 1,
            },
            1,
            time.clone(),
        );
        stream.append(b"a").unwrap();
        time.0.store(INTERVAL_NS - 1, Ordering::Relaxed);
        stream.append(b"b").unwrap();
        assert!(!stream.due(&*time));
        time.0.store(INTERVAL_NS, Ordering::Relaxed);
        assert!(stream.due(&*time));
    }
    #[test]
    fn publication_preserves_write_order_across_retries_and_concurrent_appends() {
        let mut c = Contents::default();
        let id = ObjectId {
            kind: REGION.into(),
            random: 1,
        };
        let published = |_s| false;
        let pin = |version| {
            VersionHandle::new(
                ObjectVersion {
                    id: id.clone(),
                    version,
                },
                || unreachable!(),
            )
        };
        c.append(1, b"A").unwrap();
        c.append(2, b"B").unwrap();
        c.stage(2, &id).unwrap();
        c.finish(2, None);
        assert_eq!(c.visible_tail(published).unwrap(), b"");
        c.stage(2, &id).unwrap();
        // Neither a same-writer append nor a sibling's append during a
        // failed or successful submission belongs to its captured version.
        c.append(2, b"C").unwrap();
        c.append(1, b"D").unwrap();
        assert_eq!(c.visible_tail(|s| s == State::Publishing(2)).unwrap(), b"B");
        c.finish(2, Some(pin(2)));
        assert_eq!(c.visible_tail(published).unwrap(), b"B");
        c.stage(1, &id).unwrap();
        assert_eq!(c.visible_tail(|s| s == State::Publishing(1)).unwrap(), b"ABD");
        c.finish(1, Some(pin(3)));
        c.stage(2, &id).unwrap();
        c.finish(2, Some(pin(4)));
        assert_eq!(c.prefix_len, 4);
        assert!(c.tail.is_empty());
    }
}
