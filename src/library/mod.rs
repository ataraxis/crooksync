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
    #[serde(flatten)]
    pub outcome: ScanOutcome,
}

impl FileRecord {
    pub fn failed(&self) -> bool {
        matches!(
            self.outcome,
            ScanOutcome::Error { .. } | ScanOutcome::Unstable { .. }
        )
    }

    /// Where the file is, on the machine that scanned it. For a record that
    /// came from another machine this is a path there: something to show or
    /// send back, not to open.
    pub fn absolute_path(&self) -> PathBuf {
        Path::new(&self.root).join(&self.path)
    }
}

/// How the scan dealt with one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "lowercase")]
pub enum ScanOutcome {
    /// The stored identity was still valid; the file was not read.
    Cached { id: Identity },
    /// Hashed in this run.
    Hashed { id: Identity },
    /// Another path to an inode already reported. No identity of its own:
    /// it is joined to the other record by `dev` and `ino`.
    Link,
    /// Changed while it was being hashed. No identity.
    Unstable { error: String },
    /// Could not be read. No identity.
    Error { error: String },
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
    fn increment_for(&mut self, outcome: &ScanOutcome) {
        match outcome {
            ScanOutcome::Cached { .. } => self.cached += 1,
            ScanOutcome::Hashed { .. } => self.hashed += 1,
            ScanOutcome::Link => self.links += 1,
            ScanOutcome::Unstable { .. } => self.unstable += 1,
            ScanOutcome::Error { .. } => self.errors += 1,
        }
    }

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

    /// Calls `sink` once per file, from several threads and in no fixed
    /// order. A file that cannot be read becomes a record, not a failure.
    fn scan(&self, sink: &(dyn Fn(FileRecord) + Sync)) -> Result<ScanSummary>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scan_records_round_trip_in_the_v1_format() {
        let id = Identity {
            size: 1,
            hash: blake3::hash(b"x"),
        }
        .to_string();
        for fields in [
            json!({"outcome": "cached", "id": id}),
            json!({"outcome": "hashed", "id": id}),
            json!({"outcome": "link"}),
            json!({"outcome": "unstable", "error": "file changed"}),
            json!({"outcome": "error", "error": "permission denied"}),
        ] {
            let mut expected = json!({
                "v": 1, "library": "local", "root": "/films", "path": "x.mkv",
                "size": 1, "mtime": 5, "dev": 2, "ino": 3
            });
            for (key, value) in fields.as_object().unwrap() {
                expected[key] = value.clone();
            }
            let record: FileRecord = serde_json::from_value(expected.clone()).unwrap();
            assert_eq!(serde_json::to_value(record).unwrap(), expected);
        }
    }
}
