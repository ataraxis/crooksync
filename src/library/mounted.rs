//! A library on a path of this machine, whose files this process opens
//! itself: the local folders, or a peer's drive plugged in here.

use std::collections::HashSet;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use globset::GlobSet;
use rayon::prelude::*;
use walkdir::WalkDir;

use super::{FileRecord, Library, ScanOptions, ScanOutcome, ScanSummary};
use crate::cache::CacheStore;
use crate::config::{Config, LibrarySpec, StoreSetting, cache_path_for};
use crate::identity::{Identity, hash_file};
use crate::meta::{FileStat, IdStore, XattrStore, xattr_self_test};
use crate::volume::Volume;

pub struct MountedLibrary {
    name: String,
    roots: Vec<PathBuf>,
    opts: ScanOptions,
    store: Box<dyn IdStore>,
    sample: u64,
    extensions: HashSet<String>,
    ignore: GlobSet,
}

impl MountedLibrary {
    /// Makes the library ready to scan with `opts`, which settles where
    /// its identities are kept. Fails if they cannot be kept where the
    /// config says.
    pub fn open(spec: LibrarySpec, config: &Config, opts: ScanOptions) -> Result<Self> {
        let sample = config.identity.sample_bytes;
        Ok(Self {
            store: choose_store(&spec, sample, &opts)?,
            opts,
            name: spec.name,
            roots: spec.roots,
            sample,
            extensions: config.scan.extensions.iter().cloned().collect(),
            ignore: config.scan.ignore_set()?,
        })
    }

