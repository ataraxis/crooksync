//! The identity cache end to end: a peer whose files cannot hold extended
//! attributes is scanned without anything being written to it.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

const ID_XATTR: &str = "user.crooksync.id";
const FILMS: [&str; 2] = ["Alien (1979).mkv", "Series/Show/S01E01.mkv"];

/// A peer `crook` whose one root is `drive/`, with two films on it.
struct Peer {
    dir: TempDir,
    /// What the command is told about volumes, as `<id>:<mount point>`:
    /// the temp folder's own filesystem may have no ID. `None` for a drive
    /// whose volume cannot be identified.
    volume: RefCell<Option<String>>,
}

impl Peer {
    /// `store` is the peer's setting in the config, or `None` to leave it
    /// out.
    fn new(store: Option<&str>) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let peer = Self {
            dir,
            volume: RefCell::new(None),
        };
        peer.write("drive/Alien (1979).mkv", 5000);
        peer.write("drive/Series/Show/S01E01.mkv", 1500);
        peer.configure("drive", store);
        peer
    }

    fn configure(&self, root: &str, store: Option<&str>) {
        let store = store.map_or(String::new(), |s| format!("store = {s:?}\n"));
        let config = format!(
            "[identity]\nsample_bytes = 1000\n[local]\nroots = [\"/\"]\n[peer.crook]\nroots = [{:?}]\n{store}",
            self.path(root),
        );
        fs::write(self.path("config.toml"), config).unwrap();
        self.mount("VOL1", root);
    }

    /// Says that the volume `id` is what is mounted at `root`.
    fn mount(&self, id: &str, root: &str) {
        let value = format!("{id}:{}", self.path(root).display());
        *self.volume.borrow_mut() = Some(value);
    }

    /// The command to run, with the config, state folder and volume set.
    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("crooksync").unwrap();
        command
            .env_remove("CROOKSYNC_CONFIG")
            .env_remove("CROOKSYNC_TEST_VOLUME")
            .env("XDG_STATE_HOME", self.path("state"))
            .arg("--config")
            .arg(self.path("config.toml"));
        if let Some(volume) = &*self.volume.borrow() {
            command.env("CROOKSYNC_TEST_VOLUME", volume);
        }
        command
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn write(&self, relative: &str, len: usize) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let seed = relative.len() as u8;
        let data: Vec<u8> = (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect();
        fs::write(path, data).unwrap();
    }

    /// Takes write permission off the drive's folders, which makes setting
    /// an extended attribute on them fail as it would on exFAT. Returns
    /// false where that does not work (running as root), so the test can
    /// be skipped.
    #[must_use]
    fn lock_drive(&self) -> bool {
        self.set_mode(0o555);
        let drive = self.path("drive");
        if xattr::set(&drive, "user.crooksync.test", b"").is_ok() {
            xattr::remove(&drive, "user.crooksync.test").unwrap();
            return false;
        }
        true
    }

    fn set_mode(&self, mode: u32) {
        for dir in ["drive", "drive/Series", "drive/Series/Show"] {
            let _ = fs::set_permissions(self.path(dir), fs::Permissions::from_mode(mode));
        }
    }

    /// Runs `scan --json` and returns the outcome of each file by path,
    /// the exit code and standard error.
    fn scan(&self, args: &[&str]) -> (BTreeMap<String, String>, i32, String) {
        let output = self
            .command()
            .args(["scan", "--json"])
            .args(args)
            .output()
            .unwrap();
        let outcomes = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| {
                let record: Value = serde_json::from_str(line).expect(line);
                let field = |name: &str| record[name].as_str().unwrap().to_string();
                (field("path"), field("outcome"))
            })
            .collect();
        let stderr = String::from_utf8(output.stderr).unwrap();
        (outcomes, output.status.code().unwrap(), stderr)
    }

    fn cache(&self, name: &str) -> PathBuf {
        self.path(&format!("state/crooksync/{name}.sqlite"))
    }

    /// Every path under the drive, and whether any file carries an
    /// identity attribute.
    fn drive_listing(&self, root: &str) -> Vec<PathBuf> {
        fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                assert_eq!(xattr::list(&path).unwrap().count(), 0, "{path:?}");
                if path.is_dir() {
                    walk(&path, found);
                }
                found.push(path);
            }
        }
        let mut found = Vec::new();
        walk(&self.path(root), &mut found);
        found.sort();
        found
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        // So the temp folder can be removed.
        self.set_mode(0o755);
    }
}

fn all(outcome: &str) -> BTreeMap<String, String> {
    FILMS
        .iter()
        .map(|path| (path.to_string(), outcome.to_string()))
        .collect()
}

