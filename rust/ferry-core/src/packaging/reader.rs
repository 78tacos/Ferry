//! Reads a package strictly front to back. Each entry's content must be read (or is skipped) before the next.

use std::io::{self, BufReader, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::crypto::{self, AeadReader};
use super::{
    ABORTED_CHUNK, CAPTURE_INFO_ENTRY, CHUNK_SIZE, CURRENT_VERSION, END_RECORD, ENTRY_RECORD, EntryHeader, EntryKind,
    HEADER_CHECK_LENGTH, MAGIC, MANIFEST_ENTRY, MAX_HEADER_LENGTH, PackageFooter, PackageHeader, header_check, split,
};
use crate::error::{Error, Result};
use crate::json;
use crate::model::Inventory;
use crate::time::Timestamp;

/// What the capture side recorded about the capture itself: which items it included and any problems.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CaptureInfo {
    pub included_item_ids: Vec<String>,
    pub modes: std::collections::BTreeMap<String, String>,
    pub estimated_bytes: i64,
}

/// One entry's header. Its content is read through the [`PackageReader`] it came from.
#[derive(Clone, Debug)]
pub struct PackageEntry {
    pub header: EntryHeader,
}

impl PackageEntry {
    pub fn name(&self) -> &str {
        &self.header.name
    }

    pub fn item_id(&self) -> &str {
        &self.header.item_id
    }

    pub fn kind(&self) -> EntryKind {
        self.header.kind
    }

    pub fn created(&self) -> Timestamp {
        self.header.created()
    }

    pub fn modified(&self) -> Timestamp {
        self.header.modified()
    }

    pub fn attributes(&self) -> u32 {
        self.header.attributes as u32
    }

    pub fn meta(&self, key: &str) -> Option<&str> {
        self.header.get_meta(key)
    }
}

enum Body<R: Read> {
    Plain(BufReader<R>),
    Encrypted(Box<AeadReader<R>>),
}

impl<R: Read> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Body::Plain(r) => r.read(buf),
            Body::Encrypted(r) => r.read(buf),
        }
    }
}

/// Where the current entry's content stands.
struct Content {
    hash: Sha256,
    chunk: Vec<u8>,
    len: usize,
    pos: usize,
    done: bool,
    started: bool,
    /// The SHA-256 stored after the content, once the content was read to the end and matched it.
    recorded: Option<[u8; 32]>,
}

pub type ProgressFn = Box<dyn FnMut(i64) + Send>;

pub struct PackageReader<R: Read = Box<dyn Read + Send>> {
    body: Body<R>,
    header: PackageHeader,
    footer: Option<PackageFooter>,
    content_bytes: i64,
    progress: Option<ProgressFn>,
    ended: bool,
    entries_read: i32,
    content: Option<Content>,
    /// An entry read ahead while looking for optional manifest entries; returned by the next `next_entry`.
    pending: Option<PackageEntry>,
    packed: Vec<u8>,
}

fn incomplete() -> Error {
    Error::invalid("The migration file is incomplete: it ends unexpectedly.")
}

/// Turns a failure of the underlying stream into the right error: damage found by the decryption layer stays
/// `InvalidData`; anything else (a network drop, a removed drive) is `PackageRead`.
fn from_body_error(e: io::Error) -> Error {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        return incomplete();
    }
    match Error::from_io(e) {
        Error::Io(io) => Error::PackageRead(io),
        other => other,
    }
}

impl Error {
    /// Recovers a Ferry error that travelled inside an `io::Error` (from a `Read` implementation).
    pub fn from_io(e: io::Error) -> Error {
        if e.get_ref().is_some_and(|inner| inner.is::<Error>()) {
            let inner = e.into_inner().expect("checked above");
            return *inner.downcast::<Error>().expect("checked above");
        }
        Error::Io(e)
    }

    /// Wraps a Ferry error so it can travel through `io::Read`/`io::Write` and come back out with `from_io`.
    pub fn into_io(self) -> io::Error {
        match self {
            Error::Io(e) => e,
            other => {
                let kind = if matches!(other, Error::InvalidData(_)) {
                    io::ErrorKind::InvalidData
                } else {
                    io::ErrorKind::Other
                };
                io::Error::new(kind, other)
            }
        }
    }
}

