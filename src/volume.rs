//! Which volume a file is on, so that a store that does not live on the
//! files can tell a file from another one at the same path on another
//! drive.
//!
//! A volume is known by the ID of its filesystem, never by where it happens
//! to be mounted: the same drive is recognised on any port or mount point,
//! and two drives mounted in turn at one path are kept apart. Where no ID
//! can be found there is no volume, and nothing is guessed in its place.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};

use crate::meta::FileStat;

/// Set to `<id>:<folder>` by the tests, which run in temporary folders on
/// whatever filesystem the machine has: everything below the folder is
/// taken to be the volume `<id>`, mounted there.
const TEST_VOLUME: &str = "CROOKSYNC_TEST_VOLUME";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// The filesystem's own ID, as the system reports it.
    pub id: String,
    /// Where the volume is mounted now.
    mount_point: PathBuf,
    /// The folder of the filesystem that is mounted there: `/`, unless only
    /// part of it is (a bind mount, a btrfs subvolume).
    fs_root: String,
}

/// A file's place in a store keyed by volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumePath {
    pub volume: String,
    /// The path from the top of the filesystem, whatever the mount point.
    pub path: String,
}

impl Volume {
    /// The volume holding `path`, which must exist.
    pub fn of(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot resolve {}", path.display()))?;
        if let Some(volume) = test_volume(&path) {
            return Ok(volume);
        }
        lookup(&path)
    }

    /// `canonical` as a path from the top of this volume's filesystem.
    /// `None` if it is not below the mount point, or is not valid UTF-8.
    fn path_of(&self, canonical: &Path) -> Option<String> {
        let below = canonical.strip_prefix(&self.mount_point).ok()?.to_str()?;
        let root = self.fs_root.trim_end_matches('/');
        Some(format!("{root}/{below}"))
    }
}

fn test_volume(canonical: &Path) -> Option<Volume> {
    let value = std::env::var(TEST_VOLUME).ok()?;
    let (id, folder) = value.split_once(':')?;
    let mount_point = Path::new(folder).canonicalize().ok()?;
    canonical.starts_with(&mount_point).then(|| Volume {
        id: id.to_string(),
        mount_point,
        fs_root: "/".to_string(),
    })
}

/// Says where a file is, for a store keyed by volume.
pub trait Locate: Send + Sync {
    /// `None` when the file's volume has no ID, or the file is gone.
    fn locate(&self, file: &FileStat) -> Option<VolumePath>;
}

/// Locates files on the volumes this machine has mounted, looking each
/// volume up once.
#[derive(Default)]
pub struct Locator {
    /// By device number, which is what tells a file under a mount point
    /// inside a library root from the files around it.
    volumes: Mutex<HashMap<u64, Option<Arc<Volume>>>>,
}

impl Locate for Locator {
    fn locate(&self, file: &FileStat) -> Option<VolumePath> {
        let canonical = file.path.canonicalize().ok()?;
        let volume = self
            .volumes
            .lock()
            .expect("no lookup panics")
            .entry(file.dev)
            .or_insert_with(|| Volume::of(&canonical).ok().map(Arc::new))
            .clone()?;
        Some(VolumePath {
            path: volume.path_of(&canonical)?,
            volume: volume.id.clone(),
        })
    }
}

#[cfg(target_os = "linux")]
fn lookup(canonical: &Path) -> Result<Volume> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")
        .context("cannot read /proc/self/mountinfo")?;
    let mount = linux::find_mount(&mounts, canonical)
        .with_context(|| format!("no mount found for {}", canonical.display()))?;
    let id = linux::filesystem_id(&mount).with_context(|| {
        format!(
            "no volume ID for the {} filesystem at {}",
            mount.fs_type,
            mount.mount_point.display()
        )
    })?;
    Ok(Volume {
        id,
        mount_point: mount.mount_point,
        fs_root: mount.fs_root,
    })
}

