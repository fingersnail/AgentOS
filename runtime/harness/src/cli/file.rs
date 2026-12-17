//! File tools use the caller's bound Linux view. Only a paged read or an open
//! binding needs a cursor. Its backing version is pinned until the last page.
use super::*;
use iface_activity::{ReclamationResult, Start};
use iface_harness::{FileResult, FileSlice};

pub(super) const TOKEN: &str = "file-cursor";

enum Continuation {
    Read { path: String, slice: FileSlice },
    Retry(FileCommand),
    Diagnostic { code: i64, text: String },
}

pub(super) struct Ticket {
    owner: ObjectId,
    environment: ObjectId,
    lifetime: Option<Arc<dyn ReclamationResult>>,
    next: Continuation,
}

impl Ticket {
    fn owned_by(&self, caller: &CallContext, env: &ObjectId) -> bool {
        self.owner == caller.agent && &self.environment == env
    }
}

pub(super) fn reply(state: &str, code: Option<i64>, begin: usize, total: usize, bytes: &[u8]) -> Json {
    let end = begin + bytes.len();
    let mut value = json!({
        "activity":null, "state":state, "exit_code":code, "stream":"stdout+stderr",
        "output":null, "version":null, "offset":begin, "next_offset":end,
        "total_bytes":total, "truncated":end<total, "text":String::from_utf8_lossy(bytes),
    });
    if core::str::from_utf8(bytes).is_err() {
        value["bytes"] = json!(bytes);
    }
    value
}

fn read_slice(slice: &FileSlice, begin: usize, limit: usize) -> Result<Json, CallError> {
    if slice.length as u64 > slice.region.length {
        return Err(CallError::InvalidArguments);
    }
    let end = page_end(begin, slice.length, limit)?;
    let start = usize::try_from(slice.region.offset)
        .map_err(error)?
        .checked_add(begin)
        .ok_or(CallError::InvalidArguments)?;
    let mut bytes = vec![0; end - begin];
    slice.source.read(start, &mut bytes)?;
    let mut value = reply("completed", Some(0), begin, slice.length, &bytes);
    let revision = slice.source.revision();
    value["output"] = json!(revision.id.to_string());
    value["version"] = json!(revision.version);
    value["source_offset"] = json!(slice.region.offset);
    Ok(value)
}

impl CommandLine {
    pub(super) fn search_file(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        path: &str,
        text: &str,
        offset: u64,
    ) -> Result<CallOutcome, CallError> {
        let command = FileCommand {
            path: path.into(),
            operation: FileOperation::Read,
        };
        let files = self.files.get().ok_or(CallError::UnknownInterface)?;
        let value = match files.execute(caller, env, &command)? {
            FileResult::Read(slice) => search_slice(
                &slice,
                text.as_bytes(),
                usize::try_from(offset).map_err(error)?,
            )?,
            FileResult::Missing { path, slot } => {
                json!({"state":"missing","path":path,"slot":slot})
            }
            FileResult::Completed { code, text } => {
                json!({"state":"completed","exit_code":code,"text":text})
            }
        };
        Ok(answer(value))
    }

    fn keep_ticket(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        id: Option<ObjectId>,
        next: Continuation,
    ) -> Result<ObjectId, CallError> {
        let id = match id {
            Some(id) => id,
            None => ObjectId::generate(TOKEN, self.s.entropy.as_ref()).map_err(error)?,
        };
        let lifetime = self
            .s
            .activities
            .watch_reclamation(&caller.activity)
            .map_err(error)?
            .map(|w| w.result);
        self.file_tickets.with(|all| {
            all.retain(|_, t| !t.lifetime.as_ref().is_some_and(|w| w.terminal().is_some()));
            all.insert(
                id.clone(),
                Ticket {
                    owner: caller.agent.clone(),
                    environment: env.clone(),
                    lifetime,
                    next,
                },
            );
        });
        Ok(id)
    }

    fn take_ticket(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        id: &ObjectId,
    ) -> Result<Ticket, CallError> {
        self.file_tickets.with(|all| {
            if !all
                .get(id)
                .is_some_and(|ticket| ticket.owned_by(caller, env))
            {
                return Err(CallError::InvalidArguments);
            }
            all.remove(id).ok_or(CallError::InvalidArguments)
        })
    }

    pub(super) fn cancel_file(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        id: &ObjectId,
    ) -> Result<CallOutcome, CallError> {
        self.take_ticket(caller, env, id)?;
        Ok(answer(reply("cancelled", None, 0, 0, &[])))
    }

