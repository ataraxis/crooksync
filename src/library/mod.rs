//! A library is a set of folders holding one collection. Scanning one yields
//! a [`FileRecord`] per file, and nothing above this module touches the
//! files themselves, so a library reached another way (over SSH, later) can
//! stand in by producing the same records.

pub mod mounted;

use std::ops::Add;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::identity::Identity;

/// One file as the scan saw it. As JSON, one of these per line is the output
/// of `scan --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileRecord {
    /// Format version, 1.
    pub v: u32,
    pub library: String,
    pub root: String,
    /// Relative to `root`.
    pub path: String,
    pub size: u64,
    /// Whole seconds since the epoch.
    pub mtime: i64,
    pub dev: u64,
    pub ino: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Identity>,
    pub outcome: ScanOutcome,
    /// Why, for `error` and `unstable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl FileRecord {
    /// Where the file is, on the machine that scanned it. For a record that
    /// came from another machine this is a path there: something to show or
    /// send back, not to open.
    pub fn absolute_path(&self) -> PathBuf {
        Path::new(&self.root).join(&self.path)
    }
}

/// How the scan dealt with one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanOutcome {
    /// The stored identity was still valid; the file was not read.
    Cached,
    /// Hashed in this run.
    Hashed,
    /// Another path to an inode already reported. No identity of its own:
    /// it is joined to the other record by `dev` and `ino`.
    Link,
    /// Changed while it was being hashed. No identity.
    Unstable,
    /// Could not be read. No identity.
    Error,
}

#[derive(Debug, Clone, Copy)]
pub struct ScanOptions {
    /// Store nothing: identities are computed for this run only.
    pub read_only: bool,
    /// Hash every file, whatever is stored for it.
    pub rehash: bool,
    pub jobs: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScanSummary {
    pub cached: u64,
    pub hashed: u64,
    pub links: u64,
    pub unstable: u64,
    pub errors: u64,
    /// Files hashed whose identity could not be stored. They are still
    /// reported as hashed, and will be hashed again next time.
    pub store_failures: u64,
}

impl ScanSummary {
    pub fn files(&self) -> u64 {
        self.cached + self.hashed + self.links + self.unstable + self.errors
    }
}

impl Add for ScanSummary {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            cached: self.cached + other.cached,
            hashed: self.hashed + other.hashed,
            links: self.links + other.links,
            unstable: self.unstable + other.unstable,
            errors: self.errors + other.errors,
            store_failures: self.store_failures + other.store_failures,
        }
    }
}

pub trait Library {
    fn name(&self) -> &str;

    /// Fails unless the library can be scanned with these options: every
    /// root is there and, unless read-only, identities can be stored.
    fn check(&self, opts: &ScanOptions) -> Result<()>;

    /// Calls `sink` once per file, from several threads and in no fixed
    /// order. A file that cannot be read becomes a record, not a failure.
    fn scan(&self, opts: &ScanOptions, sink: &(dyn Fn(FileRecord) + Sync)) -> Result<ScanSummary>;
}
