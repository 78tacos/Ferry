use std::io::{self, Cursor, Read};

use super::*;
use crate::error::Error;
use crate::time::{Civil, Timestamp};

fn created() -> Timestamp {
    Timestamp::from_civil(Civil { year: 2024, month: 3, day: 1, hour: 8, minute: 30, second: 0, fraction: 0 })
}

fn modified() -> Timestamp {
    Timestamp::from_civil(Civil { year: 2025, month: 7, day: 9, hour: 17, minute: 5, second: 0, fraction: 0 })
}

fn compressible(size: usize) -> Vec<u8> {
    "Ferry moves your stuff. ".repeat(size / 24 + 1).into_bytes()[..size].to_vec()
}

pub(crate) fn noise(size: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ size as u64;
    (0..size)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn meta(attributes: u32, length: usize) -> FileMeta {
    FileMeta { attributes, created: created(), modified: modified(), length: length as i64 }
}

fn write_package(password: Option<&str>, compressed: bool, write: impl FnOnce(&mut PackageWriter<Vec<u8>>)) -> Vec<u8> {
    let header = PackageHeader { source_computer: "OLDPC".into(), compressed, ..PackageHeader::default() };
    let mut writer = PackageWriter::create(Vec::new(), header, password).unwrap();
    write(&mut writer);
    writer.complete(false).unwrap();
    writer.into_inner().unwrap()
}

fn open(package: &[u8], password: Option<&str>) -> crate::Result<PackageReader<Cursor<Vec<u8>>>> {
    let password = password.map(str::to_string);
    PackageReader::open(Cursor::new(package.to_vec()), move |_| password)
}

fn read_all<R: Read>(reader: &mut PackageReader<R>) -> crate::Result<()> {
    while reader.next_entry()?.is_some() {
        reader.read_all_bytes(0)?;
    }
    Ok(())
}

pub(crate) fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ferry-rs-test-{name}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn round_trips_every_kind_of_entry() {
    for (password, compressed) in [(None, true), (None, false), (Some("s3cret pässword"), true)] {
        let text = compressible(3 * CHUNK_SIZE + 1234);
        let random = noise(CHUNK_SIZE + 77);
        let package = write_package(password, compressed, |w| {
            let data: std::collections::BTreeMap<&str, &str> = [("hello", "world")].into();
            w.write_json("test/data.json", "item:1", &data, None).unwrap();
            let extra: crate::json::CiMap = [("src", r"C:\x\big.txt")].into_iter().collect();
            w.write_file("test/files/big.txt", "item:2", &mut &text[..], meta(0x1 | 0x20, text.len()), Some(extra))
                .unwrap();
            w.write_file("test/files/photo.jpg", "item:2", &mut &random[..], meta(0x80, random.len()), None).unwrap();
            w.write_file("test/files/empty.txt", "item:2", &mut io::empty(), meta(0x80, 0), None).unwrap();
            w.write_directory("test/files/emptydir", "item:2", meta(0x10, 0)).unwrap();
        });

        let mut reader = open(&package, password).unwrap();
        assert_eq!(reader.header().source_computer, "OLDPC");
        assert_eq!(reader.header().encryption.is_some(), password.is_some());

        let data = reader.next_entry().unwrap().unwrap();
        assert_eq!(data.kind(), EntryKind::Data);
        let map: std::collections::BTreeMap<String, String> = reader.read_json().unwrap();
        assert_eq!(map["hello"], "world");

        let big = reader.next_entry().unwrap().unwrap();
        assert_eq!(big.name(), "test/files/big.txt");
        assert_eq!(big.item_id(), "item:2");
        assert_eq!(big.modified(), modified());
        assert_eq!(big.created(), created());
        assert!(big.attributes() & 0x1 != 0);
        assert_eq!(big.meta("SRC"), Some(r"C:\x\big.txt"));
        assert_eq!(reader.read_all_bytes(big.header.length).unwrap(), text);

        reader.next_entry().unwrap().unwrap();
        assert_eq!(reader.read_all_bytes(0).unwrap(), random);

        reader.next_entry().unwrap().unwrap();
        assert!(reader.read_all_bytes(0).unwrap().is_empty());

        let dir = reader.next_entry().unwrap().unwrap();
        assert_eq!(dir.kind(), EntryKind::Directory);

        assert!(reader.next_entry().unwrap().is_none());
        assert_eq!(reader.footer().unwrap().entry_count, 5);
        assert!(!reader.footer().unwrap().cancelled);
    }
}

#[test]
fn compresses_text_but_stores_noise_as_is() {
    let text = compressible(4 * CHUNK_SIZE);
    let random = noise(4 * CHUNK_SIZE);
    let a = write_package(None, true, |w| {
        w.write_file("t/a.txt", "i", &mut &text[..], meta(0, text.len()), None).unwrap();
    });
    let b = write_package(None, true, |w| {
        w.write_file("t/a.bin", "i", &mut &random[..], meta(0, random.len()), None).unwrap();
    });
    assert!(a.len() < text.len() / 10);
    assert!(b.len() >= random.len() && b.len() <= random.len() + 4096);
}

#[test]
fn skipping_content_leaves_the_reader_on_the_next_entry() {
    let package = write_package(None, true, |w| {
        w.write_file("t/skip.txt", "i", &mut &compressible(2 * CHUNK_SIZE)[..], meta(0, 0), None).unwrap();
        w.write_data("t/keep.txt", "i", b"kept", None).unwrap();
    });
    let mut reader = open(&package, None).unwrap();
    reader.next_entry().unwrap(); // never read its content
    reader.next_entry().unwrap().unwrap();
    assert_eq!(reader.read_all_bytes(0).unwrap(), b"kept");
}

#[test]
fn wrong_or_missing_password_is_reported_clearly() {
    let package = write_package(Some("right"), true, |w| w.write_data("t/x", "i", &[1, 2, 3], None).unwrap());
    assert!(matches!(open(&package, Some("wrong")), Err(Error::WrongPassword)));
    assert!(matches!(open(&package, None), Err(Error::PasswordRequired)));
}

#[test]
fn tampered_encrypted_package_is_rejected() {
    let mut package =
        write_package(Some("pw"), true, |w| w.write_data("t/x", "i", &compressible(100_000), None).unwrap());
    let at = package.len() - 40;
    package[at] ^= 0x55;
    let mut reader = open(&package, Some("pw")).unwrap();
    assert!(matches!(read_all(&mut reader), Err(Error::InvalidData(_))));
}

#[test]
fn tampered_plain_package_fails_its_checksum() {
    let content = noise(50_000);
    let mut package = write_package(None, false, |w| {
        w.write_file("t/x.bin", "i", &mut &content[..], meta(0, content.len()), None).unwrap();
    });
    let at = package.len() / 2;
    package[at] ^= 0xFF;
    let mut reader = open(&package, None).unwrap();
    reader.next_entry().unwrap().unwrap();
    assert!(matches!(reader.read_all_bytes(0), Err(Error::InvalidData(_))));
}

#[test]
fn truncated_package_is_reported_as_incomplete() {
    for password in [None, Some("pw")] {
        let package = write_package(password, true, |w| {
            for i in 0..5 {
                w.write_data(&format!("t/{i}"), "i", &noise(200_000 + i), None).unwrap();
            }
        });
        let truncated = &package[..package.len() * 2 / 3];
        let mut reader = open(truncated, password).unwrap();
        match read_all(&mut reader) {
            Err(Error::InvalidData(text)) => assert!(text.contains("incomplete") || text.contains("damaged"), "{text}"),
            other => panic!("expected incomplete, got {other:?}"),
        }
    }
}

/// Returns some data, then fails like a file locked part-way through.
struct FailingReader {
    position: usize,
    fail_after: usize,
}

impl Read for FailingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.fail_after {
            return Err(io::Error::from_raw_os_error(33));
        }
        let n = buf.len().min(self.fail_after - self.position);
        buf[..n].fill(7);
        self.position += n;
        Ok(n)
    }
}