#[test]
fn a_drive_without_xattrs_falls_back_to_the_cache() {
    let peer = Peer::new(None);
    if !peer.lock_drive() {
        return; // Running as root.
    }
    let before = peer.drive_listing("drive");

    let (outcomes, code, stderr) = peer.scan(&["crook"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("hashed"));
    assert!(
        stderr.contains("cannot hold extended attributes"),
        "{stderr}"
    );
    assert!(
        stderr.contains(peer.cache("crook").to_str().unwrap()),
        "{stderr}"
    );

    let (outcomes, code, stderr) = peer.scan(&["crook"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("cached"));

    // Nothing was added to the drive, and no file carries an attribute.
    assert_eq!(peer.drive_listing("drive"), before);
}

#[test]
fn store_cache_never_tries_the_drive() {
    // The drive could hold attributes; the setting says not to use them.
    let peer = Peer::new(Some("cache"));
    let before = peer.drive_listing("drive");

    let (outcomes, _, stderr) = peer.scan(&["crook"]);
    assert_eq!(outcomes, all("hashed"), "{stderr}");
    let (outcomes, _, stderr) = peer.scan(&["crook"]);
    assert_eq!(outcomes, all("cached"), "{stderr}");
    assert_eq!(peer.drive_listing("drive"), before);
    assert!(peer.cache("crook").exists());
}

#[test]
fn store_xattr_refuses_a_drive_without_them() {
    let peer = Peer::new(Some("xattr"));
    if !peer.lock_drive() {
        return; // Running as root.
    }
    let (outcomes, code, stderr) = peer.scan(&["crook"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(outcomes.is_empty());
    assert!(
        stderr.contains("cannot hold extended attributes"),
        "{stderr}"
    );
    assert!(stderr.contains("store = \"auto\""), "{stderr}");
    assert!(!peer.path("state").exists());
}

#[test]
fn auto_uses_xattrs_where_they_work() {
    let peer = Peer::new(None);
    let (outcomes, _, stderr) = peer.scan(&["crook"]);
    assert_eq!(outcomes, all("hashed"), "{stderr}");
    for film in FILMS {
        let path = peer.path("drive").join(film);
        assert!(xattr::get(path, ID_XATTR).unwrap().is_some(), "{film}");
    }
    assert!(!peer.path("state").exists());
}

#[test]
fn read_only_reads_the_cache_and_writes_nothing() {
    let peer = Peer::new(None);
    if !peer.lock_drive() {
        return; // Running as root.
    }

    // No cache yet: everything is hashed, and none is created.
    let (outcomes, code, stderr) = peer.scan(&["crook", "--read-only"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("hashed"));
    assert!(!peer.path("state").exists());

    peer.scan(&["crook"]);
    let (outcomes, _, stderr) = peer.scan(&["crook", "--read-only"]);
    assert_eq!(outcomes, all("cached"), "{stderr}");

    // A file that changed is hashed, and read-only leaves its row stale.
    peer.set_mode(0o755);
    peer.write("drive/Alien (1979).mkv", 6000);
    assert!(peer.lock_drive());
    for _ in 0..2 {
        let (outcomes, _, stderr) = peer.scan(&["crook", "--read-only"]);
        assert_eq!(outcomes["Alien (1979).mkv"], "hashed", "{stderr}");
        assert_eq!(outcomes["Series/Show/S01E01.mkv"], "cached", "{stderr}");
    }
    let (outcomes, _, _) = peer.scan(&["crook"]);
    assert_eq!(outcomes["Alien (1979).mkv"], "hashed");
    let (outcomes, _, _) = peer.scan(&["crook"]);
    assert_eq!(outcomes, all("cached"));
}

#[test]
fn read_only_finds_xattrs_even_when_a_cache_file_exists() {
    let peer = Peer::new(None);
    peer.scan(&["crook"]);
    // An unrelated run left a cache behind for this peer.
    fs::create_dir_all(peer.cache("crook").parent().unwrap()).unwrap();
    fs::write(peer.cache("crook"), b"").unwrap();

    let (outcomes, code, stderr) = peer.scan(&["crook", "--read-only"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("cached"));
}

#[test]
fn the_same_files_at_another_mount_point_are_cached() {
    let peer = Peer::new(Some("cache"));
    peer.scan(&["crook"]);

    // The drive comes back under another path. Renaming keeps each file's
    // size and mtime, as remounting does.
    fs::rename(peer.path("drive"), peer.path("drive2")).unwrap();
    peer.configure("drive2", Some("cache"));
    let (outcomes, code, stderr) = peer.scan(&["crook"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("cached"));
}

#[test]
fn a_folder_given_as_a_path_uses_the_shared_cache() {
    let peer = Peer::new(None);
    if !peer.lock_drive() {
        return; // Running as root.
    }
    let drive = peer.path("drive");
    let drive = drive.to_str().unwrap();

    let (outcomes, code, stderr) = peer.scan(&[drive]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("hashed"));
    assert!(peer.cache("_path").exists());
    assert!(!peer.cache("crook").exists());

    let (outcomes, _, stderr) = peer.scan(&[drive]);
    assert_eq!(outcomes, all("cached"), "{stderr}");
}

#[test]
fn a_read_only_rehash_does_not_open_the_cache() {
    let peer = Peer::new(None);
    // Not a database at all.
    fs::create_dir_all(peer.cache("crook").parent().unwrap()).unwrap();
    fs::write(
        peer.cache("crook"),
        b"not a database, and long enough to have a header",
    )
    .unwrap();

    let (outcomes, code, stderr) = peer.scan(&["crook", "--read-only", "--rehash"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("hashed"));
    assert_eq!(stderr.matches("identity cache").count(), 0, "{stderr}");

    // Without --rehash the cache is tried, found unusable, and left out.
    let (outcomes, code, stderr) = peer.scan(&["crook", "--read-only"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("hashed"));
    assert!(stderr.contains("goes without it"), "{stderr}");
}

/// Runs a scan of `crook` with the given state-folder variables, from the
/// drive itself.
fn scan_with_env(peer: &Peer, xdg: Option<&str>, home: Option<&str>) -> (i32, String) {
    let mut command = peer.command();
    command
        .env_remove("XDG_STATE_HOME")
        .env_remove("HOME")
        .current_dir(peer.path("drive"))
        .args(["scan", "crook"]);
    if let Some(xdg) = xdg {
        command.env("XDG_STATE_HOME", xdg);
    }
    if let Some(home) = home {
        command.env("HOME", home);
    }
    let output = command.output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn a_library_that_holds_xattrs_needs_no_state_folder() {
    for store in [None, Some("xattr")] {
        let peer = Peer::new(store);
        let (code, stderr) = scan_with_env(&peer, None, None);
        assert_eq!(code, 0, "{stderr}");
    }
    // The cache does need one.
    let peer = Peer::new(Some("cache"));
    let (code, stderr) = scan_with_env(&peer, None, None);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("XDG_STATE_HOME"), "{stderr}");
}

#[test]
fn a_relative_state_folder_is_ignored() {
    let peer = Peer::new(Some("cache"));
    let home = peer.path("home");
    let (code, stderr) = scan_with_env(&peer, Some("state"), home.to_str());
    assert_eq!(code, 0, "{stderr}");
    assert!(!peer.path("drive/state").exists());
    assert!(home.join(".local/state/crooksync/crook.sqlite").exists());
}

/// The identity of each file by path, from `scan --json`.
fn identities(peer: &Peer, args: &[&str]) -> BTreeMap<String, String> {
    let output = peer
        .command()
        .args(["scan", "--json"])
        .args(args)
        .output()
        .unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let record: Value = serde_json::from_str(line).unwrap();
            let field = |name: &str| record[name].as_str().unwrap().to_string();
            (format!("{}/{}", field("root"), field("path")), field("id"))
        })
        .collect()
}

#[test]
fn two_roots_with_the_same_file_name_are_kept_apart() {
    let peer = Peer::new(Some("cache"));
    // Same name, size and mtime below each root; different contents.
    fs::create_dir_all(peer.path("drive/a")).unwrap();
    fs::create_dir_all(peer.path("drive/b")).unwrap();
    fs::write(peer.path("drive/a/f.mkv"), b"aaaa").unwrap();
    fs::write(peer.path("drive/b/f.mkv"), b"bbbb").unwrap();
    let mtime = fs::metadata(peer.path("drive/a/f.mkv"))
        .unwrap()
        .modified()
        .unwrap();
    fs::File::open(peer.path("drive/b/f.mkv"))
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let config = format!(
        "[local]\nroots = [\"/\"]\n[peer.crook]\nroots = [{:?}, {:?}]\nstore = \"cache\"\n",
        peer.path("drive/a"),
        peer.path("drive/b"),
    );
    fs::write(peer.path("config.toml"), config).unwrap();

    for _ in 0..2 {
        let ids = identities(&peer, &["crook", "--jobs", "1"]);
        assert_eq!(ids.len(), 2);
        let mut distinct: Vec<_> = ids.values().collect();
        distinct.dedup();
        assert_eq!(distinct.len(), 2, "{ids:?}");
    }
}

#[test]
fn another_drive_at_the_same_mount_point_is_not_taken_for_the_first() {
    let peer = Peer::new(Some("cache"));
    peer.scan(&["crook"]);
    let (outcomes, _, _) = peer.scan(&["crook"]);
    assert_eq!(outcomes, all("cached"));

    // Same paths, sizes and mtimes, but the volume is another one.
    peer.mount("VOL2", "drive");
    let (outcomes, code, stderr) = peer.scan(&["crook"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("hashed"));

    // Each drive keeps its own rows.
    peer.mount("VOL1", "drive");
    let (outcomes, _, _) = peer.scan(&["crook"]);
    assert_eq!(outcomes, all("cached"));
}

#[test]
fn a_volume_without_an_id_is_refused_for_the_cache() {
    let peer = Peer::new(Some("cache"));
    *peer.volume.borrow_mut() = None;
    // A real ID would make this pass; the temp folder may well have one.
    if peer.scan(&["crook"]).1 == 0 {
        return;
    }
    let (_, code, stderr) = peer.scan(&["crook"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("volume"), "{stderr}");
    assert!(!peer.path("state").exists());

    // Read-only, nothing would be stored anyway.
    let (outcomes, code, stderr) = peer.scan(&["crook", "--read-only"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(outcomes, all("hashed"));
}