#[cfg(not(target_os = "linux"))]
fn lookup(_: &Path) -> Result<Volume> {
    bail!("finding a volume's ID is not implemented for this system yet")
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{Result, bail};

    #[derive(Debug, PartialEq)]
    pub struct Mount {
        pub fs_root: String,
        pub mount_point: PathBuf,
        pub fs_type: String,
        pub source: String,
    }

    /// The mount `path` is on, from the text of `/proc/self/mountinfo`: the
    /// deepest mount point above it, and the last one mounted there.
    pub fn find_mount(mountinfo: &str, path: &Path) -> Option<Mount> {
        mountinfo
            .lines()
            .filter_map(parse_line)
            .filter(|mount| path.starts_with(&mount.mount_point))
            .max_by_key(|mount| mount.mount_point.as_os_str().len())
    }

    /// One line is `id parent major:minor root mount-point options
    /// [optional fields] - type source super-options`.
    fn parse_line(line: &str) -> Option<Mount> {
        let (before, after) = line.split_once(" - ")?;
        let mut before = before.split(' ');
        let fs_root = unescape(before.nth(3)?);
        let mount_point = unescape(before.next()?);
        let mut after = after.split(' ');
        Some(Mount {
            fs_root: String::from_utf8(fs_root).ok()?,
            mount_point: PathBuf::from(OsString::from_vec(mount_point)),
            fs_type: after.next()?.to_string(),
            source: String::from_utf8(unescape(after.next()?)).ok()?,
        })
    }

    /// Spaces, tabs, newlines and backslashes are written as `\` and three
    /// octal digits.
    fn unescape(field: &str) -> Vec<u8> {
        let bytes = field.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let octal = bytes
                .get(i + 1..i + 4)
                .filter(|_| bytes[i] == b'\\')
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .and_then(|digits| u8::from_str_radix(digits, 8).ok());
            match octal {
                Some(byte) => {
                    out.push(byte);
                    i += 4;
                }
                None => {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
        }
        out
    }

    /// The UUID of the filesystem on the mount's device: from the links
    /// udev keeps under `/dev/disk/by-uuid`, else from `blkid`, for a
    /// system without them (a Synology NAS).
    pub fn filesystem_id(mount: &Mount) -> Result<String> {
        if !mount.source.starts_with('/') {
            bail!("it is not on a device ({})", mount.source);
        }
        let device = Path::new(&mount.source);
        if let Some(id) = by_uuid(device) {
            return Ok(id);
        }
        match blkid(device) {
            Some(id) => Ok(id),
            None => bail!(
                "{} is not under /dev/disk/by-uuid and blkid reports no UUID for it",
                mount.source
            ),
        }
    }

    fn by_uuid(device: &Path) -> Option<String> {
        let device = device.canonicalize().ok()?;
        std::fs::read_dir("/dev/disk/by-uuid")
            .ok()?
            .flatten()
            .find(|link| link.path().canonicalize().is_ok_and(|to| to == device))
            .and_then(|link| link.file_name().into_string().ok())
    }

    fn blkid(device: &Path) -> Option<String> {
        // Often outside an ordinary user's PATH.
        ["blkid", "/usr/sbin/blkid", "/sbin/blkid"]
            .iter()
            .find_map(|program| {
                let output = Command::new(program)
                    .args(["-s", "UUID", "-o", "value"])
                    .arg(device)
                    .output()
                    .ok()?;
                let id = String::from_utf8(output.stdout).ok()?.trim().to_string();
                (output.status.success() && !id.is_empty()).then_some(id)
            })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const MOUNTS: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
41 22 0:36 /@syno /volume1 rw,nodev,relatime - btrfs /dev/mapper/cachedev_0 rw,ssd
27 22 8:65 / /volumeUSB1/usbshare rw,relatime - fuseblk.ntfs /dev/usb1p1 rw,user_id=0
30 22 8:81 / /mnt/My\\040Drive rw shared:9 master:2 - exfat /dev/sdf1 rw
31 22 0:40 / /mnt/My\\040Drive/inner rw - tmpfs tmpfs rw
32 22 8:97 / /mnt/reused rw - exfat /dev/sdg1 rw
33 22 8:98 / /mnt/reused rw - exfat /dev/sdg2 rw
";

        fn mount(path: &str) -> Mount {
            find_mount(MOUNTS, Path::new(path)).unwrap()
        }

        #[test]
        fn the_deepest_mount_point_above_a_path_is_its_mount() {
            assert_eq!(mount("/home/a.mkv").source, "/dev/nvme0n1p2");
            assert_eq!(mount("/volumeUSB1/usbshare/a.mkv").source, "/dev/usb1p1");
            assert_eq!(mount("/volumeUSB1/other").source, "/dev/nvme0n1p2");
            // A name that only starts the same is not below the mount.
            assert_eq!(mount("/volume10/a.mkv").source, "/dev/nvme0n1p2");
        }

        #[test]
        fn fields_are_read_past_optional_ones_and_unescaped() {
            let found = mount("/mnt/My Drive/Films/a.mkv");
            assert_eq!(found.mount_point, Path::new("/mnt/My Drive"));
            assert_eq!(found.fs_type, "exfat");
            assert_eq!(found.source, "/dev/sdf1");
            assert_eq!(mount("/mnt/My Drive/inner/a.mkv").fs_type, "tmpfs");
            assert_eq!(mount("/volume1/a.mkv").fs_root, "/@syno");
        }

        #[test]
        fn the_last_mount_at_a_mount_point_wins() {
            assert_eq!(mount("/mnt/reused/a.mkv").source, "/dev/sdg2");
        }

        #[test]
        fn a_mount_that_is_not_on_a_device_has_no_id() {
            let err = filesystem_id(&mount("/mnt/My Drive/inner/a.mkv")).unwrap_err();
            assert!(err.to_string().contains("not on a device"), "{err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(mount_point: &str, fs_root: &str) -> Volume {
        Volume {
            id: "ID".to_string(),
            mount_point: PathBuf::from(mount_point),
            fs_root: fs_root.to_string(),
        }
    }

    #[test]
    fn a_path_is_told_from_the_top_of_the_filesystem() {
        let usb = volume("/mnt/usb", "/");
        assert_eq!(
            usb.path_of(Path::new("/mnt/usb/Films/a.mkv")).as_deref(),
            Some("/Films/a.mkv")
        );
        assert_eq!(usb.path_of(Path::new("/mnt/other/a.mkv")), None);
        // Only part of the filesystem is mounted.
        let part = volume("/volume1", "/@syno");
        assert_eq!(
            part.path_of(Path::new("/volume1/a.mkv")).as_deref(),
            Some("/@syno/a.mkv")
        );
    }
}
