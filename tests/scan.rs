//! `scan` end to end: the real binary on small trees.
//!
//! The trees live under `target/`, which is on a real filesystem; the system
//! temp folder may be one that refuses user xattrs.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

const ID_XATTR: &str = "user.crooksync.id";

struct Tree {
    dir: TempDir,
}

impl Tree {
    /// A library root `lib/` with three films, and a config naming it as
    /// the local library with a small sample size.
    fn new() -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let tree = Self { dir };
        tree.write("lib/Alien (1979).mkv", 5000);
        tree.write("lib/Series/Show/S01E01.mkv", 1500);
        tree.write("lib/Series/Show/S01E01.srt", 40);
        let config = format!(
            "[identity]\nsample_bytes = 1000\n[local]\nroots = [{:?}]\ninbox = {:?}\n",
            tree.path("lib"),
            tree.path("inbox"),
        );
        fs::write(tree.path("config.toml"), config).unwrap();
        tree
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    /// Writes `len` bytes that depend on the name, so no two files match.
    fn write(&self, relative: &str, len: usize) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let seed = relative
            .bytes()
            .fold(7u8, |a, b| a.wrapping_mul(31).wrapping_add(b));
        let data: Vec<u8> = (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect();
        fs::write(path, data).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("crooksync").unwrap();
        cmd.env_remove("CROOKSYNC_CONFIG")
            .env("XDG_STATE_HOME", self.path("state"))
            .arg("--config")
            .arg(self.path("config.toml"))
            .args(args);
        cmd
    }

    /// Runs `scan --json` with extra arguments and returns the records by
    /// path, with the exit code and standard error.
    fn scan(&self, args: &[&str]) -> Scan {
        let output = self
            .command(&["scan", "--json"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let records = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| {
                let record: Value = serde_json::from_str(line).expect(line);
                (record["path"].as_str().unwrap().to_string(), record)
            })
            .collect();
        Scan {
            records,
            code: output.status.code().unwrap(),
            stderr,
        }
    }

    fn xattr(&self, relative: &str) -> Option<String> {
        let value = xattr::get(self.path(relative), ID_XATTR).unwrap()?;
        Some(String::from_utf8(value).unwrap())
    }
}

struct Scan {
    records: BTreeMap<String, Value>,
    code: i32,
    stderr: String,
}

impl Scan {
    /// Each path with its outcome, in path order.
    fn outcomes(&self) -> Vec<(&str, &str)> {
        self.records
            .iter()
            .map(|(path, record)| (path.as_str(), record["outcome"].as_str().unwrap()))
            .collect()
    }

    fn id(&self, path: &str) -> &str {
        self.records[path]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{path} has no id"))
    }
}

const FILMS: [&str; 3] = [
    "Alien (1979).mkv",
    "Series/Show/S01E01.mkv",
    "Series/Show/S01E01.srt",
];

fn all(outcome: &'static str) -> Vec<(&'static str, &'static str)> {
    FILMS.iter().map(|path| (*path, outcome)).collect()
}

#[test]
fn first_scan_hashes_and_the_second_reuses() {
    let tree = Tree::new();
    let first = tree.scan(&["local"]);
    assert_eq!(first.code, 0, "{}", first.stderr);
    assert_eq!(first.outcomes(), all("hashed"));
    assert!(
        first.stderr.contains("local: 3 files: 3 hashed, 0 cached"),
        "{}",
        first.stderr
    );

    let second = tree.scan(&["local"]);
    assert_eq!(second.outcomes(), all("cached"));
    for path in FILMS {
        assert_eq!(second.id(path), first.id(path));
    }
}

#[test]
fn a_record_has_every_documented_field() {
    let tree = Tree::new();
    let scan = tree.scan(&["local"]);
    let record = &scan.records["Alien (1979).mkv"];
    let meta = fs::metadata(tree.path("lib/Alien (1979).mkv")).unwrap();
    use std::os::unix::fs::MetadataExt;
    let id = record["id"].as_str().unwrap();
    assert_eq!(
        *record,
        serde_json::json!({
            "v": 1,
            "library": "local",
            "root": tree.path("lib").to_str().unwrap(),
            "path": "Alien (1979).mkv",
            "size": 5000,
            "mtime": meta.mtime(),
            "dev": meta.dev(),
            "ino": meta.ino(),
            "id": id,
            "outcome": "hashed",
        })
    );
    assert!(id.starts_with("5000:") && id.len() == 5 + 64, "{id}");

    // What is stored on the file is the same identity.
    let stored: Value = serde_json::from_str(&tree.xattr("lib/Alien (1979).mkv").unwrap()).unwrap();
    assert_eq!(format!("5000:{}", stored["hash"].as_str().unwrap()), id);
    assert_eq!(stored["sample"], 1000);
}

#[test]
fn without_json_nothing_is_printed_on_stdout() {
    let tree = Tree::new();
    let output = tree.command(&["scan", "local"]).output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("3 hashed")
    );
}

