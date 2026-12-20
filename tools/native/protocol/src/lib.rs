//! JSON v1 boundary, owned native values and activity-local capabilities.
//! Command policies and effects stay with their owners.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
use alloc::{collections::BTreeMap, rc::Rc, string::String, vec::Vec};
use core::num::NonZeroU32;
use serde::{Deserialize, Serialize};

mod children;
pub use children::{Child, ChildActivities, ChildError, ChildTask};

pub const VERSION: u8 = 1;
/// Total logical file bytes in an authorized native workspace. Not a
/// transport, allocation, per-file, stdio or resident-window budget.
pub const WORKSPACE_BYTES: usize = 16 * 1024 * 1024;
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub mode: u16,
    pub data_b64: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub v: u8,
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub stdin_b64: String,
    #[serde(default)]
    pub files: BTreeMap<String, File>,
    #[serde(default)]
    pub dirs: BTreeMap<String, u16>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub v: u8,
    pub status: i32,
    pub stdout_b64: String,
    pub stderr_b64: String,
    pub writes: BTreeMap<String, File>,
    pub mkdirs: BTreeMap<String, u16>,
    pub removes: Vec<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeFile {
    pub mode: u16,
    pub data: Vec<u8>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeRequest {
    pub v: u8,
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub stdin: Vec<u8>,
    pub files: BTreeMap<String, NativeFile>,
    pub dirs: BTreeMap<String, u16>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeResponse {
    pub v: u8,
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub writes: BTreeMap<String, NativeFile>,
    pub mkdirs: BTreeMap<String, u16>,
    pub removes: Vec<String>,
}
pub trait Pages {
    fn size(&self) -> u64;
    fn read_exact_at(&self, offset: u64, dest: &mut [u8]) -> Result<(), String>;
}
/// Private output of one command. Only the workspace bridge can publish it.
/// A producer can evict a completed file from its resident window, then
/// read its bytes through Pages without exposing it to another command.
pub trait FileOutput {
    /// Transfer a complete regular file at a canonical absolute path.
    /// Do not include the same path in NativeResponse. A staging failure
    /// aborts the transaction. Propagate it, without a second write path.
    fn stage(&self, path: &str, mode: u16, data: Vec<u8>) -> Result<Rc<dyn Pages>, String>;
    /// Withdraw a staged file before removing it or returning a replacement.
    fn discard(&self, path: &str) -> Result<(), String>;
}
pub trait Timer {
    fn now_ns(&self) -> u64;
    fn unix_seconds(&self) -> Option<i64> {
        None
    }
    fn wait_until_ns(&self, deadline: u64);
    /// An explicit ceiling, never an assertion of remaining free space.
    /// The owner rechecks live usage, path policy and pending reservations.
    fn workspace_bytes(&self) -> Option<usize> {
        None
    }
    /// Absolute monotonic execution deadline enforced by this scheduler.
    /// Ordinary clocks do not authorize running beyond a local step budget.
    fn execution_deadline_ns(&self) -> Option<u64> {
        None
    }
    /// Compatibility for packages using the original scheduler spelling.
    fn deadline_ns(&self) -> Option<u64> {
        self.execution_deadline_ns()
    }
    /// Cooperatively hand off the current carrier. Resume at this call
    /// site. Check Context::cancelled before and after yielding.
    fn yield_now(&self) {}
    /// A bounded, invocation-local sink. Without it the producer must keep
    /// its output resident. Nonzero exit or cancellation discards the set.
    fn file_output(&self) -> Option<Rc<dyn FileOutput>> {
        None
    }
    /// The existing scheduler view may also provide a scoped child
    /// table. This optional hook keeps Context literals and clocks
    /// source-compatible. A clock alone cannot start work.
    fn child_activities(&self) -> Option<&dyn ChildActivities> {
        None
    }
}
#[derive(Clone)]
pub struct Snapshot {
    pub path: String,
    pub mode: u16,
    pub pages: Rc<dyn Pages>,
}
#[derive(Clone)]
pub struct Context<'a> {
    pub cancelled: &'a dyn Fn() -> bool,
    pub timer: Option<&'a dyn Timer>,
    pub pid: Option<NonZeroU32>,
    pub snapshot: Option<Snapshot>,
}
impl Default for Context<'_> {
    fn default() -> Self {
        Self {
            cancelled: &|| false,
            timer: None,
            pid: None,
            snapshot: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Limit,
    Json,
    Version,
    Base64,
    Path,
    Mode,
}

/// Core v1 defaults. Owners with stricter JSON rules can deserialize their
/// boundary type separately and use the same bounded byte codec.
pub fn parse_request(bytes: &[u8], max_wire: usize) -> Result<Request, Error> {
    if bytes.len() > max_wire {
        return Err(Error::Limit);
    }
    let request: Request = serde_json::from_slice(bytes).map_err(|_| Error::Json)?;
    if request.v != VERSION {
        return Err(Error::Version);
    }
    Ok(request)
}
/// Padded RFC 4648. Check exact length before allocating a decoded buffer.
pub fn decode(encoded: &str, limit: usize) -> Result<Vec<u8>, Error> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    if !encoded.len().is_multiple_of(4) {
        return Err(Error::Base64);
    }
    let pad = if encoded.ends_with("==") {
        2
    } else {
        usize::from(encoded.ends_with('='))
    };
    let len = encoded.len() / 4 * 3 - pad;
    if len > limit {
        return Err(Error::Limit);
    }
    let mut bytes = alloc::vec![0;len];
    STANDARD
        .decode_slice(encoded, &mut bytes)
        .map_err(|_| Error::Base64)?;
    Ok(bytes)
}
pub fn encode(bytes: &[u8], limit: usize) -> Result<String, Error> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    if bytes.len() > limit {
        return Err(Error::Limit);
    }
    Ok(STANDARD.encode(bytes))
}
pub fn valid_mode(mode: u16) -> bool {
    mode <= 0o7777
}
pub fn valid_path(path: &str) -> bool {
    path == "/"
        || (path.len() <= 4096
            && !path.contains('\0')
            && path.strip_prefix('/').is_some_and(|p| {
                p.split('/')
                    .all(|part| !matches!(part, "" | "." | "..") && part.len() <= 255)
            }))
}
