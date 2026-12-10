use super::*;

/// Keep the open description and the next byte across an activity wait. A
/// sibling may close or reuse the descriptor number while the writer sleeps.
pub(crate) struct PipeWrite {
    descriptor: Arc<ServiceState<vfs::Fd>>,
    vectors: Vec<(u64, u64)>,
    index: usize,
    offset: u64,
    length: u64,
    pub(crate) written: u64,
}

impl PipeWrite {
    pub(super) fn new(
        descriptor: Arc<ServiceState<vfs::Fd>>,
        vectors: Vec<(u64, u64)>,
        size: u64,
    ) -> Self {
        Self {
            descriptor,
            vectors,
            index: 0,
            offset: 0,
            length: size.min(MAX_RW),
            written: 0,
        }
    }

    fn next_chunk(&mut self) -> Sys<(u64, usize)> {
        while self.offset == self.vectors[self.index].1 {
            self.index += 1;
            self.offset = 0;
        }
        let (base, len) = self.vectors[self.index];
        let count = (len - self.offset)
            .min(self.length - self.written)
            .min(IO_CHUNK as u64);
        Ok((base.checked_add(self.offset).ok_or(14)?, count as usize))
    }
}

impl Process {
    pub(super) fn write_pipe(&mut self, mut pending: PipeWrite) -> Sys<i64> {
        let mut buffer = core::mem::take(&mut self.io_buffer);
        let result = (|| {
            while pending.written < pending.length {
                let (address, count) = pending.next_chunk()?;
                if buffer.len() < count {
                    buffer.resize(count, 0);
                }
                self.fetch(address, &mut buffer[..count])?;
                let n = pending.descriptor.with(|file| {
                    file.write(
                        &self.image,
                        &buffer[..count],
                        None,
                        &self.stdout,
                        &self.wake,
                    )
                })? as u64;
                pending.offset += n;
                pending.written += n;
            }
            Ok(pending.written as i64)
        })();
        self.io_buffer = buffer;
        match result {
            Err(pipe::BLOCKED) => {
                self.pipe_write = Some(pending);
                Err(pipe::BLOCKED)
            }
            Err(error) if pending.written > 0 => {
                if error == 32 {
                    self.wake.signal(13);
                }
                Ok(pending.written as i64)
            }
            other => other,
        }
    }
}