#[test]
fn a_touched_file_is_hashed_again() {
    let tree = Tree::new();
    tree.scan(&["local"]);
    let later = SystemTime::now() + Duration::from_secs(60);
    File::options()
        .write(true)
        .open(tree.path("lib/Alien (1979).mkv"))
        .unwrap()
        .set_modified(later)
        .unwrap();

    let scan = tree.scan(&["local"]);
    assert_eq!(
        scan.outcomes(),
        [
            ("Alien (1979).mkv", "hashed"),
            ("Series/Show/S01E01.mkv", "cached"),
            ("Series/Show/S01E01.srt", "cached"),
        ]
    );
    assert_eq!(tree.scan(&["local"]).outcomes(), all("cached"));
}

#[test]
fn rehash_ignores_what_is_stored() {
    let tree = Tree::new();
    tree.scan(&["local"]);
    assert_eq!(tree.scan(&["local", "--rehash"]).outcomes(), all("hashed"));
}

#[test]
fn a_hardlink_is_reported_as_a_link() {
    let tree = Tree::new();
    fs::hard_link(
        tree.path("lib/Alien (1979).mkv"),
        tree.path("lib/Zz copy.mkv"),
    )
    .unwrap();
    let scan = tree.scan(&["local"]);
    assert_eq!(scan.records["Alien (1979).mkv"]["outcome"], "hashed");
    let link = &scan.records["Zz copy.mkv"];
    assert_eq!(link["outcome"], "link");
    assert!(link.get("id").is_none());
    assert_eq!(link["ino"], scan.records["Alien (1979).mkv"]["ino"]);
    assert!(
        scan.stderr.contains("4 files: 3 hashed, 0 cached, 1 links"),
        "{}",
        scan.stderr
    );
}

#[test]
fn files_that_are_not_tracked_get_no_record() {
    let tree = Tree::new();
    tree.write("lib/notes.txt", 100);
    tree.write("lib/no extension", 100);
    tree.write("lib/@eaDir/Alien (1979).mkv/thumb.mkv", 100);
    tree.write("lib/Series/#recycle/old.mkv", 100);
    tree.write("lib/.crooksync-tmp-1234.mkv", 100);
    tree.write("lib/empty.mkv", 0);
    tree.write("lib/SHOUTING.MKV", 100);
    std::os::unix::fs::symlink(
        tree.path("lib/Alien (1979).mkv"),
        tree.path("lib/symlink.mkv"),
    )
    .unwrap();
    fs::create_dir(tree.path("lib/folder.mkv")).unwrap();

    let scan = tree.scan(&["local"]);
    assert_eq!(scan.code, 0, "{}", scan.stderr);
    let paths: Vec<&str> = scan.records.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            "Alien (1979).mkv",
            "SHOUTING.MKV",
            "Series/Show/S01E01.mkv",
            "Series/Show/S01E01.srt"
        ]
    );
    assert_eq!(tree.xattr("lib/notes.txt"), None);
}

#[test]
fn read_only_stores_nothing() {
    let tree = Tree::new();
    let scan = tree.scan(&["local", "--read-only"]);
    assert_eq!(scan.outcomes(), all("hashed"));
    for path in FILMS {
        assert!(scan.id(path).contains(':'));
        assert_eq!(tree.xattr(&format!("lib/{path}")), None);
    }
    assert!(xattr::list(tree.path("lib")).unwrap().next().is_none());
    assert_eq!(
        tree.scan(&["local", "--read-only"]).outcomes(),
        all("hashed")
    );
}

