//! Opt-in observations for the idle gateway and file-tool workloads.
use crate::err;
use alloc::{collections::BTreeSet, format, string::String, vec::Vec};
use iface_platform::Clock;
use iface_serial::SerialDevice;
use agent_base::timing::{self, Sample};
use alloc::collections::BTreeMap;

pub(super) enum Window {
    Idle {
        start: u64,
        end: u64,
        polls: u64,
        timer_turns: u64,
        entered: bool,
    },
    Tools,
}

impl Window {
    pub fn start(mode: Option<&str>, clock: &dyn Clock) -> Result<Option<Self>, String> {
        let window = match mode {
            Some("idle") => {
                let start = clock.now_ns();
                Self::Idle {
                    start,
                    end: start.saturating_add(60_000_000_000),
                    polls: 0,
                    timer_turns: 0,
                    entered: false,
                }
            }
            Some("tools") => Self::Tools,
            _ => return Ok(None),
        };
        if timing::active() {
            return Err("gateway measurement requires its own timing window".into());
        }
        // The 60 s idle measurement captures all CPUs. Background carriers
        // alone can contribute over 700,000 events during this interval.
        let capacity = match window {
            Self::Idle { .. } => 1_048_576,
            // Concurrent readers can produce over 148k records before the
            // fourth reply is delivered on the second WebSocket.
            Self::Tools => 262_144,
        };
        timing::start(capacity);
        if !timing::active() {
            return Err("gateway measurement requires diagnostics".into());
        }
        Ok(Some(window))
    }

    pub fn poll(&mut self, clock: &dyn Clock, timed: bool) {
        if let Self::Idle {
            end,
            polls,
            timer_turns,
            entered,
            ..
        } = self
        {
            // The first pass registers all interests. Only re-entries during the
            // host's 60-second quiet interval count as subsequent gateway turns.
            if *entered && clock.now_ns() < *end {
                *polls += 1;
                *timer_turns += u64::from(timed);
            }
            *entered = true;
        }
    }

    pub fn finish(self, serial: &dyn SerialDevice) -> Result<(), String> {
        let (events, lost) = timing::finish();
        let write = |key: &str, value: u64| {
            serial
                .write(format!("d52 value {key} {value}\n").as_bytes())
                .map_err(err)
        };
        let d53 = |key: &str, value: u64| {
            serial
                .write(format!("d53 value {key} {value}\n").as_bytes())
                .map_err(err)
        };
        if let Self::Idle {
            polls, timer_turns, ..
        } = &self
        {
            // These counters come directly from gateway re-entry, independent
            // of the shared timing buffer.
            write("main_loop_turns", *polls)?;
            write("timer_fallback_turns", *timer_turns)?;
        }
        if lost != 0 {
            return serial
                .write(format!("d53 capture-lost {lost}\n").as_bytes())
                .map_err(err);
        }
        match self {
            Self::Idle { start, end, .. } => {
                let switches = events
                    .iter()
                    .filter(|e| e.name == "carrier.switch" && (start..end).contains(&e.ns))
                    .count();
                write("carrier_switches", switches as u64)?;
                for event in &events {
                    if event.name == timing::tracepoint::sched::HALT_PPM {
                        write(&format!("halt_ppm_cpu{}", event.b), event.a)?;
                    }
                }
                wake_counts(events.iter().filter(|e| (start..end).contains(&e.ns)), d53)?;
                Ok(())
            }
            Self::Tools => {
                file_tools(&events, write)?;
                wake_counts(events.iter(), d53)?;
                delivery_counts(&events, d53)
            }
        }
    }
}

// The first poll registers interests. A subsequent poll that goes back to
// sleep without consuming input, completing network I/O or sending an update
// did no gateway work. A serial readiness registration is distinct from a read.
fn wake_counts<'a>(
    events: impl Iterator<Item = &'a Sample>,
    mut write: impl FnMut(&str, u64) -> Result<(), String>,
) -> Result<(), String> {
    let mut first = true;
    let mut work = false;
    let mut empty = 0;
    let mut reads = 0;
    let mut poll = None;
    for e in events {
        match e.name {
            "gateway.poll" => {
                work = false;
                poll = Some(e.ns);
            }
            "gateway.serial_read" => {
                reads += 1;
                work |= e.a != 0;
            }
            "gateway.broadcast" | "gateway.network" => work = true,
            "gateway.wait" => {
                if let Some(start) = poll.take() {
                    write(
                        "gateway_turn_ns",
                        e.ns.checked_sub(start).ok_or("gateway clock order")?,
                    )?;
                }
                empty += u64::from(!first && !work);
                first = false;
            }
            _ => {}
        }
    }
    write("gateway_serial_try_reads", reads)?;
    write("unrelated_wakes", empty)
}

