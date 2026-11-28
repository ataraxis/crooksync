//! The per-machine TOML config: where it is found, what it holds, and how a
//! library named on the command line resolves to folders on disk.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Deserialize;

/// The name the local library goes by on the command line and in records.
pub const LOCAL: &str = "local";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub identity: IdentityConfig,
    #[serde(default)]
    pub scan: ScanConfig,
    pub local: LocalConfig,
    #[serde(default)]
    pub peer: BTreeMap<String, PeerConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct IdentityConfig {
    /// Bytes hashed at each end of a file.
    pub sample_bytes: u64,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            sample_bytes: 1024 * 1024,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ScanConfig {
    pub jobs: usize,
    /// Lowercase file extensions, without the dot, that get an identity.
    pub extensions: Vec<String>,
    /// Globs matched against a file's path relative to its root.
    pub ignore: Vec<String>,
}

impl Default for ScanConfig {
    fn default() -> Self {
        let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect();
        Self {
            jobs: 4,
            extensions: strings(&[
                "mkv", "mp4", "m4v", "avi", "mov", "wmv", "ts", "m2ts", "mpg", "webm", "srt",
                "ass", "ssa", "sub", "idx", "sup",
            ]),
            ignore: strings(&["**/@eaDir/**", "**/#recycle/**", "**/.crooksync-tmp-*"]),
        }
    }
}

impl ScanConfig {
    pub fn ignore_set(&self) -> Result<GlobSet> {
        let mut builder = GlobSetBuilder::new();
        for pattern in &self.ignore {
            let glob = Glob::new(pattern)
                .with_context(|| format!("scan.ignore: bad pattern {pattern:?}"))?;
            builder.add(glob);
        }
        Ok(builder.build()?)
    }
}

/// This machine's own library: the curated folders, and the inbox that
/// files synced from a peer land in.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalConfig {
    pub roots: Vec<PathBuf>,
    /// Scanned with the curated roots once it exists on disk.
    pub inbox: Option<PathBuf>,
}

/// Somebody else's library, as it is reachable from this machine.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    pub roots: Vec<PathBuf>,
    #[serde(default)]
    pub store: StoreSetting,
}

/// Where a library's identities are remembered between runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreSetting {
    /// Extended attributes if the library can hold them, else the cache.
    #[default]
    Auto,
    /// Extended attributes on the files; an error if they cannot be set.
    Xattr,
    /// The cache file on this machine; the library is never written to.
    Cache,
}

/// What a library named on the command line comes down to: a label and the
/// folders one run will walk.
#[derive(Debug, PartialEq)]
pub struct LibrarySpec {
    /// `local`, a peer's name, or the path of an unnamed library as it was
    /// typed.
    pub name: String,
    /// For the local library, the inbox follows the curated roots once it
    /// exists on disk.
    pub roots: Vec<PathBuf>,
    pub store: StoreSetting,
    /// Names the cache file a library other than the local one would use
    /// (see `cache_path_for`), whether or not it ends up using it.
    pub cache_name: Option<String>,
}

