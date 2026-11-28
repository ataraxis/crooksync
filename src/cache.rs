//! Identities kept in a SQLite file on this machine, for a library whose
//! files cannot hold extended attributes (an exFAT drive, a read-only
//! mount). Nothing is written to such a library.
//!
//! One table, `files`, maps a file's volume and its path on that volume,
//! with the size, mtime and sample size it was hashed at, to the hash. The
//! volume is the filesystem's own ID (see `volume.rs`), so a drive is
//! recognised wherever it is mounted, and a file is never taken for another
//! one at the same path on another drive. A file on a volume with no ID is
//! not cached at all.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::identity::Identity;
use crate::meta::{FileStat, IdRecord, IdStore};
use crate::volume::{Locate, Locator, VolumePath};

/// The schema this build reads and writes, kept in `PRAGMA user_version`.
/// Bumped only when an older build could no longer read the file
/// correctly; additions an older build can ignore (a new table, index or
/// nullable column) do not change it.
const SCHEMA: u32 = 2;

pub struct CacheStore {
    /// `None` when opened read-only and there is no file yet: every lookup
    /// misses. Hashing runs on several threads, hence the lock.
    db: Option<Mutex<Connection>>,
    sample: u64,
    /// Finds a file's volume and its path there.
    locator: Box<dyn Locate>,
}

impl CacheStore {
    /// Opens the cache at `path`. With `writable`, the file and its folder
    /// are created if missing. Without, nothing is created or changed, in
    /// the state folder either; a cache that cannot be read that way is
    /// reported and left out, since a read-only run stores nothing in it
    /// anyway.
    pub fn open(path: &Path, sample: u64, writable: bool) -> Result<Self> {
        let context = || format!("cannot open the identity cache {}", path.display());
        let db = if writable {
            Some(open_writable(path).with_context(context)?)
        } else if !path.exists() {
            None
        } else {
            match open_read_only(path).with_context(context) {
                Ok(db) => Some(db),
                Err(err) => {
                    eprintln!("{err:#}; this read-only run goes without it");
                    None
                }
            }
        };
        Ok(Self {
            db: db.map(Mutex::new),
            sample,
            locator: Box::new(Locator::default()),
        })
    }

    fn read(&self, at: &VolumePath) -> rusqlite::Result<Option<IdRecord>> {
        let Some(db) = &self.db else {
            return Ok(None);
        };
        let db = db.lock().expect("no query panics");
        db.query_row(
            "SELECT size, mtime, sample, hash FROM files WHERE volume = ?1 AND path = ?2",
            [&at.volume, &at.path],
            |row| {
                Ok(IdRecord {
                    v: crate::meta::VERSION,
                    size: row.get::<_, i64>(0)? as u64,
                    mtime: row.get(1)?,
                    sample: row.get::<_, i64>(2)? as u64,
                    hash: row.get(3)?,
                })
            },
        )
        .optional()
    }
}

/// The file's schema: 0 for a new file. A newer one is refused.
fn schema(db: &Connection) -> Result<u32> {
    let found: u32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if found > SCHEMA {
        bail!("it was written by a newer crooksync (schema {found}, this build knows {SCHEMA})");
    }
    Ok(found)
}

fn open_writable(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let db = Connection::open(path)?;
    let found = schema(&db)?;
    // Each identity is committed as it is stored, so an interrupted scan
    // keeps what it had hashed. A rollback journal, not a write-ahead log:
    // a file in that mode cannot be read without writing beside it.
    db.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    if found < SCHEMA {
        // Schema 1 did not record the volume, so its rows cannot be told
        // apart and are not carried over.
        db.execute_batch("DROP TABLE IF EXISTS files")?;
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS files (
             volume TEXT NOT NULL,
             path   TEXT NOT NULL,
             size   INTEGER NOT NULL,
             mtime  INTEGER NOT NULL,
             sample INTEGER NOT NULL,
             hash   TEXT NOT NULL,
             PRIMARY KEY (volume, path)
         ) WITHOUT ROWID;",
    )?;
    db.pragma_update(None, "user_version", SCHEMA)?;
    Ok(db)
}