#[test]
fn file_that_fails_mid_read_is_abandoned_without_breaking_the_package() {
    let package = write_package(None, true, |w| {
        let mut failing = FailingReader { position: 0, fail_after: CHUNK_SIZE + 10 };
        assert!(matches!(w.write_file("t/locked.db", "i", &mut failing, meta(0, 0), None), Err(Error::SourceRead(_))));
        w.write_data("t/after", "i", b"still here", None).unwrap();
    });
    let mut reader = open(&package, None).unwrap();
    reader.next_entry().unwrap().unwrap();
    assert!(matches!(reader.read_all_bytes(0), Err(Error::EntryAborted)));
    reader.next_entry().unwrap().unwrap();
    assert_eq!(reader.read_all_bytes(0).unwrap(), b"still here");
}

#[test]
fn split_files_read_back_as_one() {
    let dir = temp_dir("split");
    let path = dir.join("m.ferry");
    let content = noise(900_000);
    {
        let stream = split::open_write(&path, Some(200_000)).unwrap();
        let header = PackageHeader { split_part_size: Some(200_000), ..PackageHeader::default() };
        let mut writer = PackageWriter::create(stream, header, Some("pw")).unwrap();
        writer.write_file("t/a.bin", "i", &mut &content[..], meta(0, content.len()), None).unwrap();
        writer.complete(false).unwrap();
    }
    assert!(split::existing_parts(&path).len() >= 5);
    let mut reader = PackageReader::open_file(&path, Some("pw")).unwrap();
    reader.next_entry().unwrap().unwrap();
    assert_eq!(reader.read_all_bytes(0).unwrap(), content);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stale_extra_parts_are_removed_when_overwriting() {
    let dir = temp_dir("split-stale");
    let path = dir.join("m.ferry");
    std::fs::write(split::part_path(&path, 2), "old").unwrap();
    std::fs::write(split::part_path(&path, 3), "old").unwrap();
    {
        let stream = split::open_write(&path, None).unwrap();
        PackageWriter::create(stream, PackageHeader::default(), None).unwrap().complete(false).unwrap();
    }
    assert_eq!(split::existing_parts(&path).len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stray_parts_next_to_a_single_file_package_are_ignored() {
    let dir = temp_dir("split-stray");
    let path = dir.join("m.ferry");
    {
        let stream = split::open_write(&path, None).unwrap();
        let mut writer = PackageWriter::create(stream, PackageHeader::default(), Some("pw")).unwrap();
        writer.write_data("t/x", "i", &noise(10_000), None).unwrap();
        writer.complete(false).unwrap();
    }
    // An old split migration's leftovers, copied next to it later.
    std::fs::write(split::part_path(&path, 2), noise(5000)).unwrap();
    let mut reader = PackageReader::open_file(&path, Some("pw")).unwrap();
    reader.next_entry().unwrap().unwrap();
    assert_eq!(reader.read_all_bytes(0).unwrap().len(), 10_000);
    assert!(reader.next_entry().unwrap().is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn damaged_record_headers_are_caught_in_plain_packages() {
    let mut package = write_package(None, false, |w| {
        w.write_data("files/S-1-5-21-1/kf/Documents/a.txt", "files:a", &noise(100), None).unwrap()
    });
    let at = package.windows(9).position(|w| w == b"Documents").unwrap();
    package[at + 5] ^= 0x01;
    let mut reader = open(&package, None).unwrap();
    assert!(matches!(reader.next_entry(), Err(Error::InvalidData(_))));
}

#[test]
fn window_matches_dotnet() {
    assert_eq!(writer::window_for(CHUNK_SIZE), 21);
    assert_eq!(writer::window_for(1), 10);
    assert_eq!(writer::window_for(5000), 14);
}
