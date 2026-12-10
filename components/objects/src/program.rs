use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use iface_kernel::CallContext;
use iface_object::{
    ContentHash, ObjectData, ObjectError, ObjectId, ObjectVersion, Objects, Reference,
    ReferenceKind, Version,
};
use iface_platform::Locked;
use iface_program::{Entry, Origin, Program, Programs};
use serde::{Deserialize, Serialize};

use crate::{Histories, MemoryType};

const KIND: &str = "program";

// The ordinary references in ObjectData carry the stream flow, source Agent
// and context, then predecessor ID (when present). Keep each ID in one place
// so generic object clients can inspect the same links as typed readers.
#[derive(Deserialize, Serialize)]
enum StoredEntry {
    Builtin(String),
    Stream([u8; 32]),
    Elf { image: [u8; 32], entry: u64 },
}

#[derive(Deserialize, Serialize)]
struct Metadata {
    format: u8,
    entry: StoredEntry,
    interfaces: Vec<String>,
    origin: Option<(Version, usize)>,
    previous: Option<Version>,
}

fn encode(program: Program) -> Result<ObjectData, ObjectError> {
    let mut references = Vec::new();
    let mut refer = |target| {
        references.push(Reference {
            kind: ReferenceKind::Ordinary,
            target,
        })
    };
    let entry = match program.entry {
        Entry::Builtin(name) => StoredEntry::Builtin(name),
        Entry::Stream { flow, fragment } => {
            refer(flow);
            StoredEntry::Stream(fragment.0)
        }
        Entry::Elf { image, entry } => StoredEntry::Elf {
            image: image.0,
            entry,
        },
    };
    let origin = program.origin.map(|source| {
        refer(source.agent);
        refer(source.context.id);
        (source.context.version, source.segment)
    });
    let previous = program.previous.map(|prior| {
        refer(prior.id);
        prior.version
    });
    let metadata = Metadata {
        format: 0,
        entry,
        interfaces: program.interfaces,
        origin,
        previous,
    };
    let bytes = postcard::to_allocvec(&metadata).map_err(|_| ObjectError::InvalidData)?;
    Ok(ObjectData { bytes, references })
}

fn decode(data: &ObjectData) -> Result<Program, ObjectError> {
    let (metadata, rest): (Metadata, _) =
        postcard::take_from_bytes(&data.bytes).map_err(|_| ObjectError::InvalidData)?;
    if metadata.format != 0 || !rest.is_empty() {
        return Err(ObjectError::InvalidData);
    }
    let mut references = data.references.iter();
    let mut target = || {
        references
            .next()
            .filter(|r| r.kind == ReferenceKind::Ordinary)
            .map(|r| r.target.clone())
            .ok_or(ObjectError::InvalidData)
    };
    let entry = match metadata.entry {
        StoredEntry::Builtin(name) => Entry::Builtin(name),
        StoredEntry::Stream(hash) => Entry::Stream {
            flow: target()?,
            fragment: ContentHash(hash),
        },
        StoredEntry::Elf { image, entry } => Entry::Elf {
            image: ContentHash(image),
            entry,
        },
    };
    let origin = match metadata.origin {
        Some((version, segment)) => Some(Origin {
            agent: target()?,
            context: ObjectVersion {
                id: target()?,
                version,
            },
            segment,
        }),
        None => None,
    };
    let previous = match metadata.previous {
        Some(version) => Some(ObjectVersion {
            id: target()?,
            version,
        }),
        None => None,
    };
    if references.next().is_some() {
        return Err(ObjectError::InvalidData);
    }
    Ok(Program {
        entry,
        interfaces: metadata.interfaces,
        origin,
        previous,
    })
}

fn validate(id: &ObjectId, current: Option<Version>, data: &ObjectData) -> Result<(), ObjectError> {
    match (current, decode(data)?.previous) {
        (None, None) => Ok(()),
        (Some(version), Some(parent)) if parent.version == version && &parent.id == id => Ok(()),
        _ => Err(ObjectError::Conflict),
    }
}

/// The assembly supplies the activity launcher. It receives the requested
/// version and its resolved entry after all registry locks have been released.
pub type LaunchProgram = dyn Fn(
        &CallContext,
        &ObjectVersion,
        &Program,
        &ObjectId,
        Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError>
    + Send
    + Sync;

pub struct ProgramRegistry {
    objects: Arc<dyn Objects>,
    launch: Arc<LaunchProgram>,
}

impl ProgramRegistry {
    pub fn install<L: Locked<Histories> + Send + Sync + 'static>(
        objects: Arc<dyn Objects>,
        launch: Arc<LaunchProgram>,
        lock: impl FnOnce(Histories) -> L,
    ) -> Result<Self, ObjectError> {
        objects.register(Box::new(MemoryType::validated(KIND, validate, lock)))?;
        Ok(Self { objects, launch })
    }
}

impl Programs for ProgramRegistry {
    fn register(&self, program: Program) -> Result<ObjectVersion, ObjectError> {
        let previous = program.previous.as_ref().map(|prior| prior.id.clone());
        let data = encode(program)?;
        match previous {
            None => self.objects.create(KIND, data),
            Some(id) if id.kind == KIND => {
                let version = self.objects.update(&id, data)?;
                Ok(ObjectVersion { id, version })
            }
            Some(_) => Err(ObjectError::InvalidData),
        }
    }

    fn read(&self, revision: &ObjectVersion) -> Result<Program, ObjectError> {
        if revision.id.kind != KIND {
            return Err(ObjectError::InvalidData);
        }
        decode(
            &self
                .objects
                .read(&revision.id, Some(revision.version))?
                .data,
        )
    }

    fn run(
        &self,
        caller: &CallContext,
        revision: &ObjectVersion,
        environment: &ObjectId,
        input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        (self.launch)(caller, revision, &self.read(revision)?, environment, input)
    }
}