    /// Whether a file at `relative` (below its root) is one the library
    /// tracks: a listed extension, and no ignore pattern matching.
    fn wanted(&self, relative: &Path) -> bool {
        let listed = relative
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| self.extensions.contains(&ext.to_lowercase()));
        listed && !self.ignore.is_match(relative)
    }

    /// Walks every root, in name order, and lists the files to look at. The
    /// first path found for an inode is the one that gets an identity; any
    /// later path to it is a link.
    fn candidates(&self) -> Vec<Candidate<'_>> {
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for root in &self.roots {
            for entry in WalkDir::new(root).sort_by_file_name() {
                let candidate = match entry {
                    Ok(entry) => {
                        let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
                        // Symlinks are not followed, so one never counts as
                        // a regular file here.
                        if !entry.file_type().is_file() || !self.wanted(relative) {
                            continue;
                        }
                        let path = entry.path().to_path_buf();
                        match entry.metadata() {
                            Ok(meta) if meta.len() == 0 => continue,
                            Ok(meta) if !seen.insert((meta.dev(), meta.ino())) => {
                                Candidate::link(root, path, meta)
                            }
                            Ok(meta) => Candidate::file(root, path, meta),
                            Err(err) => Candidate::failed(root, path, err.into()),
                        }
                    }
                    // A folder that could not be listed, most often.
                    Err(err) => {
                        let path = err.path().unwrap_or(root).to_path_buf();
                        Candidate::failed(root, path, err.into())
                    }
                };
                found.push(candidate);
            }
        }
        found
    }

    fn record(&self, candidate: &Candidate, outcome: ScanOutcome) -> FileRecord {
        let relative = candidate.relative();
        let meta = candidate.meta.as_ref();
        FileRecord {
            v: 1,
            library: self.name.clone(),
            root: candidate.root.display().to_string(),
            path: relative.display().to_string(),
            size: meta.map_or(0, Metadata::len),
            mtime: meta.map_or(0, MetadataExt::mtime),
            dev: meta.map_or(0, MetadataExt::dev),
            ino: meta.map_or(0, MetadataExt::ino),
            id: None,
            outcome,
            error: None,
        }
    }

    /// Turns one candidate into its record, hashing the file if nothing
    /// valid is stored for it.
    fn examine(&self, candidate: &Candidate) -> (FileRecord, ScanSummary) {
        let mut summary = ScanSummary::default();
        let failed = |outcome, message: String| FileRecord {
            error: Some(message),
            ..self.record(candidate, outcome)
        };

        let record = match (&candidate.kind, &candidate.meta) {
            (Kind::Failed(message), _) => failed(ScanOutcome::Error, message.clone()),
            (_, None) => failed(ScanOutcome::Error, "no metadata".to_string()),
            // A record's path is text. Lossy conversion would name a file
            // that does not exist, so such a file is reported, not scanned.
            _ if candidate.relative().to_str().is_none() => failed(
                ScanOutcome::Error,
                "file name is not valid UTF-8".to_string(),
            ),
            (Kind::Link, _) => self.record(candidate, ScanOutcome::Link),
            (Kind::File, Some(meta)) => {
                let stat = FileStat {
                    path: &candidate.path,
                    dev: meta.dev(),
                    size: meta.len(),
                    mtime: meta.mtime(),
                };
                let stored = if self.opts.rehash {
                    None
                } else {
                    self.store.get(&stat)
                };
                match stored {
                    Some(id) => FileRecord {
                        id: Some(id),
                        ..self.record(candidate, ScanOutcome::Cached)
                    },
                    None => match self.hash(&stat, meta) {
                        Ok(id) => {
                            if !self.opts.read_only
                                && let Err(err) = self.store.put(&stat, &id)
                            {
                                summary.store_failures += 1;
                                eprintln!(
                                    "crooksync: warning: cannot store the identity of {}: {err}",
                                    candidate.path.display()
                                );
                            }
                            FileRecord {
                                id: Some(id),
                                ..self.record(candidate, ScanOutcome::Hashed)
                            }
                        }
                        Err(Unhashed::Changed) => failed(
                            ScanOutcome::Unstable,
                            "size or mtime changed while hashing".to_string(),
                        ),
                        Err(Unhashed::Io(err)) => failed(ScanOutcome::Error, err.to_string()),
                    },
                }
            }
        };

        match record.outcome {
            ScanOutcome::Cached => summary.cached += 1,
            ScanOutcome::Hashed => summary.hashed += 1,
            ScanOutcome::Link => summary.links += 1,
            ScanOutcome::Unstable => summary.unstable += 1,
            ScanOutcome::Error => summary.errors += 1,
        }
        (record, summary)
    }

    /// Hashes a file, then checks it is still the file that was measured
    /// before hashing: a file being written to has no identity yet.
    fn hash(&self, stat: &FileStat, before: &Metadata) -> Result<Identity, Unhashed> {
        let file = File::open(stat.path)?;
        let id = match hash_file(&file, stat.size, self.sample) {
            Ok(id) => id,
            // Shorter than it was a moment ago.
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(Unhashed::Changed);
            }
            Err(err) => return Err(err.into()),
        };
        let after = file.metadata()?;
        let unchanged = after.len() == before.len()
            && after.mtime() == before.mtime()
            && after.mtime_nsec() == before.mtime_nsec();
        if unchanged {
            Ok(id)
        } else {
            Err(Unhashed::Changed)
        }
    }
}

impl Library for MountedLibrary {
    fn name(&self) -> &str {
        &self.name
    }

    fn scan(&self, sink: &(dyn Fn(FileRecord) + Sync)) -> Result<ScanSummary> {
        let candidates = self.candidates();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.opts.jobs)
            .build()
            .context("cannot start the scan threads")?;
        let summary = pool.install(|| {
            candidates
                .par_iter()
                .map(|candidate| {
                    let (record, summary) = self.examine(candidate);
                    sink(record);
                    summary
                })
                .reduce(ScanSummary::default, |a, b| a + b)
        });
        Ok(summary)
    }
}