    pub(super) fn file_page(
        &self,
        caller: &CallContext,
        start: &Start,
        id: &ObjectId,
        offset: u64,
    ) -> Result<CallOutcome, CallError> {
        let env = &start.environment;
        // Claim a retry before doing I/O so two pages cannot execute one edit twice.
        let ticket = self.take_ticket(caller, env, id)?;
        let result = match ticket.next {
            Continuation::Read {
                ref path,
                ref slice,
            } => {
                let files = self.files.get().ok_or(CallError::UnknownInterface)?;
                if !files.readable(env, path, &slice.region)? {
                    return Err(CallError::InvalidArguments);
                }
                usize::try_from(offset)
                    .map_err(error)
                    .and_then(|at| read_slice(slice, at, OUTPUT_CHUNK))
            }
            Continuation::Diagnostic { code, ref text } => {
                usize::try_from(offset).map_err(error).and_then(|at| {
                    let end = page_end(at, text.len(), OUTPUT_CHUNK)?;
                    Ok(reply(
                        "completed",
                        Some(code),
                        at,
                        text.len(),
                        &text.as_bytes()[at..end],
                    ))
                })
            }
            Continuation::Retry(command) if offset == 0 => {
                return self.run_file(caller, start, command, Some(id.clone()));
            }
            Continuation::Retry(_) => Err(CallError::InvalidArguments),
        };
        if !result.as_ref().is_ok_and(|v| v["truncated"] == false) {
            self.file_tickets.with(|all| all.insert(id.clone(), ticket));
        }
        let mut value = result?;
        value["activity"] = json!(id.to_string());
        Ok(answer(value))
    }

    pub(super) fn file_call(
        &self,
        caller: &CallContext,
        start: &Start,
        path: &str,
        operation: FileOperation,
    ) -> Result<CallOutcome, CallError> {
        let mask = self.s.workspaces.file_umask();
        let operation = match operation {
            FileOperation::Write(text) if mask != 0 && self.s.workspaces.owns_view(start)? => {
                FileOperation::WriteWithMode {
                    bytes: text.into_bytes(),
                    create_mode: 0o666 & !mask,
                }
            }
            other => other,
        };
        self.run_file(
            caller,
            start,
            FileCommand {
                path: path.into(),
                operation,
            },
            None,
        )
    }

    pub(super) fn execute_bound(
        &self,
        caller: &CallContext,
        start: &Start,
        command: &FileCommand,
    ) -> Result<FileResult, CallError> {
        let env = &start.environment;
        let files = self.files.get().ok_or(CallError::UnknownInterface)?;
        let mut result = files.execute(caller, env, command)?;
        let Some((bytes, _)) = command.operation.write_input() else {
            return Ok(result);
        };
        if let FileResult::Missing { slot, .. } = &result
            && self.s.workspaces.owns_view(start)?
        {
            // Creating the requested destination is the sole new storage. A
            // writer that loses fill_if_open must use the winning binding.
            let capacity = bytes.len().max(iface_object::PAGE_SIZE) as u64;
            let object = self.object(caller, "env.region.create", vec![Value::U64(capacity)])?;
            let region = Region {
                object: object.clone(),
                offset: 0,
                length: capacity,
            };
            let filled = if matches!(command.operation, FileOperation::Append { .. }) {
                self.s.env.fill_new_file(env, *slot, region, &|r| files.initialize_empty(r))
            } else {
                self.s.env.fill_if_open(env, *slot, Target::Region(region))
            };
            match filled {
                Ok(()) => agent_base::timing::mark(
                    "cli.file.destination",
                    caller.activity.random as u64,
                    1,
                ),
                Err(e) => {
                    self.s.objects.delete(&object).map_err(error)?;
                    if e != iface_environment::EnvironmentError::Busy {
                        return Err(error(e));
                    }
                }
            }
            result = files.execute(caller, env, command)?;
        }
        Ok(result)
    }

    fn run_file(
        &self,
        caller: &CallContext,
        start: &Start,
        command: FileCommand,
        id: Option<ObjectId>,
    ) -> Result<CallOutcome, CallError> {
        let env = &start.environment;
        let result = self.execute_bound(caller, start, &command)?;
        let (mut value, next) = match result {
            FileResult::Completed { code, text } => {
                let n = text.len().min(OutputPage::PREVIEW.limit);
                let value = reply(
                    "completed",
                    Some(code),
                    0,
                    text.len(),
                    &text.as_bytes()[..n],
                );
                let next = (n < text.len()).then_some(Continuation::Diagnostic { code, text });
                (value, next)
            }
            FileResult::Read(slice) => {
                let value = read_slice(&slice, 0, OutputPage::PREVIEW.limit)?;
                let next =
                    (slice.length > OutputPage::PREVIEW.limit).then_some(Continuation::Read {
                        path: command.path,
                        slice,
                    });
                (value, next)
            }
            FileResult::Missing { path, .. } => {
                let mut value = reply("missing", None, 0, 0, &[]);
                value["missing"] = json!(path);
                (value, Some(Continuation::Retry(command)))
            }
        };
        let id = match next {
            Some(next) => Some(self.keep_ticket(caller, env, id, next)?),
            None => id,
        };
        if let Some(id) = id {
            value["activity"] = json!(id.to_string());
        }
        Ok(answer(value))
    }
}

