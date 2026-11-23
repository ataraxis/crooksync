//! Config failures seen from the command line: all are fatal, exit code 2.

use std::fs;
use std::path::Path;

use assert_cmd::Command;

fn crooksync(config: &Path) -> Command {
    let mut cmd = Command::cargo_bin("crooksync").unwrap();
    cmd.env_remove("CROOKSYNC_CONFIG")
        .arg("--config")
        .arg(config);
    cmd
}

fn stderr(cmd: &mut Command) -> String {
    let output = cmd.assert().code(2).get_output().clone();
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn missing_config_file() {
    let dir = tempfile::tempdir().unwrap();
    let err = stderr(crooksync(&dir.path().join("none.toml")).args(["scan", "local"]));
    assert!(err.contains("cannot read config"), "{err}");
}

#[test]
fn unknown_key() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    fs::write(&config, "[scan]\njobz = 2\n[local]\nroots = [\"/\"]\n").unwrap();
    let err = stderr(crooksync(&config).args(["scan", "local"]));
    assert!(err.contains("unknown field `jobz`"), "{err}");
}

#[test]
fn missing_root() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let gone = dir.path().join("unmounted");
    let text = format!("[local]\nroots = [\"/\"]\n[peer.crook]\nroots = [{gone:?}]\n");
    fs::write(&config, text).unwrap();
    let err = stderr(crooksync(&config).args(["dupes", "local", "crook"]));
    assert!(err.contains("library crook: root"), "{err}");
    assert!(err.contains("is not a directory"), "{err}");
}

#[test]
fn library_given_as_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    fs::write(&config, "[local]\nroots = [\"/\"]\n").unwrap();

    // A folder stands in for a peer with no config entry, and the run then
    // stops only because scanning does not exist yet.
    let err = stderr(crooksync(&config).arg("dupes").arg("local").arg(dir.path()));
    assert!(err.contains("not implemented"), "{err}");

    let err = stderr(
        crooksync(&config)
            .arg("scan")
            .arg(dir.path().join("unmounted")),
    );
    assert!(err.contains("is not a directory"), "{err}");

    // Without a slash it is a name, and no peer has it.
    let err = stderr(crooksync(&config).args(["scan", "usbshare"]));
    assert!(
        err.contains("unknown library \"usbshare\" (configured: local)"),
        "{err}"
    );
}

#[test]
fn config_from_environment() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    fs::write(&config, "[local]\nroots = []\n").unwrap();
    let mut cmd = Command::cargo_bin("crooksync").unwrap();
    cmd.env("CROOKSYNC_CONFIG", &config).args(["scan", "local"]);
    let err = stderr(&mut cmd);
    assert!(
        err.contains("local: roots must list at least one folder"),
        "{err}"
    );
}