/// Settles where a library's identities are kept. Extended attributes are
/// tried by setting one on each root, so nothing is decided by guessing at
/// the filesystem; that test is the only thing ever written to a library
/// that turns out not to hold them, and it fails without writing.
fn choose_store(spec: &LibrarySpec, sample: u64, opts: &ScanOptions) -> Result<Box<dyn IdStore>> {
    let writable = !opts.read_only;
    // Worked out only when the cache is used, so a library that keeps its
    // identities on its files needs no state folder.
    let cache_path = || {
        let name = spec
            .cache_name
            .as_deref()
            .expect("only the local library has no cache");
        cache_path_for(name)
    };
    let cache = || -> Result<Box<dyn IdStore>> {
        // The cache tells files apart by volume, so one that cannot be
        // identified is refused before anything is hashed for nothing.
        // Read-only, such a volume only has nothing in the cache.
        if writable {
            for root in &spec.roots {
                Volume::of(root).with_context(|| {
                    format!(
                        "library {}: identities for {} cannot be kept in the cache, which needs to know the volume (use --read-only to scan without storing them)",
                        spec.name,
                        root.display()
                    )
                })?;
            }
        }
        Ok(Box::new(CacheStore::open(
            &cache_path()?,
            sample,
            writable,
        )?))
    };
    let xattrs = || -> Box<dyn IdStore> { Box::new(XattrStore { sample }) };
    let test = || {
        spec.roots
            .iter()
            .try_for_each(|root| xattr_self_test(root).map_err(|err| (root, err)))
    };

    match spec.store {
        // Nothing is looked up and nothing is stored.
        _ if opts.read_only && opts.rehash => Ok(Box::new(NoStore)),
        StoreSetting::Cache => cache(),
        StoreSetting::Xattr => {
            if writable && let Err((root, err)) = test() {
                let hint = match spec.cache_name {
                    None => "use --read-only to scan without storing them",
                    Some(_) => {
                        "set store = \"auto\" or \"cache\" for this peer, or use --read-only"
                    }
                };
                return Err(err).with_context(|| {
                    format!(
                        "library {}: {} cannot hold extended attributes, so identities cannot be stored there ({hint})",
                        spec.name,
                        root.display()
                    )
                });
            }
            Ok(xattrs())
        }
        // Read-only, the test cannot be run, so both places are looked in.
        StoreSetting::Auto if opts.read_only => Ok(Box::new(EitherStore {
            first: xattrs(),
            second: cache()?,
        })),
        StoreSetting::Auto => match test() {
            Ok(()) => Ok(xattrs()),
            Err((root, err)) => {
                let store = cache()?;
                eprintln!(
                    "{}: {} cannot hold extended attributes ({err}); identities are kept in {}",
                    spec.name,
                    root.display(),
                    cache_path()?.display()
                );
                Ok(store)
            }
        },
    }
}

/// Looks in two stores, for a read-only scan that cannot find out which one
/// the library uses.
struct EitherStore {
    first: Box<dyn IdStore>,
    second: Box<dyn IdStore>,
}

impl IdStore for EitherStore {
    fn get(&self, file: &FileStat) -> Option<Identity> {
        self.first.get(file).or_else(|| self.second.get(file))
    }

    fn put(&self, _: &FileStat, _: &Identity) -> io::Result<bool> {
        Err(io::Error::other("a read-only scan stores nothing"))
    }
}

/// For a run that neither reads nor stores identities.
struct NoStore;

impl IdStore for NoStore {
    fn get(&self, _: &FileStat) -> Option<Identity> {
        None
    }

    fn put(&self, _: &FileStat, _: &Identity) -> io::Result<bool> {
        Err(io::Error::other("a read-only scan stores nothing"))
    }
}

/// A path the walk turned up, before anything is read from it.
struct Candidate<'a> {
    root: &'a Path,
    path: PathBuf,
    meta: Option<Metadata>,
    kind: Kind,
}

enum Kind {
    File,
    Link,
    /// Could not even be listed or measured.
    Failed(String),
}

impl<'a> Candidate<'a> {
    fn file(root: &'a Path, path: PathBuf, meta: Metadata) -> Self {
        Self {
            root,
            path,
            meta: Some(meta),
            kind: Kind::File,
        }
    }

    fn link(root: &'a Path, path: PathBuf, meta: Metadata) -> Self {
        Self {
            root,
            path,
            meta: Some(meta),
            kind: Kind::Link,
        }
    }

    fn failed(root: &'a Path, path: PathBuf, err: io::Error) -> Self {
        Self {
            root,
            path,
            meta: None,
            kind: Kind::Failed(err.to_string()),
        }
    }

    fn relative(&self) -> &Path {
        self.path.strip_prefix(self.root).unwrap_or(&self.path)
    }
}

enum Unhashed {
    Changed,
    Io(io::Error),
}

impl From<io::Error> for Unhashed {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
