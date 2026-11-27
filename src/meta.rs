//! Where a file's identity is remembered between runs.
//!
//! The scan asks an [`IdStore`] for a file's identity before hashing it and
//! hands the result back afterwards. The store here keeps an [`IdRecord`] in
//! an extended attribute on the file itself; `cache.rs` has the other one,
//! for files that cannot hold one.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::identity::Identity;

pub const ID_XATTR: &str = "user.crooksync.id";
const SELFTEST_XATTR: &str = "user.crooksync.selftest";

/// The record format this build reads and writes.
pub const VERSION: u32 = 1;

/// A stored identity, with the facts it was computed from. It is valid, and
/// the file need not be hashed again, only while those facts still hold;
/// after that it is stale.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdRecord {
    pub v: u32,
    pub size: u64,
    /// Whole seconds: filesystems disagree about finer precision, so a copy
    /// between two of them would otherwise always look modified.
    pub mtime: i64,
    /// Bytes hashed at each end when the hash was computed.
    pub sample: u64,
    pub hash: String,
}

impl IdRecord {
    pub fn new(file: &FileStat, sample: u64, id: &Identity) -> Self {
        Self {
            v: VERSION,
            size: file.size,
            mtime: file.mtime,
            sample,
            hash: id.hash.to_hex().to_string(),
        }
    }

    /// The stored identity, if it is still valid: this record describes
    /// `file` as it is now, hashed with `sample` bytes at each end. `None`
    /// for a stale record.
    pub fn identity_if_matches(&self, file: &FileStat, sample: u64) -> Option<Identity> {
        if self.v != VERSION
            || self.size != file.size
            || self.mtime != file.mtime
            || self.sample != sample
        {
            return None;
        }
        format!("{}:{}", self.size, self.hash).parse().ok()
    }
}

/// What a store needs to know about a file to find and trust its record.
#[derive(Debug, Clone, Copy)]
pub struct FileStat<'a> {
    pub path: &'a Path,
    /// The path below the library root, which is how a store that does not
    /// live on the files themselves tells them apart.
    pub relative: &'a Path,
    pub size: u64,
    pub mtime: i64,
}

pub trait IdStore: Sync {
    /// The identity recorded for `file`, if there is one and it is still
    /// valid. Anything else (no record, a stale or unreadable one) is `None`.
    fn get(&self, file: &FileStat) -> Option<Identity>;

    /// Records `id` for `file`. Returns `false` if the store kept what it
    /// already had because a newer version of the tool wrote it.
    fn put(&self, file: &FileStat, id: &Identity) -> io::Result<bool>;
}

/// Keeps each file's record in `user.crooksync.id` on the file.
pub struct XattrStore {
    /// The configured sample size; a record made with another is stale.
    pub sample: u64,
}

impl XattrStore {
    fn read(&self, path: &Path) -> Option<IdRecord> {
        let bytes = xattr::get(path, ID_XATTR).ok()??;
        serde_json::from_slice(&bytes).ok()
    }

    /// The format version of whatever is stored, read on its own because a
    /// newer format need not have any of the other fields.
    fn stored_version(&self, path: &Path) -> Option<u32> {
        #[derive(Deserialize)]
        struct Versioned {
            v: u32,
        }
        let bytes = xattr::get(path, ID_XATTR).ok()??;
        let Versioned { v } = serde_json::from_slice(&bytes).ok()?;
        Some(v)
    }
}

impl IdStore for XattrStore {
    fn get(&self, file: &FileStat) -> Option<Identity> {
        self.read(file.path)?.identity_if_matches(file, self.sample)
    }

    fn put(&self, file: &FileStat, id: &Identity) -> io::Result<bool> {
        if self.stored_version(file.path).is_some_and(|v| v > VERSION) {
            return Ok(false);
        }
        let record = IdRecord::new(file, self.sample, id);
        let json = serde_json::to_vec(&record).expect("a record is plain JSON");
        xattr::set(file.path, ID_XATTR, &json)?;
        Ok(true)
    }
}

