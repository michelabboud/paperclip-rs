//! A company package as one zip file (P80). Mirrors TS
//! `packages/shared/src/portability-zip.ts`, which writes them too.
//!
//! It only reads what that writer makes: entries that say how large they are, in
//! one row, and a directory after them that names each. All else is refused, as a
//! part of a company is worse than none.

use std::collections::HashMap;
use std::io::Read;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
const LOCAL_SIZE: usize = 30;
const CENTRAL_SIZE: usize = 46;
const END_SIZE: usize = 22;
/// A comment of a zip file may be so long.
const LONGEST_COMMENT: usize = 0xffff;
/// The size comes after such an entry.
const HAS_DESCRIPTOR: u16 = 0x0008;
const STORED: u16 = 0;
const DEFLATED: u16 = 8;

/// How much may come out of a zip file. A small one can hold very much.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub entry: usize,
    pub total: usize,
}

/// What is in it.
#[derive(Debug)]
pub(crate) struct Unpacked {
    /// The one folder that all else is in, which is left out of the paths.
    pub root: Option<String>,
    pub files: Map<String, Value>,
}

type Unzipped<T> = Result<T, String>;

fn u16_at(bytes: &[u8], at: usize) -> Unzipped<u16> {
    let two = at.checked_add(2).and_then(|end| bytes.get(at..end));
    let two = two.and_then(|two| two.try_into().ok()).ok_or_else(cut)?;
    Ok(u16::from_le_bytes(two))
}

fn u32_at(bytes: &[u8], at: usize) -> Unzipped<u32> {
    let four = at.checked_add(4).and_then(|end| bytes.get(at..end));
    let four = four.and_then(|four| four.try_into().ok()).ok_or_else(cut)?;
    Ok(u32::from_le_bytes(four))
}

fn size_at(bytes: &[u8], at: usize) -> Unzipped<usize> {
    usize::try_from(u32_at(bytes, at)?).map_err(|_| cut())
}

fn cut() -> String {
    "Invalid zip archive: it is truncated.".to_owned()
}

/// Which entries the directory at the end names: where each begins, and its
/// checksum.
fn directory(bytes: &[u8]) -> Unzipped<(usize, HashMap<usize, u32>)> {
    let last = bytes.len().checked_sub(END_SIZE).ok_or_else(cut)?;
    let first = last.saturating_sub(LONGEST_COMMENT);
    let is_end = |at: &usize| u32_at(bytes, *at) == Ok(END);
    let end = (first..=last).rev().find(is_end);
    let end = end.ok_or("Invalid zip archive: missing end-of-central-directory record.")?;
    let count = usize::from(u16_at(bytes, end + 10)?);
    let (size, start) = (size_at(bytes, end + 12)?, size_at(bytes, end + 16)?);
    if start.checked_add(size) != Some(end) {
        return Err(
            "Invalid zip archive: central directory location is inconsistent (truncated or forged)."
                .to_owned(),
        );
    }
    let mut entries = HashMap::new();
    let mut at = start;
    while at < end {
        if at + CENTRAL_SIZE > end || u32_at(bytes, at)? != CENTRAL {
            return Err("Invalid zip archive: malformed central directory record.".to_owned());
        }
        let sum = u32_at(bytes, at + 16)?;
        let begins = size_at(bytes, at + 42)?;
        let lengths = [28, 30, 32].map(|field| u16_at(bytes, at + field));
        at += CENTRAL_SIZE;
        for length in lengths {
            at += usize::from(length?);
        }
        if entries.insert(begins, sum).is_some() || entries.len() > count {
            return Err("Invalid zip archive: its directory names an entry twice.".to_owned());
        }
    }
    if at != end || entries.len() != count {
        return Err(
            "Invalid zip archive: central directory size does not match its records.".to_owned(),
        );
    }
    Ok((start, entries))
}

fn clean(path: &str) -> String {
    let path = path.replace('\\', "/");
    let parts = path.split('/').filter(|part| !part.is_empty());
    parts.collect::<Vec<_>>().join("/")
}

fn unpacked(method: u16, bytes: &[u8], most: usize) -> Unzipped<Vec<u8>> {
    let too_large = || format!("Unsupported zip archive: an entry is larger than {most} bytes.");
    match method {
        STORED if bytes.len() > most => Err(too_large()),
        STORED => Ok(bytes.to_vec()),
        DEFLATED => {
            let mut all = Vec::new();
            let reader = flate2::read::DeflateDecoder::new(bytes);
            // One more tells that there is more.
            let most_read = u64::try_from(most).unwrap_or(u64::MAX).saturating_add(1);
            reader
                .take(most_read)
                .read_to_end(&mut all)
                .map_err(|err| format!("Invalid zip archive: {err}"))?;
            if all.len() > most {
                return Err(too_large());
            }
            Ok(all)
        }
        _ => {
            Err("Unsupported zip archive: only STORE and DEFLATE entries are supported.".to_owned())
        }
    }
}