#[test]
fn a_path_is_scanned_instead_of_the_configured_roots() {
    let tree = Tree::new();
    tree.write("drive/Film.mp4", 3000);
    let drive = tree.path("drive");
    let scan = tree.scan(&[drive.to_str().unwrap()]);
    assert_eq!(scan.outcomes(), [("Film.mp4", "hashed")]);
    assert_eq!(scan.records["Film.mp4"]["library"], drive.to_str().unwrap());
    assert_eq!(tree.xattr("lib/Alien (1979).mkv"), None);
}

#[test]
fn the_inbox_is_scanned_once_it_exists() {
    let tree = Tree::new();
    assert_eq!(tree.scan(&["local"]).records.len(), 3);

    tree.write("inbox/New Film.mkv", 2500);
    let scan = tree.scan(&["local"]);
    assert_eq!(scan.records.len(), 4);
    let record = &scan.records["New Film.mkv"];
    assert_eq!(record["outcome"], "hashed");
    assert_eq!(record["root"], tree.path("inbox").to_str().unwrap());
}

#[test]
fn a_record_from_a_newer_version_is_left_in_place() {
    let tree = Tree::new();
    let newer = r#"{"v":2,"future":true}"#;
    xattr::set(
        tree.path("lib/Alien (1979).mkv"),
        ID_XATTR,
        newer.as_bytes(),
    )
    .unwrap();
    for _ in 0..2 {
        let scan = tree.scan(&["local"]);
        assert_eq!(scan.code, 0, "{}", scan.stderr);
        assert_eq!(scan.records["Alien (1979).mkv"]["outcome"], "hashed");
        assert!(scan.id("Alien (1979).mkv").starts_with("5000:"));
        assert_eq!(tree.xattr("lib/Alien (1979).mkv").as_deref(), Some(newer));
    }
}

#[test]
fn an_unreadable_file_is_an_error_and_the_rest_are_scanned() {
    let tree = Tree::new();
    let locked = tree.path("lib/Series/Show/S01E01.mkv");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if File::open(&locked).is_ok() {
        return; // Running as root: nothing is unreadable.
    }

    let scan = tree.scan(&["local"]);
    assert_eq!(scan.code, 1, "{}", scan.stderr);
    assert_eq!(
        scan.outcomes(),
        [
            ("Alien (1979).mkv", "hashed"),
            ("Series/Show/S01E01.mkv", "error"),
            ("Series/Show/S01E01.srt", "hashed"),
        ]
    );
    let record = &scan.records["Series/Show/S01E01.mkv"];
    assert!(record.get("id").is_none());
    assert!(
        record["error"]
            .as_str()
            .unwrap()
            .contains("ermission denied")
    );
    assert!(
        scan.stderr.contains("S01E01.mkv: Permission denied"),
        "{}",
        scan.stderr
    );
    assert!(scan.stderr.contains("1 errors"), "{}", scan.stderr);
}

#[test]
fn an_unreadable_folder_is_an_error_and_the_rest_are_scanned() {
    let tree = Tree::new();
    let locked = tree.path("lib/Series/Show");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::read_dir(&locked).is_ok();
    let scan = tree.scan(&["local"]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        return; // Running as root.
    }

    assert_eq!(scan.code, 1, "{}", scan.stderr);
    assert_eq!(
        scan.outcomes(),
        [("Alien (1979).mkv", "hashed"), ("Series/Show", "error")]
    );
}

#[test]
fn a_local_root_that_cannot_hold_xattrs_is_fatal_unless_read_only() {
    let tree = Tree::new();
    // /proc refuses user xattrs everywhere. The local library never falls
    // back to the cache.
    fs::write(
        tree.path("config.toml"),
        "[local]\nroots = [\"/proc/self\"]\n",
    )
    .unwrap();
    let scan = tree.scan(&["local"]);
    assert_eq!(scan.code, 2, "{}", scan.stderr);
    assert!(scan.records.is_empty());
    assert!(
        scan.stderr.contains("cannot hold extended attributes"),
        "{}",
        scan.stderr
    );
    assert!(scan.stderr.contains("--read-only"), "{}", scan.stderr);

    let scan = tree.scan(&["local", "--read-only"]);
    assert_eq!(scan.code, 0, "{}", scan.stderr);
    assert!(!tree.path("state").exists());
}

#[test]
fn jobs_must_be_positive() {
    let tree = Tree::new();
    tree.command(&["scan", "local", "--jobs", "0"])
        .assert()
        .code(2);
    assert_eq!(
        tree.scan(&["local", "--jobs", "1"]).outcomes(),
        all("hashed")
    );
}