// A page owns the match starts in its scan range. Lookahead finds a literal
// straddling the boundary, without repeating that match on the next page.
fn search_slice(slice: &FileSlice, needle: &[u8], offset: usize) -> Result<Json, CallError> {
    const SCAN: usize = 512 * 1024;
    const CONTEXT: usize = 72;
    if needle.is_empty() || offset > slice.length || slice.length as u64 > slice.region.length {
        return Err(CallError::InvalidArguments);
    }
    let end = offset.saturating_add(SCAN).min(slice.length);
    let begin = offset.saturating_sub(CONTEXT);
    let read_end = end.saturating_add(needle.len() + CONTEXT).min(slice.length);
    let source = usize::try_from(slice.region.offset)
        .map_err(error)?
        .checked_add(begin)
        .ok_or(CallError::InvalidArguments)?;
    let mut page = vec![0; read_end - begin];
    slice.source.read(source, &mut page)?;
    let mut matches = Vec::new();
    let mut next = offset;
    while next < end {
        let Some(delta) = page[next - begin..]
            .windows(needle.len())
            .position(|s| s == needle)
        else {
            next = end;
            break;
        };
        let hit = next + delta;
        if hit >= end {
            next = end;
            break;
        }
        let left = hit.saturating_sub(CONTEXT).max(begin);
        next = hit + needle.len();
        let right = next.saturating_add(CONTEXT).min(read_end);
        matches.push(
            json!({"offset":hit, "text":String::from_utf8_lossy(&page[left-begin..right-begin])}),
        );
        if matches.len() == 8 {
            break;
        }
    }
    Ok(
        json!({"matches":matches, "next_offset":next, "eof":next==slice.length,
              "total_bytes":slice.length,"version":slice.source.revision().version}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct Bytes {
        version: ObjectVersion,
        data: Vec<u8>,
        requested: AtomicUsize,
    }
    impl iface_harness::FileBytes for Bytes {
        fn revision(&self) -> &ObjectVersion {
            &self.version
        }
        fn read(&self, offset: usize, dst: &mut [u8]) -> Result<(), CallError> {
            self.requested.fetch_add(dst.len(), Ordering::Relaxed);
            dst.copy_from_slice(
                self.data
                    .get(offset..offset + dst.len())
                    .ok_or(CallError::InvalidArguments)?,
            );
            Ok(())
        }
    }
    fn id(n: u128) -> ObjectId {
        ObjectId {
            kind: "test".into(),
            random: n,
        }
    }

    #[test]
    fn search_bounds_minified_lines_and_finds_matches_across_scan_pages() {
        let boundary = 512 * 1024;
        let mut data = vec![b'x'; boundary + 300];
        data[boundary - 2..boundary + 3].copy_from_slice(b"found");
        data[boundary + 200..boundary + 205].copy_from_slice(b"found");
        let length = data.len();
        let slice = FileSlice {
            region: Region {
                object: id(1),
                offset: 0,
                length: length as u64,
            },
            length,
            source: Arc::new(Bytes {
                version: ObjectVersion {
                    id: id(1),
                    version: 3,
                },
                data,
                requested: AtomicUsize::new(0),
            }),
        };
        let first = search_slice(&slice, b"found", 0).unwrap();
        assert_eq!(first["matches"][0]["offset"], boundary - 2);
        assert!(first["matches"][0]["text"].as_str().unwrap().len() <= 149);
        let second = search_slice(
            &slice,
            b"found",
            first["next_offset"].as_u64().unwrap() as usize,
        )
        .unwrap();
        assert_eq!(second["matches"].as_array().unwrap().len(), 1);
        assert_eq!(second["matches"][0]["offset"], boundary + 200);
        assert_eq!(second["eof"], true);
    }

    #[test]
    fn pages_only_the_requested_bytes_of_the_original_version_and_logical_extent() {
        let source = Arc::new(Bytes {
            version: ObjectVersion {
                id: id(1),
                version: 7,
            },
            data: vec![0, 66, 0xff, 10, 99],
            requested: AtomicUsize::new(0),
        });
        let slice = FileSlice {
            region: Region {
                object: id(2),
                offset: 1,
                length: 4,
            },
            length: 3,
            source: source.clone(),
        };
        let first = read_slice(&slice, 0, 2).unwrap();
        assert_eq!(first["bytes"], json!([66, 255]));
        assert_eq!(first["output"], id(1).to_string());
        assert_eq!(first["version"], 7);
        assert_eq!(first["source_offset"], 1);
        assert_eq!(first["truncated"], true);
        assert_eq!(source.requested.load(Ordering::Relaxed), 2);
        let last = read_slice(&slice, 2, 4).unwrap();
        assert_eq!(last["text"], "\n");
        assert_eq!(last["total_bytes"], 3);
        assert_eq!(last["truncated"], false);
        assert!(read_slice(&slice, 4, 1).is_err());
    }

    #[test]
    fn cursor_is_scoped_to_both_agent_and_environment() {
        let caller = CallContext {
            agent: id(1),
            activity: id(2),
        };
        let ticket = Ticket {
            owner: caller.agent.clone(),
            environment: id(3),
            lifetime: None,
            next: Continuation::Diagnostic {
                code: 1,
                text: String::new(),
            },
        };
        assert!(ticket.owned_by(&caller, &id(3)));
        assert!(!ticket.owned_by(&caller, &id(4)));
        assert!(!ticket.owned_by(
            &CallContext {
                agent: id(5),
                ..caller
            },
            &id(3)
        ));
    }
}