fn open_read_only(path: &Path) -> Result<Connection> {
    // Bytes 18 and 19 of a SQLite file are 2 when it is in write-ahead-log
    // mode, and reading such a file creates two more files beside it.
    let mut header = [0u8; 20];
    let read = File::open(path)?.read(&mut header)?;
    if read == header.len() && header[18..20].contains(&2) {
        bail!("it is in write-ahead-log mode; a scan without --read-only converts it");
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let found = schema(&db)?;
    if found != 0 && found < SCHEMA {
        bail!("it has an older layout (schema {found}); a scan without --read-only replaces it");
    }
    Ok(db)
}

impl IdStore for CacheStore {
    fn get(&self, file: &FileStat) -> Option<Identity> {
        // A cache that cannot be read is only a miss: the file is hashed.
        let record = self.read(&self.locator.locate(file)?).ok()??;
        record.identity_if_matches(file, self.sample)
    }

    fn put(&self, file: &FileStat, id: &Identity) -> io::Result<bool> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| io::Error::other("the identity cache is not open for writing"))?;
        let at = self.locator.locate(file).ok_or_else(|| {
            io::Error::other("the file's volume has no ID, or its name is not valid UTF-8")
        })?;
        let db = db.lock().expect("no query panics");
        db.execute(
            "INSERT OR REPLACE INTO files (volume, path, size, mtime, sample, hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                at.volume,
                at.path,
                file.size as i64,
                file.mtime,
                self.sample as i64,
                id.hash.to_hex().to_string(),
            ],
        )
        .map_err(io::Error::other)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const SAMPLE: u64 = 1000;

    /// A file on volume `vol1`; nothing in these tests is on disk.
    fn stat(path: &str, size: u64, mtime: i64) -> FileStat<'_> {
        FileStat {
            path: Path::new(path),
            dev: 1,
            size,
            mtime,
        }
    }

    /// Takes a file's device number for its volume, and its path as it
    /// stands.
    struct ByDevice;

    impl Locate for ByDevice {
        fn locate(&self, file: &FileStat) -> Option<VolumePath> {
            Some(VolumePath {
                volume: format!("vol{}", file.dev),
                path: file.path.to_str()?.to_string(),
            })
        }
    }

    /// For a volume with no ID.
    struct Nowhere;

    impl Locate for Nowhere {
        fn locate(&self, _: &FileStat) -> Option<VolumePath> {
            None
        }
    }

    /// A cache over files that are not on disk, located by `ByDevice`.
    fn open(path: &Path, sample: u64, writable: bool) -> Result<CacheStore> {
        let mut store = CacheStore::open(path, sample, writable)?;
        store.locator = Box::new(ByDevice);
        Ok(store)
    }

    fn id(size: u64) -> Identity {
        Identity {
            size,
            hash: blake3::hash(b"x"),
        }
    }

    #[test]
    fn an_identity_round_trips_and_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/crook.sqlite");
        let film = stat("Films/Alien (1979).mkv", 5000, 100);

        let store = open(&path, SAMPLE, true).unwrap();
        assert_eq!(store.get(&film), None);
        assert!(store.put(&film, &id(5000)).unwrap());
        assert_eq!(store.get(&film), Some(id(5000)));
        drop(store);

        let store = open(&path, SAMPLE, false).unwrap();
        assert_eq!(store.get(&film), Some(id(5000)));
        assert!(store.put(&film, &id(5000)).is_err(), "opened read-only");
    }

    #[test]
    fn a_changed_file_or_sample_size_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crook.sqlite");
        let store = open(&path, SAMPLE, true).unwrap();
        store.put(&stat("a.mkv", 5000, 100), &id(5000)).unwrap();

        assert_eq!(store.get(&stat("a.mkv", 5001, 100)), None);
        assert_eq!(store.get(&stat("a.mkv", 5000, 101)), None);
        assert_eq!(store.get(&stat("b.mkv", 5000, 100)), None);
        let other_sample = open(&path, SAMPLE + 1, true).unwrap();
        assert_eq!(other_sample.get(&stat("a.mkv", 5000, 100)), None);

        // Storing again replaces the stale row.
        store.put(&stat("a.mkv", 5001, 100), &id(5001)).unwrap();
        assert_eq!(store.get(&stat("a.mkv", 5001, 100)), Some(id(5001)));
    }

    #[test]
    fn read_only_without_a_file_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/crook.sqlite");
        let store = open(&path, SAMPLE, false).unwrap();
        assert_eq!(store.get(&stat("a.mkv", 5000, 100)), None);
        assert!(!dir.path().join("state").exists());
    }

    #[test]
    fn a_cache_from_a_newer_version_is_refused_for_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crook.sqlite");
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "user_version", SCHEMA + 1).unwrap();
        drop(db);
        let err = open(&path, SAMPLE, true).err().unwrap();
        assert!(format!("{err:#}").contains("newer crooksync"), "{err:#}");
        // Read-only, it is only left out.
        let store = open(&path, SAMPLE, false).unwrap();
        assert!(store.db.is_none());
    }

    fn listing(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn reading_creates_no_files_beside_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crook.sqlite");
        let film = stat("a.mkv", 5000, 100);
        open(&path, SAMPLE, true)
            .unwrap()
            .put(&film, &id(5000))
            .unwrap();
        let before = listing(dir.path());
        assert_eq!(before, ["crook.sqlite"]);

        let store = open(&path, SAMPLE, false).unwrap();
        assert_eq!(store.get(&film), Some(id(5000)));
        assert_eq!(listing(dir.path()), before);
    }

    #[test]
    fn a_write_ahead_log_cache_is_left_out_of_a_read_only_run_and_converted_by_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crook.sqlite");
        let film = stat("a.mkv", 5000, 100);
        let store = open(&path, SAMPLE, true).unwrap();
        store.put(&film, &id(5000)).unwrap();
        let db = store.db.unwrap().into_inner().unwrap();
        db.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        drop(db);
        let before = listing(dir.path());

        let store = open(&path, SAMPLE, false).unwrap();
        assert!(store.db.is_none());
        assert_eq!(listing(dir.path()), before);

        drop(open(&path, SAMPLE, true).unwrap());
        let store = open(&path, SAMPLE, false).unwrap();
        assert_eq!(store.get(&film), Some(id(5000)));
        assert_eq!(listing(dir.path()), ["crook.sqlite"]);
    }

    #[test]
    fn the_same_path_on_another_volume_is_another_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir.path().join("crook.sqlite"), SAMPLE, true).unwrap();
        let here = stat("/f.mkv", 5000, 100);
        let there = FileStat { dev: 2, ..here };
        store.put(&here, &id(5000)).unwrap();
        assert_eq!(store.get(&there), None);

        let other = Identity {
            size: 5000,
            hash: blake3::hash(b"y"),
        };
        store.put(&there, &other).unwrap();
        assert_eq!(store.get(&here), Some(id(5000)));
        assert_eq!(store.get(&there), Some(other));
    }

    #[test]
    fn a_file_on_a_volume_without_an_id_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(&dir.path().join("crook.sqlite"), SAMPLE, true).unwrap();
        store.locator = Box::new(Nowhere);
        let film = stat("/f.mkv", 5000, 100);
        assert!(store.put(&film, &id(5000)).is_err());
        assert_eq!(store.get(&film), None);
    }

    #[test]
    fn rows_from_before_volumes_were_recorded_are_not_carried_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crook.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE files (path TEXT PRIMARY KEY, size INTEGER NOT NULL,
                 mtime INTEGER NOT NULL, sample INTEGER NOT NULL, hash TEXT NOT NULL
             ) WITHOUT ROWID;
             INSERT INTO files VALUES ('/f.mkv', 5000, 100, 1000, 'abc');
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(db);
        let film = stat("/f.mkv", 5000, 100);

        // Read-only, it is left out and left alone.
        let store = open(&path, SAMPLE, false).unwrap();
        assert!(store.db.is_none());

        let store = open(&path, SAMPLE, true).unwrap();
        assert_eq!(store.get(&film), None);
        store.put(&film, &id(5000)).unwrap();
        assert_eq!(store.get(&film), Some(id(5000)));
    }
}
