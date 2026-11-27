//! `dupes` end to end: the real binary on two small libraries with a known
//! overlap.

use std::fs;
use std::path::PathBuf;
use std::process::Output;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

struct Trees {
    dir: TempDir,
}

impl Trees {
    /// `mine/` is the local library and `theirs/` is the peer `crook`.
    ///
    /// - Alien is on both sides, under different names.
    /// - Brazil is twice in `mine/`, as two files and as a hardlink, and
    ///   not in `theirs/`.
    /// - Each side has one film the other lacks.
    fn new() -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let trees = Self { dir };
        trees.write("mine/Alien (1979).mkv", b'a', 5000);
        trees.write("mine/Brazil (1985).mkv", b'b', 3000);
        trees.write("mine/copy/Brazil.mkv", b'b', 3000);
        fs::hard_link(
            trees.path("mine/Brazil (1985).mkv"),
            trees.path("mine/copy/Brazil link.mkv"),
        )
        .unwrap();
        trees.write("mine/Casablanca (1942).mkv", b'c', 2000);
        trees.write("theirs/films/alien.1979.mkv", b'a', 5000);
        trees.write("theirs/films/Dune (1984).mkv", b'd', 2000);
        let config = format!(
            "[identity]\nsample_bytes = 1000\n[local]\nroots = [{:?}]\n[peer.crook]\nroots = [{:?}]\n",
            trees.path("mine"),
            trees.path("theirs"),
        );
        fs::write(trees.path("config.toml"), config).unwrap();
        trees
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn shown(&self, relative: &str) -> String {
        self.path(relative).display().to_string()
    }

    /// Writes `len` bytes that depend only on `content`.
    fn write(&self, relative: &str, content: u8, len: usize) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let data: Vec<u8> = (0..len)
            .map(|i| content.wrapping_add((i % 251) as u8))
            .collect();
        fs::write(path, data).unwrap();
    }

    fn dupes(&self, args: &[&str]) -> Output {
        Command::cargo_bin("crooksync")
            .unwrap()
            .env_remove("CROOKSYNC_CONFIG")
            .env("XDG_STATE_HOME", self.path("state"))
            .arg("--config")
            .arg(self.path("config.toml"))
            .arg("dupes")
            .args(args)
            .output()
            .unwrap()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The paths of each file of each identity in a `--json` report.
fn files(stdout: &[u8]) -> Vec<Vec<(String, Vec<String>)>> {
    text(stdout)
        .lines()
        .map(|line| {
            let set: Value = serde_json::from_str(line).expect(line);
            set["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|file| {
                    let paths = file["paths"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| p.as_str().unwrap().to_string())
                        .collect();
                    (file["library"].as_str().unwrap().to_string(), paths)
                })
                .collect()
        })
        .collect()
}

#[test]
fn two_libraries_report_exactly_the_overlap() {
    let trees = Trees::new();
    let output = trees.dupes(&["local", "crook", "--json"]);
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(
        files(&output.stdout),
        [[
            (
                "local".to_string(),
                vec![trees.shown("mine/Alien (1979).mkv")]
            ),
            (
                "crook".to_string(),
                vec![trees.shown("theirs/films/alien.1979.mkv")]
            ),
        ]]
    );
    assert!(
        stderr.contains(
            "local: 4 files; crook: 2 files; 1 matched, 4.9 KiB; 3 only in local, 1 only in crook"
        ),
        "{stderr}"
    );
    // Each library's scan is summarised too.
    assert!(stderr.contains("local: 5 files: 4 hashed"), "{stderr}");
    assert!(stderr.contains("crook: 2 files: 2 hashed"), "{stderr}");
}

