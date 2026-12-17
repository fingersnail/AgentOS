//! # graphitesql
//!
//! A pure, safe, `no_std`-capable Rust re-implementation of [SQLite].
//!
//! graphitesql is a single crate that reads and writes the **SQLite version 3
//! on-disk file format** and speaks a large subset of SQLite's SQL dialect. It
//! contains **no `unsafe`**, depends only on `core` + `alloc`, and is designed
//! to run anywhere from a server to a WebAssembly sandbox.
//!
//! ## Status
//!
//! graphitesql opens real SQLite databases, runs SQL (`SELECT` with joins,
//! aggregates, `GROUP BY`/`ORDER BY`/`LIMIT`; `CREATE TABLE`, `INSERT`,
//! `UPDATE`, `DELETE`; transactions), and **writes databases the real
//! `sqlite3` opens with `PRAGMA integrity_check = ok`**. It reads WAL-mode
//! databases (overlaying the `-wal`) through its VFS.
//!
//! ## Design goals
//!
//! * **File-format compatible.** A database created by SQLite must be readable
//!   and writable by graphitesql and vice-versa, byte for byte.
//! * **Safe.** This native edition uses core + alloc and forbids unsafe code.
//! * **Single crate.** The storage, B-tree, SQL and VM live here.
//!
//! The native edition omits FFI bindings. See the accompanying README.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

#[cfg(feature = "std")]
extern crate std;

pub mod collation;
pub mod error;
// Low-level implementation modules are `pub` only so the FFI binding modules
// (`capi`, `wasm`) and the test suite can reach them;
// they are NOT part of graphitesql's stable, SQLite-compatible public API. Mark
// them `#[doc(hidden)]` so they are excluded from the generated docs and from
// `cargo-semver-checks` — internal churn (e.g. a new field on `vtab::Fts5Tok`)
// must not force a version bump. The curated API is the crate-root re-exports
// below (`Connection`, `Value`, `Error`, the session/changeset types, …), plus
// `error`, `session`, and `vfs` (a documented custom-VFS extension point).
#[doc(hidden)]
pub mod util;

mod value;
pub use value::{
    Collation, SerialType, Text, Value, ValueRef, cmp_text, cmp_values, cmp_values_coll,
};

#[doc(hidden)]
pub mod btree;
#[doc(hidden)]
pub mod connection;
#[doc(hidden)]
pub mod format;
#[doc(hidden)]
pub mod func;

pub(crate) mod geopoly;
pub mod limits;
#[doc(hidden)]
pub mod pager;
#[doc(hidden)]
pub mod schema;
pub mod session;
#[doc(hidden)]
pub mod sql;
pub mod vfs;
/// The SQLite code generator + VDBE port (see the module docs).
#[doc(hidden)]
pub mod vm;
#[doc(hidden)]
pub mod vtab;

pub use collation::{Collations, CustomCollation, TextEncoding};
pub use connection::{
    AggregateFactory, AggregateFunction, Backup, BackupStep, Blob, Connection, Params, QueryResult,
    ScalarFunction, SharedCache, UpdateOp,
};
pub use error::{Error, Result};

/// The former home of the connection (`crate::connection`), of the built-in
/// functions (`crate::func`) and of the tree-walking executor, deleted when
/// the VM became the only engine. These aliases keep the old paths
/// compiling.
#[doc(hidden)]
pub mod exec {
    pub use crate::connection::*;
    pub use crate::func::{datetime, json};
    /// Former `exec::eval`.
    pub mod eval {
        pub use crate::connection::Params;
        pub use crate::func::ops::{format_real, to_text};
    }
}
pub use session::{Changeset, ConflictAction, ConflictType, Rebaser, Session};
pub use vtab::vm_carray::CArray;

/// The version of the SQLite file format graphitesql targets.
///
/// graphitesql reads and writes file-format version 3, which has been stable
/// and forward/backward compatible across every SQLite 3.x release.
pub const SQLITE_FILE_FORMAT: u32 = 3;

/// The SQLite release whose documented behavior graphitesql tracks as its
/// compatibility target. See `ATTRIBUTION.md`.
pub const TARGET_SQLITE_VERSION: &str = "3.55.0";

/// The value returned by the `sqlite_source_id()` SQL function.
///
/// SQLite reports the exact source-control identifier of its C build here, in a
/// `YYYY-MM-DD HH:MM:SS <hash>` shape. graphitesql is an independent
/// reimplementation with no SQLite source compiled in, so — like
/// [`TARGET_SQLITE_VERSION`] — this is graphitesql's own identifier in that
/// shape rather than an impersonation of a particular C build. Callers that log
/// or display the source id (many drivers fetch it at startup beside
/// `sqlite_version()`) get a well-formed string instead of an error.
pub const TARGET_SQLITE_SOURCE_ID: &str =
    "2025-01-01 00:00:00 graphitesql00000000000000000000000000000000000000";