impl Config {
    /// Loads the config from `explicit`, else `$CROOKSYNC_CONFIG`, else
    /// `~/.config/crooksync/config.toml`.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let path = match explicit {
            Some(path) => path.to_path_buf(),
            None => default_path()?,
        };
        let text = fs::read_to_string(&path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid config {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Config = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.identity.sample_bytes == 0 {
            bail!("identity.sample_bytes must be greater than 0");
        }
        if self.scan.jobs == 0 {
            bail!("scan.jobs must be greater than 0");
        }
        for ext in &self.scan.extensions {
            if ext.is_empty() || ext.starts_with('.') || *ext != ext.to_lowercase() {
                bail!("scan.extensions: {ext:?} must be lowercase, without a leading dot");
            }
        }
        self.scan.ignore_set()?;
        let local_paths = self.local.roots.iter().chain(&self.local.inbox);
        check_paths(LOCAL, &self.local.roots, local_paths)?;
        for (name, peer) in &self.peer {
            // A slash is what tells a path from a name on the command line.
            if name.is_empty() || name == LOCAL || name.contains('/') {
                bail!("peer.{name:?}: a peer name cannot be empty, {LOCAL:?} or contain a slash");
            }
            check_paths(&format!("peer.{name}"), &peer.roots, peer.roots.iter())?;
        }
        Ok(())
    }

    /// Resolves a library named on the command line to the folders to walk.
    /// `library` is `local`, the name of a configured peer, or, when it
    /// contains a slash, the path of a folder to treat as an unnamed library
    /// with that one root.
    ///
    /// A root that is not a directory is an error, so an unmounted drive is
    /// never read as an empty library; a missing inbox is simply left out.
    pub fn resolve(&self, library: &str) -> Result<LibrarySpec> {
        let spec = if library == LOCAL {
            let inbox = self.local.inbox.iter().filter(|path| path.is_dir());
            LibrarySpec {
                name: LOCAL.to_string(),
                roots: self.local.roots.iter().chain(inbox).cloned().collect(),
                store: StoreSetting::Xattr,
                cache_name: None,
            }
        } else if library.contains('/') {
            // Files are listed under the real path: no `..`, symlinks
            // followed. The library itself keeps the name it was given. A
            // folder that is not there cannot be resolved, and is refused
            // below.
            let root = match fs::canonicalize(library) {
                Ok(root) => root,
                Err(_) => std::path::absolute(library)
                    .with_context(|| format!("bad library path {library:?}"))?,
            };
            LibrarySpec {
                name: library.to_string(),
                roots: vec![root],
                store: StoreSetting::Auto,
                // Folders named by path share one cache.
                cache_name: Some("_path".to_string()),
            }
        } else if let Some(peer) = self.peer.get(library) {
            LibrarySpec {
                name: library.to_string(),
                roots: peer.roots.clone(),
                store: peer.store,
                cache_name: Some(library.to_string()),
            }
        } else {
            let mut known = vec![LOCAL];
            known.extend(self.peer.keys().map(String::as_str));
            bail!(
                "unknown library {library:?} (configured: {}); a folder is given as a path with a slash, such as ./{library}",
                known.join(", ")
            );
        };
        for root in &spec.roots {
            if !root.is_dir() {
                bail!(
                    "library {}: root {} is not a directory",
                    spec.name,
                    root.display()
                );
            }
        }
        Ok(spec)
    }
}

fn check_paths<'a>(
    section: &str,
    roots: &[PathBuf],
    paths: impl Iterator<Item = &'a PathBuf>,
) -> Result<()> {
    if roots.is_empty() {
        bail!("{section}: roots must list at least one folder");
    }
    for path in paths {
        if !path.is_absolute() {
            bail!("{section}: {} is not an absolute path", path.display());
        }
    }
    Ok(())
}

fn default_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("CROOKSYNC_CONFIG").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let home = env::var_os("HOME").context("HOME is not set; pass --config")?;
    Ok(Path::new(&home).join(".config/crooksync/config.toml"))
}

