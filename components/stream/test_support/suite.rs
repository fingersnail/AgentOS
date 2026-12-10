//! Shared black-box workloads for the host publisher and the guest's real native entry.
use super::{Progress, StreamRuntime, StreamState};
use alloc::{format, string::String, vec, vec::Vec};
use iface_activity::{Activities, State, WaitCondition};
use iface_environment::{
    Environments, FileEntry, Implementor, Interface, Parameter, Region, Signature, Target,
    TargetKind, ValueType,
};
use iface_object::{ObjectData, ObjectId, Objects};
use iface_platform::Locked;
use iface_stream::ProgramStreams;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Task {
    Statistics,
    Debug,
    Decimal,
    Batch,
    External,
}
pub const TASKS: [Task; 5] = [
    Task::Statistics,
    Task::Debug,
    Task::Decimal,
    Task::Batch,
    Task::External,
];
pub const ORIGINAL: &str = include_str!("debug-original.stream");
const CALLER: &str = ".entry e\n.interface scale (u64) -> (u64)\ne:\nmov r9,[input+0]\ncall scale (r9) -> (r10)\nmov [out+0],r10\nret";

impl Task {
    pub fn name(self) -> &'static str {
        match self {
            Self::Statistics => "statistics",
            Self::Debug => "debug",
            Self::Decimal => "decimal",
            Self::Batch => "batch",
            Self::External => "external",
        }
    }

    pub fn example(self) -> &'static str {
        match self {
            Self::Statistics => include_str!("statistics.stream"),
            Self::Debug => include_str!("debug.stream"),
            Self::Decimal => include_str!("decimal.stream"),
            Self::Batch => include_str!("batch.stream"),
            Self::External => include_str!("external.stream"),
        }
    }

    fn cases(self) -> Vec<Vec<File>> {
        match self {
            Self::Statistics => [b"8\n0\n3".as_slice(), b"9", b"4\n5\n6\n7\n"]
                .into_iter()
                .map(|bytes| {
                    let sum: u64 = bytes
                        .iter()
                        .filter(|b| b.is_ascii_digit())
                        .map(|b| u64::from(*b - b'0'))
                        .sum();
                    vec![
                        input("input", bytes),
                        input("size", &(bytes.len() as u64).to_le_bytes()),
                        output("out", &sum.to_le_bytes()),
                    ]
                })
                .collect(),
            Self::Debug => [(-5i64, 2i64), (12, -17), (i64::MIN, i64::MIN)]
                .into_iter()
                .map(|(a, b)| {
                    vec![
                        input("input", &[a.to_le_bytes(), b.to_le_bytes()].concat()),
                        output("out", &a.min(b).to_le_bytes()),
                    ]
                })
                .collect(),
            Self::Decimal => [0u64, 7, 80, 106, 255]
                .into_iter()
                .map(|n| {
                    vec![
                        input("input", &n.to_le_bytes()),
                        output("out", format!("{n:03}").as_bytes()),
                    ]
                })
                .collect(),
            Self::Batch => [
                (b"a:2\nb:4".as_slice(), b":9\n".as_slice()),
                (b"no delimiter\n", b"c::d\ne:f"),
            ]
            .into_iter()
            .map(|(left, right)| {
                let replace = |s: &[u8]| {
                    s.iter()
                        .map(|b| if *b == b':' { b',' } else { *b })
                        .collect::<Vec<u8>>()
                };
                vec![
                    input(
                        "sizes",
                        &[
                            (left.len() as u64).to_le_bytes(),
                            (right.len() as u64).to_le_bytes(),
                        ]
                        .concat(),
                    ),
                    input("left", left),
                    input("right", right),
                    output("left_out", &replace(left)),
                    output("right_out", &replace(right)),
                ]
            })
            .collect(),
            Self::External => [0u64, 14, u64::MAX]
                .into_iter()
                .map(|n| {
                    vec![
                        input("input", &n.to_le_bytes()),
                        output("out", &n.wrapping_mul(3).wrapping_add(1).to_le_bytes()),
                    ]
                })
                .collect(),
        }
    }
}

struct File {
    name: &'static str,
    initial: Vec<u8>,
    expected: Vec<u8>,
}
fn input(name: &'static str, bytes: &[u8]) -> File {
    File {
        name,
        initial: bytes.into(),
        expected: bytes.into(),
    }
}
fn output(name: &'static str, bytes: &[u8]) -> File {
    File {
        name,
        initial: vec![0xa5; bytes.len()],
        expected: bytes.into(),
    }
}

