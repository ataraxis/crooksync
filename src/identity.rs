//! A file's identity: its size plus a BLAKE3 hash of a sample from each end.
//!
//! With a sample size of S bytes, a file of up to 2S bytes is hashed whole;
//! a longer one is hashed as its first S bytes followed by its last S bytes.
//! Reading stays bounded however large the file is, and two files with the
//! same identity are treated as the same content everywhere else.

use std::fmt;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Printed and parsed as `<size>:<64 hex digits>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Identity {
    pub size: u64,
    pub hash: blake3::Hash,
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.size, self.hash.to_hex())
    }
}

impl FromStr for Identity {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || format!("bad identity {s:?}: expected <size>:<64 hex digits>");
        let (size, hash) = s.split_once(':').ok_or_else(bad)?;
        // u64's parser accepts a leading `+`, which would give one identity
        // two spellings.
        if size.is_empty() || !size.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        if hash.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(bad());
        }
        Ok(Self {
            size: size.parse().map_err(|_| bad())?,
            hash: blake3::Hash::from_hex(hash).map_err(|_| bad())?,
        })
    }
}

impl TryFrom<String> for Identity {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Identity> for String {
    fn from(id: Identity) -> Self {
        id.to_string()
    }
}

/// Computes the identity of an open file that is `size` bytes long, sampling
/// `sample` bytes at each end.
///
/// Reads are positioned, so the file's cursor is neither used nor moved. A
/// file that turns out shorter than `size` fails with `UnexpectedEof`: it
/// changed since it was measured, and the caller should treat it as unstable.
pub fn hash_file(file: &File, size: u64, sample: u64) -> io::Result<Identity> {
    let mut hasher = blake3::Hasher::new();
    if size <= sample.saturating_mul(2) {
        hash_range(file, 0, size, &mut hasher)?;
    } else {
        hash_range(file, 0, sample, &mut hasher)?;
        hash_range(file, size - sample, sample, &mut hasher)?;
    }
    Ok(Identity {
        size,
        hash: hasher.finalize(),
    })
}

fn hash_range(file: &File, start: u64, len: u64, hasher: &mut blake3::Hasher) -> io::Result<()> {
    let mut buf = [0u8; 64 * 1024];
    let mut done = 0;
    while done < len {
        let want = (len - done).min(buf.len() as u64) as usize;
        file.read_exact_at(&mut buf[..want], start + done)?;
        hasher.update(&buf[..want]);
        done += want as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Bytes that never repeat with a short period, so a read at the wrong
    /// offset or of the wrong length changes the hash.
    fn content(len: usize) -> Vec<u8> {
        (0..len as u64)
            .map(|i| (i.wrapping_mul(2654435761) >> 7) as u8)
            .collect()
    }

    fn identity_of(data: &[u8], sample: u64) -> Identity {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(data).unwrap();
        hash_file(&file, data.len() as u64, sample).unwrap()
    }

    #[test]
    fn sizes_around_the_sampling_boundary() {
        const S: usize = 1000;
        for len in [1, S - 1, S, S + 1, 2 * S - 1, 2 * S] {
            let data = content(len);
            let id = identity_of(&data, S as u64);
            assert_eq!(id.size, len as u64);
            assert_eq!(id.hash, blake3::hash(&data), "{len} bytes: hashed whole");
        }
        for len in [2 * S + 1, 3 * S, 200_000] {
            let data = content(len);
            let mut ends = data[..S].to_vec();
            ends.extend_from_slice(&data[len - S..]);
            let id = identity_of(&data, S as u64);
            assert_eq!(id.hash, blake3::hash(&ends), "{len} bytes: head and tail");
            assert_ne!(id.hash, blake3::hash(&data));
        }
    }

    #[test]
    fn a_sample_larger_than_the_read_buffer() {
        let sample = 150_000;
        let data = content(400_000);
        let mut ends = data[..sample].to_vec();
        ends.extend_from_slice(&data[data.len() - sample..]);
        assert_eq!(identity_of(&data, sample as u64).hash, blake3::hash(&ends));
    }

    #[test]
    fn only_the_sampled_ends_and_the_size_matter() {
        let mut data = content(5000);
        let before = identity_of(&data, 1000);
        data[2500] ^= 0xff;
        assert_eq!(identity_of(&data, 1000), before, "the middle is not read");
        data[999] ^= 0xff;
        assert_ne!(identity_of(&data, 1000), before, "last byte of the head");
        data[999] ^= 0xff;
        data[4000] ^= 0xff;
        assert_ne!(identity_of(&data, 1000), before, "first byte of the tail");
        data[4000] ^= 0xff;
        // Same sampled bytes, different length: the size keeps them apart.
        let mut longer = data[..2500].to_vec();
        longer.extend_from_slice(&data[2499..]);
        let longer = identity_of(&longer, 1000);
        assert_eq!(longer.hash, before.hash);
        assert_ne!(longer, before);
    }

    #[test]
    fn matches_the_published_blake3_of_empty_input() {
        let id = identity_of(b"", 1000);
        assert_eq!(
            id.to_string(),
            "0:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
    }

    #[test]
    fn a_file_shorter_than_its_stated_size_is_an_error() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&content(1500)).unwrap();
        for stated in [1800, 5000] {
            let err = hash_file(&file, stated, 1000).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn the_file_cursor_is_left_alone() {
        use std::io::{Seek, SeekFrom};
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&content(5000)).unwrap();
        file.seek(SeekFrom::Start(123)).unwrap();
        hash_file(&file, 5000, 1000).unwrap();
        assert_eq!(file.stream_position().unwrap(), 123);
    }

    #[test]
    fn text_form_round_trips() {
        let id = identity_of(&content(3000), 1000);
        let text = id.to_string();
        assert_eq!(text.len(), "3000:".len() + 64);
        assert_eq!(text.parse::<Identity>().unwrap(), id);
        assert_eq!(serialized(&id), format!("\"{text}\""));

        let hex = &text["3000:".len()..];
        for bad in [
            hex.to_string(),
            format!("+3000:{hex}"),
            format!(":{hex}"),
            format!("3000:{}", &hex[..63]),
            format!("3000:{}", hex.to_uppercase().replace(char::is_numeric, "A")),
            format!("3000:{hex}0"),
            format!("99999999999999999999999:{hex}"),
        ] {
            assert!(bad.parse::<Identity>().is_err(), "{bad}");
        }
    }

    /// The identity serializes as one string; checked through TOML's value
    /// type, the serde format already among the dependencies.
    fn serialized(id: &Identity) -> String {
        let value = toml::Value::try_from(id).unwrap();
        let back: Identity = value.clone().try_into().unwrap();
        assert_eq!(&back, id);
        value.to_string()
    }
}
