//! The duplicate report: which identities two libraries share, or which one
//! library holds more than once.
//!
//! Everything here works on the records a scan produced. No file is opened.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Write};

use serde::Serialize;

use crate::identity::Identity;
use crate::library::{FileRecord, ScanOutcome};

/// Hex digits of the hash shown in the text report.
const SHORT_ID: usize = 12;

/// One file on disk: an inode, with every path that leads to it. Hardlinks
/// are one file with several paths.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LibraryFile {
    pub library: String,
    /// Absolute, sorted.
    pub paths: Vec<String>,
}

/// The identified files of one library, by identity.
#[derive(Debug)]
pub struct Index {
    library: String,
    files: HashMap<Identity, Vec<LibraryFile>>,
    /// Files with no identity: unreadable, or changed while being hashed.
    unidentified: u64,
}

/// Groups the paths seen during one scan by inode. A hardlink can arrive
/// before the record that supplies its identity.
#[derive(Default)]
pub struct IndexBuilder {
    inodes: HashMap<(u64, u64), InodeEntry>,
    failures_without_inode: u64,
}

#[derive(Default)]
struct InodeEntry {
    identity: Option<Identity>,
    paths: Vec<String>,
}

impl IndexBuilder {
    pub fn observe(&mut self, record: FileRecord) {
        let key = (record.dev, record.ino);
        if record.failed() && key == (0, 0) {
            self.failures_without_inode += 1;
            return;
        }
        let inode = self.inodes.entry(key).or_default();
        if let ScanOutcome::Hashed { id } | ScanOutcome::Cached { id } = record.outcome {
            inode.identity.get_or_insert(id);
        }
        // A failed path may have been rendered lossily.
        if !record.failed() {
            inode
                .paths
                .push(record.absolute_path().display().to_string());
        }
    }

    pub fn finish(self, library: &str) -> Index {
        let mut index = Index {
            library: library.to_string(),
            unidentified: self.failures_without_inode,
            files: HashMap::new(),
        };
        for inode in self.inodes.into_values() {
            let Some(id) = inode.identity else {
                index.unidentified += 1;
                continue;
            };
            // Roots that overlap reach one file by the same path twice.
            let mut paths = inode.paths;
            paths.sort();
            paths.dedup();
            index.files.entry(id).or_default().push(LibraryFile {
                library: library.to_string(),
                paths,
            });
        }
        for files in index.files.values_mut() {
            files.sort_by(|a, b| a.paths.cmp(&b.paths));
        }
        index
    }
}

impl Index {
    fn file_count(&self) -> u64 {
        self.files.values().map(|files| files.len() as u64).sum()
    }
}

/// Every file of one identity, as one line of `dupes --json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DupeSet {
    pub id: Identity,
    pub size: u64,
    pub files: Vec<LibraryFile>,
}

#[derive(Debug, PartialEq)]
pub struct Report {
    /// Sorted by the first path of the first file.
    pub sets: Vec<DupeSet>,
    pub summary: Summary,
}

#[derive(Debug, PartialEq)]
pub enum Summary {
    Within {
        library: String,
        files: u64,
        unidentified: u64,
        /// Identities held by more than one file.
        repeated: u64,
        /// Files beyond the first of each repeated identity, and their size.
        extra_files: u64,
        extra_bytes: u64,
    },
    Between {
        a: Side,
        b: Side,
        /// Identities held by both sides, and their size counted once each.
        matched: u64,
        matched_bytes: u64,
    },
}

#[derive(Debug, PartialEq)]
pub struct Side {
    pub library: String,
    pub files: u64,
    pub unidentified: u64,
    /// Files whose identity the other side does not hold.
    pub only: u64,
}

impl Report {
    /// Identities held by more than one file inside one library.
    pub fn within(index: &Index) -> Self {
        let sets = sorted(
            index
                .files
                .iter()
                .filter(|(_, files)| files.len() > 1)
                .map(|(id, files)| dupe_set(id, files.clone()))
                .collect(),
        );
        let extra_files = sets.iter().map(|set| set.files.len() as u64 - 1).sum();
        let extra_bytes = sets
            .iter()
            .map(|set| set.size * (set.files.len() as u64 - 1))
            .sum();
        Self {
            summary: Summary::Within {
                library: index.library.clone(),
                files: index.file_count(),
                unidentified: index.unidentified,
                repeated: sets.len() as u64,
                extra_files,
                extra_bytes,
            },
            sets,
        }
    }