/// `<name>.sqlite` under `$XDG_STATE_HOME/crooksync`, which defaults to
/// `~/.local/state/crooksync`. A relative `XDG_STATE_HOME` is ignored, as
/// the XDG specification says: it would put the cache wherever the command
/// happened to be run, which may be the drive that must not be written to.
pub fn cache_path_for(name: &str) -> Result<PathBuf> {
    let absolute = |var: &str| {
        env::var_os(var)
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
    };
    let state = match absolute("XDG_STATE_HOME") {
        Some(dir) => dir,
        None => absolute("HOME")
            .context("the identity cache has nowhere to go: neither XDG_STATE_HOME nor HOME is set to an absolute path")?
            .join(".local/state"),
    };
    Ok(state.join("crooksync").join(format!("{name}.sqlite")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../config.example.toml");

    fn error(text: &str) -> String {
        format!("{:#}", Config::parse(text).unwrap_err())
    }

    /// A config whose only content is `extra` and a valid `[local]`.
    fn with_local(extra: &str) -> String {
        format!("{extra}\n[local]\nroots = [\"/x\"]\n")
    }

    #[test]
    fn example_config_loads() {
        let config = Config::parse(EXAMPLE).unwrap();
        assert_eq!(config.identity.sample_bytes, 1_048_576);
        assert_eq!(config.local.roots.len(), 2);
        assert!(config.local.inbox.is_some());
        assert_eq!(config.peer["other"].roots.len(), 1);
        assert_eq!(config.peer["other"].store, StoreSetting::default());
    }

    #[test]
    fn example_config_spells_out_the_defaults() {
        let config = Config::parse(EXAMPLE).unwrap();
        let defaults = ScanConfig::default();
        assert_eq!(config.scan.jobs, defaults.jobs);
        assert_eq!(config.scan.extensions, defaults.extensions);
        assert_eq!(config.scan.ignore, defaults.ignore);
    }

    #[test]
    fn a_peer_store_setting() {
        let peer = |store: &str| {
            let text = with_local("") + &format!("[peer.a]\nroots = [\"/a\"]\n{store}");
            Config::parse(&text).map(|config| config.peer["a"].store)
        };
        assert_eq!(peer("").unwrap(), StoreSetting::Auto);
        assert_eq!(peer("store = \"xattr\"").unwrap(), StoreSetting::Xattr);
        assert_eq!(peer("store = \"cache\"").unwrap(), StoreSetting::Cache);
        let err = format!("{:#}", peer("store = \"sqlite\"").unwrap_err());
        assert!(err.contains("unknown variant"), "{err}");
        // The local library has no such setting.
        assert!(error("[local]\nroots = [\"/x\"]\nstore = \"cache\"\n").contains("unknown field"));
    }

    #[test]
    fn only_local_is_required() {
        let config = Config::parse(&with_local("")).unwrap();
        assert_eq!(config.identity.sample_bytes, 1_048_576);
        assert_eq!(config.scan.jobs, 4);
        assert!(config.peer.is_empty());
        assert!(error("").contains("missing field `local`"));
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(error(&with_local("[scan]\njob = 2")).contains("unknown field `job`"));
        assert!(error("[local]\nroot = [\"/x\"]\n").contains("unknown field `root`"));
        assert!(error(&with_local("[pear.a]")).contains("unknown field `pear`"));
        // Only the local library has an inbox.
        let peer_inbox = with_local("[peer.a]\nroots = [\"/y\"]\ninbox = \"/z\"");
        assert!(error(&peer_inbox).contains("unknown field `inbox`"));
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(error(&with_local("[identity]\nsample_bytes = 0")).contains("sample_bytes"));
        assert!(error(&with_local("[scan]\njobs = 0")).contains("scan.jobs"));
        assert!(error(&with_local("[scan]\nextensions = [\".MKV\"]")).contains("extensions"));
        assert!(error(&with_local("[scan]\nignore = [\"a{\"]")).contains("scan.ignore"));
        assert!(error("[local]\nroots = []\n").contains("local: roots must list"));
        assert!(error("[local]\nroots = [\"rel\"]\n").contains("not an absolute path"));
        assert!(error(&with_local("[peer.a]\nroots = []")).contains("peer.a: roots must list"));
        assert!(error(&with_local("[peer.a]\nroots = [\"rel\"]")).contains("not an absolute"));
        assert!(error(&with_local("[peer.local]\nroots = [\"/y\"]")).contains("peer name"));
        assert!(error(&with_local("[peer.\"a/b\"]\nroots = [\"/y\"]")).contains("peer name"));
    }

    #[test]
    fn resolve_local_peer_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let inbox = dir.path().join("inbox");
        let text = format!(
            "[local]\nroots = [{root:?}]\ninbox = {inbox:?}\n[peer.a]\nroots = [{root:?}]\n[peer.gone]\nroots = [\"/no/such/dir\"]\n"
        );
        let config = Config::parse(&text).unwrap();

        let local = config.resolve("local").unwrap();
        assert_eq!(local.name, "local");
        assert_eq!(local.roots, vec![root.clone()], "no inbox on disk yet");
        fs::create_dir(&inbox).unwrap();
        assert_eq!(
            config.resolve("local").unwrap().roots,
            vec![root.clone(), inbox.clone()]
        );

        let peer = config.resolve("a").unwrap();
        assert_eq!(
            (peer.name.as_str(), &peer.roots),
            ("a", &vec![root.clone()])
        );

        // Anything with a slash is a folder: an unnamed library of one root.
        let path = config.resolve(inbox.to_str().unwrap()).unwrap();
        assert_eq!(path.name, inbox.to_str().unwrap());
        assert_eq!(path.roots, vec![inbox.clone()]);
        let relative = config.resolve("./src").unwrap();
        assert!(relative.roots[0].is_absolute());
        // It is named as it was typed, and walked by its real path.
        assert_eq!(relative.name, "./src");
        assert!(relative.roots[0].ends_with("src"));

        let msg = |r: Result<LibrarySpec>| format!("{:#}", r.unwrap_err());
        assert!(msg(config.resolve("gone")).contains("is not a directory"));
        assert!(msg(config.resolve("/no/such/dir")).contains("is not a directory"));
        let unknown = msg(config.resolve("src"));
        assert!(
            unknown.contains("unknown library \"src\" (configured: local, a, gone)"),
            "{unknown}"
        );
        assert!(unknown.contains("./src"), "{unknown}");
    }
}