#[test]
fn one_library_reports_what_it_holds_twice() {
    let trees = Trees::new();
    let output = trees.dupes(&["local", "--json"]);
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    // The hardlink is a second path to the first copy, not a third copy.
    assert_eq!(
        files(&output.stdout),
        [[
            (
                "local".to_string(),
                vec![
                    trees.shown("mine/Brazil (1985).mkv"),
                    trees.shown("mine/copy/Brazil link.mkv"),
                ]
            ),
            (
                "local".to_string(),
                vec![trees.shown("mine/copy/Brazil.mkv")]
            ),
        ]]
    );
    assert!(
        stderr.contains("local: 4 files; 1 held more than once: 1 extra files, 2.9 KiB"),
        "{stderr}"
    );
}

#[test]
fn text_and_csv_list_the_same_overlap() {
    let trees = Trees::new();
    let mine = trees.shown("mine/Alien (1979).mkv");
    let theirs = trees.shown("theirs/films/alien.1979.mkv");

    let output = trees.dupes(&["local", "crook"]);
    let lines: Vec<String> = text(&output.stdout).lines().map(String::from).collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].ends_with("  4.9 KiB"), "{lines:?}");
    assert_eq!(lines[1], format!("  local  {mine}"));
    assert_eq!(lines[2], format!("  crook  {theirs}"));

    let output = trees.dupes(&["local", "crook", "--csv"]);
    let lines: Vec<String> = text(&output.stdout).lines().map(String::from).collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0], "id,size,library,file,path");
    assert!(lines[1].starts_with("5000:"), "{lines:?}");
    assert!(
        lines[1].ends_with(&format!(",5000,local,1,{mine}")),
        "{lines:?}"
    );
    assert!(
        lines[2].ends_with(&format!(",5000,crook,2,{theirs}")),
        "{lines:?}"
    );
}

#[test]
fn a_path_can_stand_in_for_the_peer() {
    let trees = Trees::new();
    let theirs = trees.shown("theirs");
    let output = trees.dupes(&["local", &theirs, "--json"]);
    let sets = files(&output.stdout);
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0][1].0, theirs);
}

#[test]
fn a_path_library_is_named_as_typed_and_its_files_by_real_path() {
    let trees = Trees::new();
    let typed = format!("{}/films/../", trees.shown("theirs"));
    let output = trees.dupes(&["local", &typed, "--json"]);
    let stderr = text(&output.stderr);
    let sets = files(&output.stdout);
    assert_eq!(sets[0][1].0, typed);
    assert_eq!(sets[0][1].1, [trees.shown("theirs/films/alien.1979.mkv")]);
    assert!(stderr.contains(&format!("1 only in {typed}")), "{stderr}");
}

#[test]
fn read_only_reports_the_same_and_stores_nothing() {
    let trees = Trees::new();
    let output = trees.dupes(&["local", "crook", "--read-only", "--json"]);
    assert_eq!(files(&output.stdout).len(), 1);
    for file in ["mine/Alien (1979).mkv", "theirs/films/alien.1979.mkv"] {
        let stored = xattr::get(trees.path(file), "user.crooksync.id").unwrap();
        assert_eq!(stored, None, "{file}");
    }

    // Without it, both sides get their identities stored.
    trees.dupes(&["local", "crook"]);
    for file in ["mine/Alien (1979).mkv", "theirs/films/alien.1979.mkv"] {
        let stored = xattr::get(trees.path(file), "user.crooksync.id").unwrap();
        assert!(stored.is_some(), "{file}");
    }
}

#[test]
fn csv_and_json_together_are_refused() {
    let trees = Trees::new();
    let output = trees.dupes(&["local", "--csv", "--json"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn a_missing_peer_stops_the_run_before_any_scan() {
    let trees = Trees::new();
    fs::remove_dir_all(trees.path("theirs")).unwrap();
    let output = trees.dupes(&["local", "crook"]);
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("is not a directory"), "{stderr}");
    let stored = xattr::get(trees.path("mine/Alien (1979).mkv"), "user.crooksync.id").unwrap();
    assert_eq!(stored, None);
}