    /// Identities held by both libraries. Files of `a` come first.
    pub fn between(a: &Index, b: &Index) -> Self {
        let sets = sorted(
            a.files
                .iter()
                .filter_map(|(id, in_a)| {
                    let in_b = b.files.get(id)?;
                    Some(dupe_set(id, in_a.iter().chain(in_b).cloned().collect()))
                })
                .collect(),
        );
        let side = |this: &Index, other: &Index| Side {
            library: this.library.clone(),
            files: this.file_count(),
            unidentified: this.unidentified,
            only: this
                .files
                .iter()
                .filter(|(id, _)| !other.files.contains_key(id))
                .map(|(_, files)| files.len() as u64)
                .sum(),
        };
        Self {
            summary: Summary::Between {
                a: side(a, b),
                b: side(b, a),
                matched: sets.len() as u64,
                matched_bytes: sets.iter().map(|set| set.size).sum(),
            },
            sets,
        }
    }

    /// A block per identity: short identity and size, then a line per path.
    /// Control characters in a name are escaped, so one path is one line.
    pub fn write_text(&self, out: &mut impl Write) -> io::Result<()> {
        let width = self
            .sets
            .iter()
            .flat_map(|set| &set.files)
            .map(|file| ControlEscaped(&file.library).to_string().chars().count())
            .max()
            .unwrap_or(0);
        for set in &self.sets {
            let hex = set.id.hash.to_hex();
            writeln!(out, "{}  {}", &hex[..SHORT_ID], ByteSize(set.size))?;
            for file in &set.files {
                for (n, path) in file.paths.iter().enumerate() {
                    // A hardlink is listed under its file, without the name.
                    let library = if n == 0 {
                        ControlEscaped(&file.library).to_string()
                    } else {
                        String::new()
                    };
                    writeln!(out, "  {library:width$}  {}", ControlEscaped(path))?;
                }
            }
        }
        Ok(())
    }

    /// A row per path: `id,size,library,file,path`. `file` numbers the files
    /// of one identity from 1, so hardlinks share a number.
    pub fn write_csv(&self, out: &mut impl Write) -> io::Result<()> {
        let mut csv = csv::Writer::from_writer(out);
        csv.write_record(["id", "size", "library", "file", "path"])?;
        for set in &self.sets {
            for (n, file) in set.files.iter().enumerate() {
                for path in &file.paths {
                    csv.write_record([
                        set.id.to_string().as_str(),
                        set.size.to_string().as_str(),
                        file.library.as_str(),
                        (n + 1).to_string().as_str(),
                        path.as_str(),
                    ])?;
                }
            }
        }
        csv.flush()
    }

    /// A JSON object per identity, one to a line.
    pub fn write_json(&self, out: &mut impl Write) -> io::Result<()> {
        for set in &self.sets {
            serde_json::to_writer(&mut *out, set)?;
            writeln!(out)?;
        }
        Ok(())
    }
}

fn dupe_set(id: &Identity, files: Vec<LibraryFile>) -> DupeSet {
    DupeSet {
        id: *id,
        size: id.size,
        files,
    }
}

fn sorted(mut sets: Vec<DupeSet>) -> Vec<DupeSet> {
    sets.sort_by(|a, b| a.files[0].paths.cmp(&b.files[0].paths));
    sets
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Within {
                library,
                files,
                unidentified,
                repeated,
                extra_files,
                extra_bytes,
            } => {
                write!(f, "{library}: {files} files")?;
                if *unidentified > 0 {
                    write!(f, " (and {unidentified} not identified)")?;
                }
                write!(
                    f,
                    "; {repeated} held more than once: {extra_files} extra files, {}",
                    ByteSize(*extra_bytes)
                )
            }
            Self::Between {
                a,
                b,
                matched,
                matched_bytes,
            } => {
                for side in [a, b] {
                    write!(f, "{}: {} files", side.library, side.files)?;
                    if side.unidentified > 0 {
                        write!(f, " (and {} not identified)", side.unidentified)?;
                    }
                    write!(f, "; ")?;
                }
                write!(
                    f,
                    "{matched} matched, {}; {} only in {}, {} only in {}",
                    ByteSize(*matched_bytes),
                    a.only,
                    a.library,
                    b.only,
                    b.library
                )
            }
        }
    }
}

/// Text on one line: control characters and backslashes are written as Rust
/// escapes (`\n`, `\u{1b}`, `\\`), everything else as it is.
struct ControlEscaped<'a>(&'a str);