pub struct Rig<'a, L> {
    pub stream: &'a StreamRuntime<L>,
    pub env: &'a dyn Environments,
    pub objects: &'a dyn Objects,
    pub activities: &'a dyn Activities,
    pub owner: &'a ObjectId,
    pub cpu: u32,
}
fn issue(e: impl core::fmt::Debug) -> String {
    format!("{e:?}")
}

impl<L: Locked<StreamState> + Send + Sync> Rig<'_, L> {
    pub fn evaluate(&self, task: Task, source: &str) -> Result<usize, String> {
        let cases = task.cases();
        for (index, files) in cases.iter().enumerate() {
            self.case(task, source, files)
                .map_err(|err| format!("test {}: {err}", index + 1))?;
        }
        Ok(cases.len())
    }
    fn case(&self, task: Task, source: &str, files: &[File]) -> Result<(), String> {
        let env = self.env.create().map_err(issue)?;
        for file in files {
            let object = self
                .objects
                .create(
                    "environment-region",
                    ObjectData {
                        bytes: file.initial.clone(),
                        references: vec![],
                    },
                )
                .map_err(issue)?
                .id;
            let slot = self
                .env
                .declare(
                    &env,
                    file.name,
                    TargetKind::Region,
                    Some(&format!("/{}", file.name)),
                )
                .map_err(issue)?;
            self.env
                .bind(
                    &env,
                    slot,
                    Target::Region(Region {
                        object,
                        offset: 0,
                        length: file.initial.len() as u64,
                    }),
                )
                .map_err(issue)?;
        }
        // The caller discovers the missing command during execution. Its implementation
        // is submitted only after the original activity is waiting on that exact name.
        let external = task == Task::External;
        let (flow, _) = self.flow(&env, if external { CALLER } else { source })?;
        let id = self
            .stream
            .start(&flow, &env, self.owner, None)
            .map_err(issue)?;
        if external {
            if self.resume(&id)? != Progress::Waiting
                || self.activities.get(&id).map_err(issue)?.state
                    != State::Waiting(WaitCondition::Binding {
                        environment: env.clone(),
                        name: "scale".into(),
                    })
            {
                return Err("caller did not wait for scale".into());
            }
            let implementation = self.env.create().map_err(issue)?;
            let (callee, entry) = self.flow(&implementation, source)?;
            let slot = self.env.find(&env, "scale").map_err(issue)?;
            self.env
                .bind(
                    &env,
                    slot,
                    Target::Interface(Interface {
                        signature: Signature::new(
                            vec![Parameter::new("n", ValueType::U64)],
                            vec![ValueType::U64],
                        ),
                        implementor: Implementor::Stream {
                            flow: callee,
                            entry,
                            environment: implementation,
                        },
                    }),
                )
                .map_err(issue)?;
        }
        if self.resume(&id)? != Progress::Ended {
            let text = self.stream.describe(&id).map_err(issue)?;
            self.stream.end(&id).map_err(issue)?;
            return Err(text);
        }
        for file in files {
            let FileEntry::File(binding) = self
                .env
                .lookup_file(&env, &format!("/{}", file.name))
                .map_err(issue)?
            else {
                return Err(format!("missing file /{}", file.name));
            };
            let mut got = vec![0; file.expected.len()];
            self.env
                .read_region(&env, binding.slot, 0, &mut got)
                .map_err(issue)?;
            if got != file.expected {
                return Err(format!(
                    "output /{} expected {:?}, got {:?}",
                    file.name, file.expected, got
                ));
            }
        }
        Ok(())
    }
    fn flow(
        &self,
        env: &ObjectId,
        source: &str,
    ) -> Result<(ObjectId, iface_object::ContentHash), String> {
        let batch = self.stream.open_submission_batch().map_err(issue)?;
        let fragment = self.stream.submit_scoped(&batch, source, env).map_err(|e| match e {
            iface_stream::StreamError::InvalidFragment(d) => d,
            other => issue(other),
        })?;
        let flow = self.stream.create(fragment.hash, env).map_err(issue)?;
        // The entry runs with the exact edge table produced by stream.create.
        // Completing the outputs while suspended at an open exit is observable.
        Ok((flow, fragment.hash))
    }
    fn resume(&self, id: &ObjectId) -> Result<Progress, String> {
        let mut dispatch = true;
        for _ in 0..4096 {
            if dispatch && self.activities.next(self.cpu).as_ref().map(|a| &a.id) != Some(id) {
                return Err("activity was not ready".into());
            }
            match self.stream.step(id).map_err(issue)? {
                Progress::Yielded => dispatch = true,
                Progress::Continue | Progress::Boundary(_) => dispatch = false,
                other => return Ok(other),
            }
        }
        self.stream.end(id).map_err(issue)?;
        Err("execution exceeded 4096 stream steps".into())
    }
}