fn delivery_counts(
    events: &[Sample],
    mut write: impl FnMut(&str, u64) -> Result<(), String>,
) -> Result<(), String> {
    let mut cpus = BTreeMap::new();
    let mut reports = BTreeSet::new();
    let mut messages = BTreeSet::new();
    let mut block_ns = 0;
    let mut concurrent = 0;
    // The scheduler reports model job IDs. The observer sees the ticket or
    // assignment at request time, so attribution needs no extra store reads.
    let owners: BTreeMap<_, _> = events
        .iter()
        .filter(|e| matches!(e.name, "worker.message" | "route.message"))
        .map(|e| (e.a, e.b))
        .collect();
    let jobs: BTreeMap<_, _> = events
        .iter()
        .filter(|e| e.name == "role.model")
        .filter_map(|e| owners.get(&e.b).map(|&message| (e.a, message)))
        .collect();
    let steps: Vec<_> = events
        .iter()
        .filter_map(|e| match e.name {
            "gateway.message_step" => Some((e.ns, e.a)),
            "worker.notice" => owners.get(&e.a).map(|&message| (e.ns, message)),
            "model.appended" | "model.output_ready" | "call.committed" => {
                jobs.get(&e.a).map(|&message| (e.ns, message))
            }
            _ => None,
        })
        .collect();
    for e in events {
        match e.name {
            "reply.committed" => {
                reports.insert(e.a);
                messages.insert(e.b);
            }
            "artifact.browser" => block_ns += e.b,
            "artifact.facade" => {
                let interval = e.ns..e.ns.saturating_add(e.b);
                concurrent += steps
                    .iter()
                    .filter(|(ns, message)| *message != e.a && interval.contains(ns))
                    .count() as u64;
                write("artifact_verify_ns", e.b)?;
            }
            agent_base::timing::tracepoint::agent::PROJECTION_COPY_BYTES => write("projection_row_bytes", e.a)?,
            "cli.carrier" | "tool.carrier" | "pump.carrier" => {
                *cpus.entry((e.name, e.b)).or_insert(0) += 1;
            }
            _ => {}
        }
    }
    for ((carrier, cpu), n) in cpus {
        let kind = carrier.trim_end_matches(".carrier");
        write(&format!("{kind}_dispatch_cpu_{cpu}"), n)?;
    }
    write("artifact_verify_block_ns", block_ns)?;
    write("other_session_advances", concurrent)?;
    write("final_reports", reports.len() as u64)?;
    write("messages_with_final_reports", messages.len() as u64)
}

fn file_tools(
    events: &[Sample],
    mut write: impl FnMut(&str, u64) -> Result<(), String>,
) -> Result<(), String> {
    for event in events {
        let (processes, elapsed) = match event.name {
            "cli.region.read" => ("file_read_processes", "file_read_ns"),
            "cli.region.write" => ("file_write_processes", "file_write_ns"),
            "cli.region.edit" => ("file_edit_processes", "file_edit_ns"),
            _ => continue,
        };
        let end = event.ns.checked_add(event.b).ok_or("file completion overflow")?;
        file_allocations(events, event.a, event.ns, end, &mut write)?;
        let spawned = events
            .iter()
            .filter(|e| {
                e.name == "linux.spawn.process" && e.b == event.a && (event.ns..=end).contains(&e.ns)
            })
            .count();
        write(processes, spawned as u64)?;
        write(elapsed, event.b)?;
        write("file_tool_duration_ns", event.b)?;
    }
    Ok(())
}