impl fmt::Display for ControlEscaped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in self.0.chars() {
            if c.is_control() || c == '\\' {
                write!(f, "{}", c.escape_default())?;
            } else {
                write!(f, "{c}")?;
            }
        }
        Ok(())
    }
}

/// A size for people: `512 B`, `4.7 GiB`.
struct ByteSize(u64);

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
        if self.0 < 1024 {
            return write!(f, "{} B", self.0);
        }
        let mut value = self.0 as f64 / 1024.0;
        let mut unit = 0;
        while value >= 1024.0 && unit < UNITS.len() - 1 {
            value /= 1024.0;
            unit += 1;
        }
        write!(f, "{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An identity that stands for some content: same `content`, same file.
    fn id(content: u8, size: u64) -> Identity {
        Identity {
            size,
            hash: blake3::hash(&[content]),
        }
    }

    fn record(path: &str, ino: u64, outcome: ScanOutcome) -> FileRecord {
        FileRecord {
            v: 1,
            library: "x".into(),
            root: "/lib".into(),
            path: path.into(),
            size: 1000,
            mtime: 0,
            dev: 1,
            ino,
            outcome,
        }
    }

    fn file(path: &str, ino: u64, content: u8) -> FileRecord {
        record(
            path,
            ino,
            ScanOutcome::Hashed {
                id: id(content, 1000),
            },
        )
    }

    fn unreadable(path: &str, ino: u64) -> FileRecord {
        record(
            path,
            ino,
            ScanOutcome::Error {
                error: "unreadable".into(),
            },
        )
    }

    fn build_index(library: &str, records: Vec<FileRecord>) -> Index {
        let mut builder = IndexBuilder::default();
        for record in records {
            builder.observe(record);
        }
        builder.finish(library)
    }

    fn paths(report: &Report) -> Vec<Vec<Vec<&str>>> {
        report
            .sets
            .iter()
            .map(|set| {
                set.files
                    .iter()
                    .map(|f| f.paths.iter().map(String::as_str).collect())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn within_lists_identities_held_by_more_than_one_file() {
        let index = build_index(
            "local",
            vec![
                file("b.mkv", 2, 7),
                file("a.mkv", 1, 7),
                file("c.mkv", 3, 8),
            ],
        );
        let report = Report::within(&index);
        assert_eq!(paths(&report), [[["/lib/a.mkv"], ["/lib/b.mkv"]]]);
        assert_eq!(
            report.summary.to_string(),
            "local: 3 files; 1 held more than once: 1 extra files, 1000 B"
        );
    }

    #[test]
    fn a_hardlink_is_one_file_with_two_paths_and_not_a_duplicate() {
        let records = vec![
            record("link.mkv", 1, ScanOutcome::Link),
            file("a.mkv", 1, 7),
        ];
        let index = build_index("local", records.clone());
        assert_eq!(index.file_count(), 1);
        assert!(Report::within(&index).sets.is_empty());

        let other = build_index("crook", vec![file("z.mkv", 9, 7)]);
        let report = Report::between(&index, &other);
        assert_eq!(
            paths(&report),
            [[vec!["/lib/a.mkv", "/lib/link.mkv"], vec!["/lib/z.mkv"]]]
        );
    }

    #[test]
    fn between_lists_only_what_both_sides_hold() {
        let a = build_index(
            "local",
            vec![
                file("shared.mkv", 1, 1),
                file("mine.mkv", 2, 2),
                file("mine too.mkv", 3, 2),
            ],
        );
        let b = build_index(
            "crook",
            vec![file("theirs.mkv", 1, 3), file("renamed.mkv", 2, 1)],
        );
        let report = Report::between(&a, &b);
        assert_eq!(
            paths(&report),
            [[["/lib/shared.mkv"], ["/lib/renamed.mkv"]]]
        );
        assert_eq!(report.sets[0].files[0].library, "local");
        assert_eq!(report.sets[0].files[1].library, "crook");
        assert_eq!(
            report.summary.to_string(),
            "local: 3 files; crook: 2 files; 1 matched, 1000 B; 2 only in local, 1 only in crook"
        );
    }

    #[test]
    fn files_without_an_identity_are_counted_apart() {
        let index = build_index(
            "local",
            vec![
                file("a.mkv", 1, 1),
                unreadable("bad.mkv", 2),
                record(
                    "busy.mkv",
                    3,
                    ScanOutcome::Unstable {
                        error: "changed".into(),
                    },
                ),
            ],
        );
        assert_eq!(index.file_count(), 1);
        assert_eq!(
            Report::within(&index).summary.to_string(),
            "local: 1 files (and 2 not identified); 0 held more than once: 0 extra files, 0 B"
        );
    }

    #[test]
    fn failures_without_an_inode_are_counted_one_each() {
        let index = build_index(
            "local",
            vec![unreadable("locked", 0), unreadable("locked too", 0)],
        );
        let mut records = vec![unreadable("locked", 0), unreadable("locked too", 0)];
        records.iter_mut().for_each(|r| r.dev = 0);
        assert_eq!(index.unidentified, 1, "same real inode: one file");
        assert_eq!(build_index("local", records).unidentified, 2);
    }

    #[test]
    fn a_failed_path_is_not_listed_under_its_inode() {
        let index = build_index(
            "local",
            vec![
                file("a.mkv", 1, 7),
                unreadable("a\u{fffd}.mkv", 1),
                file("b.mkv", 2, 7),
            ],
        );
        assert_eq!(index.unidentified, 0);
        assert_eq!(
            paths(&Report::within(&index)),
            [[["/lib/a.mkv"], ["/lib/b.mkv"]]]
        );
    }

    #[test]
    fn a_path_reached_twice_is_listed_once() {
        let index = build_index(
            "local",
            vec![
                file("a.mkv", 1, 7),
                record("a.mkv", 1, ScanOutcome::Link),
                record("link.mkv", 1, ScanOutcome::Link),
                file("b.mkv", 2, 7),
            ],
        );
        assert_eq!(
            paths(&Report::within(&index)),
            [[vec!["/lib/a.mkv", "/lib/link.mkv"], vec!["/lib/b.mkv"]]]
        );
    }

    #[test]
    fn the_text_report_keeps_one_path_on_one_line() {
        let a = build_index("local", vec![file("a\nb\r\\c.mkv", 1, 1)]);
        let b = build_index("cr\u{1b}ook", vec![file("z.mkv", 5, 1)]);
        let mut text = Vec::new();
        Report::between(&a, &b).write_text(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text:?}");
        assert_eq!(lines[1], "  local        /lib/a\\nb\\r\\\\c.mkv");
        assert_eq!(lines[2], "  cr\\u{1b}ook  /lib/z.mkv");
    }

    #[test]
    fn the_three_formats() {
        let a = build_index(
            "local",
            vec![
                file("a, b.mkv", 1, 1),
                record("link.mkv", 1, ScanOutcome::Link),
            ],
        );
        let b = build_index("crook", vec![file("z.mkv", 5, 1)]);
        let report = Report::between(&a, &b);
        let id = id(1, 1000);
        let hex = id.hash.to_hex();

        let mut text = Vec::new();
        report.write_text(&mut text).unwrap();
        assert_eq!(
            String::from_utf8(text).unwrap(),
            format!(
                "{}  1000 B\n  local  /lib/a, b.mkv\n         /lib/link.mkv\n  crook  /lib/z.mkv\n",
                &hex[..12]
            )
        );

        let mut csv = Vec::new();
        report.write_csv(&mut csv).unwrap();
        assert_eq!(
            String::from_utf8(csv).unwrap(),
            format!(
                "id,size,library,file,path\n\
                 {id},1000,local,1,\"/lib/a, b.mkv\"\n\
                 {id},1000,local,1,/lib/link.mkv\n\
                 {id},1000,crook,2,/lib/z.mkv\n"
            )
        );

        let mut json = Vec::new();
        report.write_json(&mut json).unwrap();
        assert_eq!(
            String::from_utf8(json).unwrap(),
            format!(
                "{{\"id\":\"{id}\",\"size\":1000,\"files\":[\
                 {{\"library\":\"local\",\"paths\":[\"/lib/a, b.mkv\",\"/lib/link.mkv\"]}},\
                 {{\"library\":\"crook\",\"paths\":[\"/lib/z.mkv\"]}}]}}\n"
            )
        );
    }

    #[test]
    fn sizes_for_people() {
        let shown = |n: u64| ByteSize(n).to_string();
        assert_eq!(shown(0), "0 B");
        assert_eq!(shown(1023), "1023 B");
        assert_eq!(shown(1024), "1.0 KiB");
        assert_eq!(shown(5 * 1024 * 1024 * 1024), "5.0 GiB");
        assert_eq!(shown(u64::MAX), "16777216.0 TiB");
    }
}
