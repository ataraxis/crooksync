//! The identity cache end to end: a peer whose files cannot hold extended
//! attributes is scanned without anything being written to it.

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
}

impl Peer {
    /// `store` is the peer's setting in the config, or `None` to leave it
    /// out.
    fn new(store: Option<&str>) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let peer = Self { dir };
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
    /// an extended attribute on them fail as it would on exFAT.
    fn lock_drive(&self) {
        self.set_mode(0o555);
    }

    fn set_mode(&self, mode: u32) {
        for dir in ["drive", "drive/Series", "drive/Series/Show"] {
            let _ = fs::set_permissions(self.path(dir), fs::Permissions::from_mode(mode));
        }
    }

    /// Runs `scan --json` and returns the outcome of each file by path,
    /// the exit code and standard error.
    fn scan(&self, args: &[&str]) -> (BTreeMap<String, String>, i32, String) {
        let output = Command::cargo_bin("crooksync")
            .unwrap()
            .env_remove("CROOKSYNC_CONFIG")
            .env("XDG_STATE_HOME", self.path("state"))
            .arg("--config")
            .arg(self.path("config.toml"))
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
    peer.lock_drive();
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
    peer.lock_drive();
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
    peer.lock_drive();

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
    peer.lock_drive();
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
    peer.lock_drive();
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