// Count successful bookkeeping allocations tagged with the call that requested
// them. Storage for a newly requested file is reported separately.
fn file_allocations(
    events: &[Sample],
    caller: u64,
    begin: u64,
    end: u64,
    write: &mut impl FnMut(&str, u64) -> Result<(), String>,
) -> Result<(), String> {
    let mut activities = 0;
    let mut objects = 0;
    let mut destinations = 0;
    for event in events
        .iter()
        .filter(|e| e.a == caller && (begin..=end).contains(&e.ns))
    {
        match event.name {
            "cli.alloc.activity" => activities += 1,
            "cli.alloc.object" => objects += 1,
            "cli.file.destination" => destinations += 1,
            _ => {}
        }
    }
    write("file_tool_activities", activities)?;
    write("file_tool_objects", objects)?;
    write("file_destination_objects", destinations)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_file_calls_count_their_own_processes_and_allocations() {
        let sample = |name, ns, a, b| Sample { name, ns, a, b };
        let trace = [
            sample("cli.region.write", 10, 1, 20),
            sample("cli.region.read", 12, 2, 8),
            sample("cli.file.destination", 14, 1, 1),
            sample("cli.alloc.activity", 17, 2, 9),
            sample("cli.alloc.object", 31, 1, 9),
            sample("linux.spawn.process", 16, 9, 2),
            sample("linux.spawn.process", 22, 10, 2),
        ];
        let mut readings = BTreeMap::<String, Vec<u64>>::new();
        file_tools(&trace, |name, value| {
            readings.entry(name.into()).or_default().push(value);
            Ok(())
        })
        .unwrap();
        assert_eq!(readings["file_write_ns"], [20]);
        assert_eq!(readings["file_read_ns"], [8]);
        assert_eq!(readings["file_tool_duration_ns"], [20, 8]);
        assert_eq!(readings["file_write_processes"], [0]);
        assert_eq!(readings["file_read_processes"], [1]);
        assert_eq!(readings["file_tool_activities"], [0, 1]);
        assert_eq!(readings["file_tool_objects"], [0, 0]);
        assert_eq!(readings["file_destination_objects"], [1, 0]);
    }

    #[test]
    fn counts_only_reentries_without_gateway_work() {
        let sample = |name, ns, a| Sample { name, ns, a, b: 0 };
        let trace = [
            sample("gateway.poll", 1, 0),
            sample("gateway.wait", 2, 0),
            sample("gateway.poll", 5, 0),
            sample("gateway.serial_read", 6, 0),
            sample("gateway.wait", 8, 0),
            sample("gateway.poll", 10, 0),
            sample("gateway.network", 11, 0),
            sample("gateway.wait", 14, 0),
        ];
        let mut values = Vec::new();
        wake_counts(trace.iter(), |key, n| {
            values.push((String::from(key), n));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            values,
            [
                ("gateway_turn_ns".into(), 1),
                ("gateway_turn_ns".into(), 3),
                ("gateway_turn_ns".into(), 4),
                ("gateway_serial_try_reads".into(), 1),
                ("unrelated_wakes".into(), 1)
            ]
        );
    }

    #[test]
    fn accounts_for_interleaved_worker_rounds_and_other_messages() {
        let sample = |name, ns, a, b| Sample { name, ns, a, b };
        let trace = [
            sample("gateway.message_step", 14, 30, 0),
            sample("gateway.message_step", 15, 31, 0),
            sample("worker.message", 4, 10, 30),
            sample("worker.message", 5, 11, 31),
            sample("worker.notice", 14, 10, 0),
            sample("worker.notice", 14, 11, 0),
            sample("worker.notice", 14, 12, 0),
            sample("route.message", 7, 15, 31),
            sample("role.model", 8, 81, 15),
            sample("role.model", 8, 82, 10),
            sample("model.appended", 15, 81, 1),
            sample("model.output_ready", 15, 82, 0),
            sample("call.committed", 15, 83, 0),
            sample("call.committed", 17, 81, 0),
            sample("artifact.facade", 13, 30, 4),
            sample("artifact.browser", 25, 41, 7),
            sample("reply.committed", 29, 100, 30),
        ];
        let mut values = BTreeMap::<String, Vec<u64>>::new();
        delivery_counts(&trace, |key, n| {
            values.entry(key.into()).or_default().push(n);
            Ok(())
        })
        .unwrap();
        assert_eq!(values["other_session_advances"], [3]);
        assert_eq!(values["final_reports"], [1]);
        assert_eq!(values["artifact_verify_block_ns"], [7]);
    }
}