/// Checks that `dir` can hold user xattrs by setting one, reading it back
/// and removing it.
pub fn xattr_self_test(dir: &Path) -> io::Result<()> {
    xattr::set(dir, SELFTEST_XATTR, b"1")?;
    let read = xattr::get(dir, SELFTEST_XATTR);
    xattr::remove(dir, SELFTEST_XATTR)?;
    match read? {
        Some(value) if value == b"1" => Ok(()),
        _ => Err(io::Error::other("the test xattr did not read back")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    const SAMPLE: u64 = 1000;

    /// A scratch folder under `target/`, which is on a real filesystem; the
    /// system temp folder may be one that refuses user xattrs.
    fn scratch() -> tempfile::TempDir {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        tempfile::tempdir_in(base).unwrap()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
        size: u64,
        mtime: i64,
        id: Identity,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = scratch();
            let path = dir.path().join("film.mkv");
            fs::write(&path, b"not really a film").unwrap();
            let meta = fs::metadata(&path).unwrap();
            let file = fs::File::open(&path).unwrap();
            let id = crate::identity::hash_file(&file, meta.len(), SAMPLE).unwrap();
            Self {
                _dir: dir,
                size: meta.len(),
                mtime: meta.mtime(),
                path,
                id,
            }
        }

        fn stat(&self) -> FileStat<'_> {
            FileStat {
                path: &self.path,
                relative: Path::new("film.mkv"),
                size: self.size,
                mtime: self.mtime,
            }
        }

        fn raw(&self) -> Option<String> {
            let bytes = xattr::get(&self.path, ID_XATTR).unwrap()?;
            Some(String::from_utf8(bytes).unwrap())
        }
    }

    #[test]
    fn a_record_round_trips_through_the_xattr() {
        let f = Fixture::new();
        let store = XattrStore { sample: SAMPLE };
        assert_eq!(store.get(&f.stat()), None);
        assert!(store.put(&f.stat(), &f.id).unwrap());
        assert_eq!(store.get(&f.stat()), Some(f.id));

        let expected = format!(
            r#"{{"v":1,"size":{},"mtime":{},"sample":1000,"hash":"{}"}}"#,
            f.size,
            f.mtime,
            f.id.hash.to_hex()
        );
        assert_eq!(f.raw().unwrap(), expected);
    }

    #[test]
    fn writing_the_xattr_leaves_mtime_alone() {
        let f = Fixture::new();
        let before = fs::metadata(&f.path).unwrap();
        XattrStore { sample: SAMPLE }.put(&f.stat(), &f.id).unwrap();
        let after = fs::metadata(&f.path).unwrap();
        assert_eq!(
            (after.mtime(), after.mtime_nsec()),
            (before.mtime(), before.mtime_nsec())
        );
    }

    #[test]
    fn each_stale_case_is_detected() {
        let f = Fixture::new();
        let store = XattrStore { sample: SAMPLE };
        store.put(&f.stat(), &f.id).unwrap();

        let resized = FileStat {
            size: f.size + 1,
            ..f.stat()
        };
        assert_eq!(store.get(&resized), None, "size changed");
        let touched = FileStat {
            mtime: f.mtime + 1,
            ..f.stat()
        };
        assert_eq!(store.get(&touched), None, "mtime changed");
        let resampled = XattrStore { sample: SAMPLE * 2 };
        assert_eq!(resampled.get(&f.stat()), None, "sample size changed");
        assert_eq!(store.get(&f.stat()), Some(f.id), "still valid as written");
    }

    #[test]
    fn an_unusable_record_counts_as_missing_and_is_replaced() {
        let f = Fixture::new();
        let store = XattrStore { sample: SAMPLE };
        let good = serde_json::to_value(IdRecord::new(&f.stat(), SAMPLE, &f.id)).unwrap();
        let with = |key: &str, value: serde_json::Value| {
            let mut record = good.clone();
            record[key] = value;
            record.to_string()
        };
        for bad in [
            "".to_string(),
            "not json".to_string(),
            r#"{"v":1}"#.to_string(),
            with("v", 0.into()),
            with("hash", "abc".into()),
            with("hash", "Z".repeat(64).into()),
        ] {
            xattr::set(&f.path, ID_XATTR, bad.as_bytes()).unwrap();
            assert_eq!(store.get(&f.stat()), None, "{bad}");
        }
        assert!(store.put(&f.stat(), &f.id).unwrap());
        assert_eq!(store.get(&f.stat()), Some(f.id));
    }

    #[test]
    fn a_record_from_a_newer_version_is_never_overwritten() {
        let f = Fixture::new();
        let store = XattrStore { sample: SAMPLE };
        let mut newer = serde_json::to_value(IdRecord::new(&f.stat(), SAMPLE, &f.id)).unwrap();
        newer["v"] = 2.into();
        newer["extra"] = "kept".into();
        let newer = newer.to_string();
        xattr::set(&f.path, ID_XATTR, newer.as_bytes()).unwrap();

        assert_eq!(store.get(&f.stat()), None, "not trusted by this version");
        assert!(!store.put(&f.stat(), &f.id).unwrap());
        assert_eq!(f.raw().unwrap(), newer);

        // A newer format may share nothing with this one but the version.
        let reshaped = r#"{"v":3,"ids":[]}"#;
        xattr::set(&f.path, ID_XATTR, reshaped.as_bytes()).unwrap();
        assert_eq!(store.get(&f.stat()), None);
        assert!(!store.put(&f.stat(), &f.id).unwrap());
        assert_eq!(f.raw().unwrap(), reshaped);
    }

    #[test]
    fn put_fails_on_a_file_that_cannot_take_xattrs() {
        let f = Fixture::new();
        let gone = FileStat {
            path: Path::new("/no/such/file"),
            ..f.stat()
        };
        let store = XattrStore { sample: SAMPLE };
        assert_eq!(store.get(&gone), None);
        assert!(store.put(&gone, &f.id).is_err());
    }

    #[test]
    fn self_test_passes_and_cleans_up() {
        let dir = scratch();
        xattr_self_test(dir.path()).unwrap();
        assert_eq!(xattr::list(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn self_test_fails_where_xattrs_cannot_be_written() {
        assert!(xattr_self_test(Path::new("/proc")).is_err());
        assert!(xattr_self_test(Path::new("/no/such/dir")).is_err());
    }
}
