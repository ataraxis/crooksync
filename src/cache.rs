//! Identities kept in a SQLite file on this machine, for a library whose
//! files cannot hold extended attributes (an exFAT drive, a read-only
//! mount). Nothing is written to such a library.
//!
//! One table, `files`, maps a path below the library root, with the size,
//! mtime and sample size it was hashed at, to the hash. Which drive the path
//! was on is not recorded: the same file met on a second drive is a hit, and
//! anything else at that path fails the size and mtime check and is hashed.

use std::io;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::identity::Identity;
use crate::meta::{FileStat, IdRecord, IdStore};

/// The schema this build reads and writes, kept in `PRAGMA user_version`.
/// Bumped only when an older build could no longer read the file
/// correctly; additions an older build can ignore (a new table, index or
/// nullable column) do not change it.
const SCHEMA: u32 = 1;

pub struct CacheStore {
    /// `None` when opened read-only and there is no file yet: every lookup
    /// misses. Hashing runs on several threads, hence the lock.
    db: Option<Mutex<Connection>>,
    sample: u64,
}

impl CacheStore {
    /// Opens the cache at `path`. With `writable`, the file and its folder
    /// are created if missing; without, nothing is created or changed.
    pub fn open(path: &Path, sample: u64, writable: bool) -> Result<Self> {
        let store = |db| Self { db, sample };
        if !writable && !path.exists() {
            return Ok(store(None));
        }
        let context = || format!("cannot open the identity cache {}", path.display());
        let db = if writable {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).with_context(context)?;
            }
            Connection::open(path)
        } else {
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        }
        .with_context(context)?;

        let found: u32 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .with_context(context)?;
        if found > SCHEMA {
            bail!(
                "the identity cache {} was written by a newer crooksync (schema {found}, this build knows {SCHEMA})",
                path.display()
            );
        }
        if writable {
            // Each identity is committed as it is stored, so an interrupted
            // scan keeps what it had hashed. The write-ahead log makes such
            // a commit cheap.
            db.pragma_update(None, "journal_mode", "WAL")
                .and_then(|()| db.pragma_update(None, "synchronous", "NORMAL"))
                .and_then(|()| {
                    db.execute_batch(
                        "CREATE TABLE IF NOT EXISTS files (
                             path   TEXT PRIMARY KEY,
                             size   INTEGER NOT NULL,
                             mtime  INTEGER NOT NULL,
                             sample INTEGER NOT NULL,
                             hash   TEXT NOT NULL
                         ) WITHOUT ROWID;",
                    )
                })
                .and_then(|()| db.pragma_update(None, "user_version", SCHEMA))
                .with_context(context)?;
        }
        Ok(store(Some(Mutex::new(db))))
    }

    fn read(&self, relative: &str) -> rusqlite::Result<Option<IdRecord>> {
        let Some(db) = &self.db else {
            return Ok(None);
        };
        let db = db.lock().expect("no query panics");
        db.query_row(
            "SELECT size, mtime, sample, hash FROM files WHERE path = ?1",
            [relative],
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

impl IdStore for CacheStore {
    fn get(&self, file: &FileStat) -> Option<Identity> {
        // A cache that cannot be read is only a miss: the file is hashed.
        let record = self.read(file.relative.to_str()?).ok()??;
        record.identity_if_matches(file, self.sample)
    }

    fn put(&self, file: &FileStat, id: &Identity) -> io::Result<bool> {
        let relative = file
            .relative
            .to_str()
            .ok_or_else(|| io::Error::other("file name is not valid UTF-8"))?;
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| io::Error::other("the identity cache is not open for writing"))?;
        let db = db.lock().expect("no query panics");
        db.execute(
            "INSERT OR REPLACE INTO files (path, size, mtime, sample, hash)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                relative,
                file.size as i64,
                file.mtime,
                self.sample as i64,
                id.hash.to_hex().as_str(),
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

    fn stat(relative: &str, size: u64, mtime: i64) -> FileStat<'_> {
        FileStat {
            path: Path::new("/nowhere"),
            relative: Path::new(relative),
            size,
            mtime,
        }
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

        let store = CacheStore::open(&path, SAMPLE, true).unwrap();
        assert_eq!(store.get(&film), None);
        assert!(store.put(&film, &id(5000)).unwrap());
        assert_eq!(store.get(&film), Some(id(5000)));
        drop(store);

        let store = CacheStore::open(&path, SAMPLE, false).unwrap();
        assert_eq!(store.get(&film), Some(id(5000)));
        assert!(store.put(&film, &id(5000)).is_err(), "opened read-only");
    }

    #[test]
    fn a_changed_file_or_sample_size_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crook.sqlite");
        let store = CacheStore::open(&path, SAMPLE, true).unwrap();
        store.put(&stat("a.mkv", 5000, 100), &id(5000)).unwrap();

        assert_eq!(store.get(&stat("a.mkv", 5001, 100)), None);
        assert_eq!(store.get(&stat("a.mkv", 5000, 101)), None);
        assert_eq!(store.get(&stat("b.mkv", 5000, 100)), None);
        let other_sample = CacheStore::open(&path, SAMPLE + 1, true).unwrap();
        assert_eq!(other_sample.get(&stat("a.mkv", 5000, 100)), None);

        // Storing again replaces the stale row.
        store.put(&stat("a.mkv", 5001, 100), &id(5001)).unwrap();
        assert_eq!(store.get(&stat("a.mkv", 5001, 100)), Some(id(5001)));
    }

    #[test]
    fn read_only_without_a_file_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/crook.sqlite");
        let store = CacheStore::open(&path, SAMPLE, false).unwrap();
        assert_eq!(store.get(&stat("a.mkv", 5000, 100)), None);
        assert!(!dir.path().join("state").exists());
    }

    #[test]
    fn a_cache_from_a_newer_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crook.sqlite");
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "user_version", SCHEMA + 1).unwrap();
        drop(db);
        for writable in [true, false] {
            let err = CacheStore::open(&path, SAMPLE, writable).err().unwrap();
            assert!(format!("{err:#}").contains("newer crooksync"), "{err:#}");
        }
    }
}