impl<R: Read> PackageReader<R> {
    /// Reads the plaintext header. `password` is asked for only when the package is encrypted.
    pub fn open(mut input: R, password: impl FnOnce(&PackageHeader) -> Option<String>) -> Result<Self> {
        let mut prefix = [0u8; 12];
        match input.read_exact(&mut prefix) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(Error::invalid("This is not a Ferry migration file (it is empty or too short)."));
            }
            Err(e) => return Err(Error::PackageRead(e)),
        }
        if &prefix[..8] != MAGIC {
            return Err(Error::invalid("This is not a Ferry migration file."));
        }
        let header_length = i32::from_le_bytes(prefix[8..12].try_into().unwrap());
        if header_length <= 0 || header_length > MAX_HEADER_LENGTH {
            return Err(Error::invalid("The migration file header is damaged."));
        }
        let mut header_bytes = vec![0u8; header_length as usize];
        match input.read_exact(&mut header_bytes) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(Error::invalid("The migration file header is damaged."));
            }
            Err(e) => return Err(Error::PackageRead(e)),
        }
        let header: PackageHeader =
            json::from_bytes(&header_bytes).map_err(|_| Error::invalid("The migration file header is damaged."))?;
        if header.format_version > CURRENT_VERSION {
            return Err(Error::invalid(format!(
                "This migration file was made by a newer version of Ferry (format {}). Update Ferry on this PC.",
                header.format_version
            )));
        }

        let body = match &header.encryption {
            Some(enc) => {
                let pw = password(&header).filter(|p| !p.is_empty()).ok_or(Error::PasswordRequired)?;
                let key = crypto::derive_key(&pw, enc)?;
                let aad: [u8; 32] = Sha256::digest(&header_bytes).into();
                Body::Encrypted(Box::new(AeadReader::new(
                    input,
                    &key,
                    crypto::nonce_prefix(enc)?,
                    enc.segment_size as usize,
                    aad,
                )))
            }
            None => Body::Plain(BufReader::with_capacity(1 << 20, input)),
        };
        Ok(Self {
            body,
            header,
            footer: None,
            content_bytes: 0,
            progress: None,
            ended: false,
            entries_read: 0,
            content: None,
            pending: None,
            packed: Vec::new(),
        })
    }

    pub fn header(&self) -> &PackageHeader {
        &self.header
    }

    pub fn footer(&self) -> Option<&PackageFooter> {
        self.footer.as_ref()
    }

    /// Uncompressed content bytes read so far.
    pub fn content_bytes(&self) -> i64 {
        self.content_bytes
    }

    pub fn set_progress(&mut self, progress: impl FnMut(i64) + Send + 'static) {
        self.progress = Some(Box::new(progress));
    }

    /// Returns the next entry, or None after the end record. Unread content of the previous entry is skipped.
    pub fn next_entry(&mut self) -> Result<Option<PackageEntry>> {
        if let Some(p) = self.pending.take() {
            return Ok(Some(p));
        }
        if self.ended {
            return Ok(None);
        }
        self.skip_content()?;
        self.content = None;

        let mut record = [0u8; 1];
        if let Err(e) = self.read_exact(&mut record) {
            return Err(match e {
                Error::InvalidData(_) => Error::invalid(
                    "The migration file is incomplete: it ends before its final record. It may have been cut short while being saved or copied.",
                ),
                other => other,
            });
        }
        let record = record[0];
        if record != ENTRY_RECORD && record != END_RECORD {
            return Err(Error::invalid(format!("The migration file is damaged (unknown record type {record}).")));
        }
        let length = self.read_i32()?;
        if !(0..=MAX_HEADER_LENGTH).contains(&length) {
            return Err(Error::invalid("The migration file is damaged (bad record length)."));
        }
        let mut bytes = vec![0u8; length as usize];
        self.read_exact(&mut bytes)?;
        let mut check = [0u8; HEADER_CHECK_LENGTH];
        self.read_exact(&mut check)?;
        if check != header_check(&bytes) {
            return Err(Error::invalid("The migration file is damaged (a record failed its integrity check)."));
        }

        let unreadable = |e: Error| Error::invalid(format!("The migration file is damaged (unreadable record: {e})."));
        if record == END_RECORD {
            let footer: PackageFooter = json::from_bytes(&bytes).map_err(unreadable)?;
            self.ended = true;
            if footer.entry_count != self.entries_read {
                let expected = footer.entry_count;
                self.footer = Some(footer);
                return Err(Error::invalid(format!(
                    "The migration file is damaged: it should hold {expected} entries but {} were found.",
                    self.entries_read
                )));
            }
            self.footer = Some(footer);
            return Ok(None);
        }
        let header: EntryHeader = json::from_bytes(&bytes).map_err(unreadable)?;
        self.entries_read += 1;
        self.content = header.has_content().then(|| Content {
            hash: Sha256::new(),
            chunk: Vec::new(),
            len: 0,
            pos: 0,
            done: false,
            started: false,
            recorded: None,
        });
        Ok(Some(PackageEntry { header }))
    }

    /// Reads the current entry's content. Reading it to the end verifies the SHA-256 recorded by the writer.
    pub fn read_content(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let Some(c) = self.content.as_mut() else {
                return Ok(0);
            };
            c.started = true;
            if c.pos < c.len {
                let n = buf.len().min(c.len - c.pos);
                buf[..n].copy_from_slice(&c.chunk[c.pos..c.pos + n]);
                c.pos += n;
                return Ok(n);
            }
            if c.done {
                return Ok(0);
            }
            self.next_chunk(true)?;
        }
    }

    /// The SHA-256 the writer stored after the current entry's content, once that content has been read to the end
    /// (and matched it).
    pub fn content_hash(&self) -> Option<[u8; 32]> {
        self.content.as_ref().and_then(|c| c.recorded)
    }

    /// True once any of the current entry's content has been read or skipped.
    pub fn content_started(&self) -> bool {
        self.content.as_ref().is_some_and(|c| c.started || c.done)
    }

    /// The current entry's content as an `io::Read`. Errors come back out with `Error::from_io`.
    pub fn content(&mut self) -> ContentReader<'_, R> {
        ContentReader { reader: self }
    }

    pub fn read_all_bytes(&mut self, length_hint: i64) -> Result<Vec<u8>> {
        // The recorded length is only a hint (and could be damaged); don't let it size a huge buffer up front.
        let mut out = Vec::with_capacity(length_hint.clamp(0, 16 << 20) as usize);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = self.read_content(&mut buf)?;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n]);
        }
    }

    pub fn read_json<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        json::from_bytes(&self.read_all_bytes(0)?)
    }

    /// Copies the rest of the current entry's content to `out`. Package problems come back as their own errors;
    /// failures writing to `out` come back as `Error::Io`.
    pub fn copy_content_to(&mut self, out: &mut dyn Write) -> Result<u64> {
        let mut total = 0u64;
        loop {
            let Some(c) = self.content.as_mut() else {
                return Ok(total);
            };
            if c.pos < c.len {
                out.write_all(&c.chunk[c.pos..c.len])?;
                total += (c.len - c.pos) as u64;
                c.pos = c.len;
                continue;
            }
            if c.done {
                return Ok(total);
            }
            c.started = true;
            self.next_chunk(true)?;
        }
    }

    /// Discards whatever content of the current entry has not been read, without verifying it.
    pub fn skip_content(&mut self) -> Result<()> {
        while let Some(c) = self.content.as_mut() {
            if c.done {
                break;
            }
            c.pos = c.len;
            self.next_chunk(false)?;
        }
        Ok(())
    }

    fn next_chunk(&mut self, decode: bool) -> Result<()> {
        let n = self.read_i32()?;
        let verify = decode;
        if n == ABORTED_CHUNK {
            let c = self.content.as_mut().expect("reading content");
            c.done = true;
            c.len = 0;
            c.pos = 0;
            return if decode && verify { Err(Error::EntryAborted) } else { Ok(()) };
        }
        if n == 0 {
            let mut expected = [0u8; 32];
            self.read_exact(&mut expected)?;
            let c = self.content.as_mut().expect("reading content");
            c.done = true;
            c.len = 0;
            c.pos = 0;
            let actual: [u8; 32] = std::mem::take(&mut c.hash).finalize().into();
            if verify && actual != expected {
                return Err(Error::invalid(
                    "A file in the migration package failed its integrity check; the package is damaged.",
                ));
            }
            if verify {
                c.recorded = Some(expected);
            }
            return Ok(());
        }

        let (raw_length, stored_length) = if n > 0 { (n, n) } else { (self.read_i32()?, n.wrapping_neg()) };
        let max = (CHUNK_SIZE * 2) as i32;
        if stored_length <= 0 || stored_length > max || raw_length <= 0 || raw_length > max {
            return Err(Error::invalid("The migration file is damaged (bad chunk length)."));
        }
        let (raw, stored) = (raw_length as usize, stored_length as usize);

        let mut chunk = std::mem::take(&mut self.content.as_mut().expect("reading content").chunk);
        if chunk.len() < raw {
            chunk.resize(raw.max(CHUNK_SIZE), 0);
        }
        let result = if n > 0 {
            self.read_exact(&mut chunk[..stored])
        } else {
            let mut packed = std::mem::take(&mut self.packed);
            packed.resize(stored, 0);
            let r = self.read_exact(&mut packed[..stored]).and_then(|_| {
                if decode && !brotli_decompress(&packed[..stored], &mut chunk[..raw]) {
                    Err(Error::invalid("The migration file is damaged (a compressed block could not be decoded)."))
                } else {
                    Ok(())
                }
            });
            self.packed = packed;
            r
        };
        let c = self.content.as_mut().expect("reading content");
        if decode {
            c.hash.update(&chunk[..raw]);
        }
        c.len = if decode { raw } else { 0 };
        c.pos = 0;
        c.chunk = chunk;
        result?;
        self.content_bytes += raw as i64;
        if let Some(progress) = self.progress.as_mut() {
            progress(self.content_bytes);
        }
        Ok(())
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        self.body.read_exact(buf).map_err(from_body_error)
    }

    fn read_i32(&mut self) -> Result<i32> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(i32::from_le_bytes(b))
    }

    /// Reads the manifest entries that every package starts with.
    pub fn read_manifest(&mut self) -> Result<(Inventory, Option<CaptureInfo>)> {
        let first = self.next_entry()?;
        if first.as_ref().map(|e| e.name()) != Some(MANIFEST_ENTRY) {
            return Err(Error::invalid("The migration file has no inventory; it may be damaged."));
        }
        let inventory: Inventory = self.read_json()?;
        let second = self.next_entry()?;
        let capture = match second {
            Some(e) if e.name() == CAPTURE_INFO_ENTRY => Some(self.read_json::<CaptureInfo>()?),
            other => {
                self.pending = other;
                None
            }
        };
        Ok((inventory, capture))
    }
}

impl PackageReader<Box<dyn Read + Send>> {
    /// Opens a package file (joining its split parts when it has them).
    pub fn open_file(path: &Path, password: Option<&str>) -> Result<Self> {
        let input = split::open_read(path)?;
        let password = password.map(str::to_string);
        Self::open(input, move |_| password)
    }

    /// Opens a package file and reads just its header and inventory.
    pub fn read_manifest_file(
        path: &Path,
        password: Option<&str>,
    ) -> Result<(PackageHeader, Inventory, Option<CaptureInfo>)> {
        let mut reader = Self::open_file(path, password)?;
        let (inventory, capture) = reader.read_manifest()?;
        Ok((reader.header.clone(), inventory, capture))
    }
}

/// The current entry's content as an `io::Read`.
pub struct ContentReader<'a, R: Read> {
    reader: &'a mut PackageReader<R>,
}

impl<R: Read> Read for ContentReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read_content(buf).map_err(Error::into_io)
    }
}

fn brotli_decompress(packed: &[u8], out: &mut [u8]) -> bool {
    let expected = out.len();
    let mut cursor = io::Cursor::new(out);
    brotli::BrotliDecompress(&mut &packed[..], &mut cursor).is_ok() && cursor.position() as usize == expected
}