/// As the files of a package are sent otherwise.
pub(crate) fn entry(path: &str, bytes: Vec<u8>) -> Value {
    const ANY: &str = "application/octet-stream";
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let kind = name.rsplit_once('.').map(|(_, kind)| kind.to_lowercase());
    let picture = match kind.as_deref() {
        Some("gif") => Some("image/gif"),
        Some("jpeg" | "jpg") => Some("image/jpeg"),
        Some("png") => Some("image/png"),
        Some("svg") => Some("image/svg+xml"),
        Some("webp") => Some("image/webp"),
        _ => None,
    };
    let as_bytes = |bytes: &[u8], kind: &str| json!({ "encoding": "base64", "data": STANDARD.encode(bytes), "contentType": kind });
    // A blob is named after what is in it, which must not be read as text.
    if folder == "blobs" || folder.ends_with("/blobs") {
        return as_bytes(&bytes, ANY);
    }
    if let Some(kind) = picture {
        return as_bytes(&bytes, kind);
    }
    match String::from_utf8(bytes) {
        Ok(text) => json!(text),
        Err(err) => as_bytes(err.as_bytes(), ANY),
    }
}

/// The folder that all of these are in.
fn root_of(paths: &[String]) -> Option<String> {
    let (first, _) = paths.first()?.split_once('/')?;
    let is_in = |path: &String| path.split_once('/').is_some_and(|(top, _)| top == first);
    paths.iter().all(is_in).then(|| first.to_owned())
}

/// Read all that is in a zip file. It takes as long as there is much in it.
pub(crate) fn unpack(bytes: &[u8], limits: Limits) -> Unzipped<Unpacked> {
    let (end, entries) = directory(bytes)?;
    let (mut paths, mut contents) = (Vec::new(), Vec::new());
    let (mut at, mut count, mut total) = (0, 0, 0_usize);
    while at < end {
        if u32_at(bytes, at)? != LOCAL {
            return Err("Invalid zip archive: unsupported local file header.".to_owned());
        }
        let (flags, method) = (u16_at(bytes, at + 6)?, u16_at(bytes, at + 8)?);
        let (sum, size) = (u32_at(bytes, at + 14)?, size_at(bytes, at + 18)?);
        let name_size = usize::from(u16_at(bytes, at + 26)?);
        let extra_size = usize::from(u16_at(bytes, at + 28)?);
        if flags & HAS_DESCRIPTOR != 0 {
            return Err("Unsupported zip archive: data descriptors are not supported.".to_owned());
        }
        if entries.get(&at) != Some(&sum) {
            return Err(
                "Invalid zip archive: central directory does not match its local entries."
                    .to_owned(),
            );
        }
        count += 1;
        let name_at = at + LOCAL_SIZE;
        let body_at = name_at + name_size + extra_size;
        let next = body_at.checked_add(size).filter(|next| *next <= end);
        let next = next.ok_or("Invalid zip archive: truncated file contents.")?;
        let name = String::from_utf8_lossy(&bytes[name_at..name_at + name_size]);
        let path = clean(&name);
        let is_folder = name.ends_with(['/', '\\']);
        if !path.is_empty() && !is_folder {
            // The rest of what may come out at all is also a limit.
            let most = limits.entry.min(limits.total - total);
            let content = unpacked(method, &bytes[body_at..next], most)?;
            let mut read = flate2::Crc::new();
            read.update(&content);
            if read.sum() != sum {
                return Err(format!(
                    "Invalid zip archive: CRC-32 mismatch for \"{path}\"."
                ));
            }
            total += content.len();
            contents.push(entry(&path, content));
            paths.push(path);
        }
        at = next;
    }
    if count != entries.len() {
        return Err(format!(
            "Invalid zip archive: central directory declares {} entries but {count} local entries \
             were read (truncated or corrupt).",
            entries.len()
        ));
    }
    let root = root_of(&paths);
    let mut files = Map::new();
    for (path, content) in paths.into_iter().zip(contents) {
        let path = match &root {
            Some(root) => path[root.len() + 1..].to_owned(),
            None => path,
        };
        if files.insert(path.clone(), content).is_some() {
            return Err(format!(
                "Invalid zip archive: duplicate entry path \"{path}\"."
            ));
        }
    }
    Ok(Unpacked { root, files })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;

    use super::*;

    const LIMITS: Limits = Limits {
        entry: 1000,
        total: 1500,
    };

    fn deflated(bytes: &[u8]) -> Vec<u8> {
        let level = flate2::Compression::default();
        let mut writer = flate2::write::DeflateEncoder::new(Vec::new(), level);
        writer.write_all(bytes).unwrap();
        writer.finish().unwrap()
    }

    /// A zip file as the original writes it. Long texts are packed.
    pub(crate) fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut all, mut directory) = (Vec::new(), Vec::new());
        for (path, content) in files {
            let mut sum = flate2::Crc::new();
            sum.update(content);
            let (method, body) = match content.len() {
                0..50 => (STORED, content.to_vec()),
                _ => (DEFLATED, deflated(content)),
            };
            let begins = all.len() as u32;
            let mut about = Vec::new();
            for word in [20, 0, method, 0, 0] {
                about.extend(word.to_le_bytes());
            }
            for number in [sum.sum(), body.len() as u32, content.len() as u32] {
                about.extend(number.to_le_bytes());
            }
            for word in [path.len() as u16, 0] {
                about.extend(word.to_le_bytes());
            }
            all.extend(LOCAL.to_le_bytes());
            all.extend(&about);
            all.extend(path.as_bytes());
            all.extend(body);
            directory.extend(CENTRAL.to_le_bytes());
            directory.extend(20_u16.to_le_bytes());
            directory.extend(&about);
            directory.extend([0; 10]);
            directory.extend(begins.to_le_bytes());
            directory.extend(path.as_bytes());
        }
        let count = files.len() as u16;
        let start = all.len() as u32;
        all.extend(&directory);
        all.extend(END.to_le_bytes());
        for word in [0, 0, count, count] {
            all.extend(word.to_le_bytes());
        }
        for number in [directory.len() as u32, start] {
            all.extend(number.to_le_bytes());
        }
        all.extend([0, 0]);
        all
    }

    #[test]
    fn all_that_is_in_a_zip_file_is_read() {
        let long = "word ".repeat(100);
        let bytes = zip(&[
            ("acme/", b""),
            ("acme/COMPANY.md", b"Hi"),
            ("acme//docs\\long.md", long.as_bytes()),
            ("acme/logo.PNG", b"x"),
            ("acme/blobs/abc.md", b"text"),
            ("acme/odd.txt", &[0xff, 0x00]),
        ]);
        let Unpacked { root, files } = unpack(&bytes, LIMITS).unwrap();
        assert_eq!(root.as_deref(), Some("acme"));
        let as_bytes = |data: &str, kind: &str| json!({ "encoding": "base64", "data": data, "contentType": kind });
        let any = "application/octet-stream";
        let expected = json!({
            "COMPANY.md": "Hi",
            "docs/long.md": long,
            "logo.PNG": as_bytes("eA==", "image/png"),
            "blobs/abc.md": as_bytes("dGV4dA==", any),
            "odd.txt": as_bytes("/wA=", any),
        });
        assert_eq!(Value::Object(files), expected);
        let flat = unpack(&zip(&[("a/b", b"1"), ("c", b"2")]), LIMITS).unwrap();
        assert_eq!(flat.root, None);
        assert_eq!(flat.files.len(), 2);
    }

    #[test]
    fn a_part_of_a_zip_file_is_none() {
        let whole = zip(&[("a", b"1"), ("b", "long ".repeat(50).as_bytes())]);
        assert!(unpack(&whole, LIMITS).is_ok());
        for length in 0..whole.len() {
            assert!(unpack(&whole[..length], LIMITS).is_err(), "{length}");
        }
        // Whatever is changed, it is refused or read as it was.
        for at in 0..whole.len() {
            let mut other = whole.clone();
            other[at] ^= 0x5a;
            if let Ok(read) = unpack(&other, LIMITS) {
                assert_eq!(read.files.len(), 2, "{at}");
            }
        }
        // The first entry is gone, and the directory does not say so.
        let one = zip(&[("a", b"1")]);
        let two = zip(&[("a", b"1"), ("b", b"2")]);
        let mut forged = one[..32].to_vec();
        forged.extend(&two[64..]);
        assert!(unpack(&forged, LIMITS).is_err());
        assert!(unpack(&zip(&[("a/b", b"1"), ("a//b", b"2")]), LIMITS).is_err());
    }

    #[test]
    fn little_does_not_become_too_much() {
        let zeros = |count: usize| vec![b'0'; count];
        let (one, more) = (zeros(1000), zeros(1001));
        assert!(unpack(&zip(&[("a", &one)]), LIMITS).is_ok());
        assert!(unpack(&zip(&[("a", &more)]), LIMITS).is_err());
        assert!(unpack(&zip(&[("a", &one), ("b", &one[..500])]), LIMITS).is_ok());
        assert!(unpack(&zip(&[("a", &one), ("b", &one[..501])]), LIMITS).is_err());
    }
}
