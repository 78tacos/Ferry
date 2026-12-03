//! Writes a package sequentially to any stream: a file, a set of split files, or a network channel.

use std::io::{self, BufWriter, Read, Write};

use sha2::{Digest, Sha256};

use super::crypto::{self, AeadWriter};
use super::{
    ABORTED_CHUNK, CHUNK_SIZE, END_RECORD, ENTRY_RECORD, EntryHeader, EntryKind, MAGIC, PackageFooter, PackageHeader,
    header_check, is_incompressible,
};
use crate::error::{CancelToken, Error, Result};
use crate::json::{self, CiMap};
use crate::time::Timestamp;

/// File-system metadata stored with a file entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileMeta {
    pub attributes: u32,
    pub created: Timestamp,
    pub modified: Timestamp,
    pub length: i64,
}

// One per package being written, so the size of the encrypting variant doesn't matter.
#[allow(clippy::large_enum_variant)]
enum Body<W: Write> {
    Plain(BufWriter<W>),
    Encrypted(AeadWriter<W>),
}

impl<W: Write> Write for Body<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Body::Plain(w) => w.write(buf),
            Body::Encrypted(w) => w.write(buf),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            Body::Plain(w) => w.write_all(buf),
            Body::Encrypted(w) => w.write_all(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Body::Plain(w) => w.flush(),
            Body::Encrypted(w) => w.flush(),
        }
    }
}

pub type ProgressFn = Box<dyn FnMut(i64) + Send>;

pub struct PackageWriter<W: Write = Box<dyn Write + Send>> {
    body: Body<W>,
    header: PackageHeader,
    compress: bool,
    content_bytes: i64,
    entry_count: i32,
    completed: bool,
    progress: Option<ProgressFn>,
    cancel: CancelToken,
    buffer: Vec<u8>,
    packed: Vec<u8>,
}

fn dest(e: io::Error) -> Error {
    Error::Destination(e)
}

impl<W: Write> PackageWriter<W> {
    /// Writes the plaintext header and sets up encryption when a password is given.
    pub fn create(mut output: W, mut header: PackageHeader, password: Option<&str>) -> Result<Self> {
        let key = match password {
            Some(p) if !p.is_empty() => {
                let (info, key) = crypto::create_for_password(p);
                header.encryption = Some(info);
                Some(key)
            }
            _ => {
                header.encryption = None;
                None
            }
        };
        let header_bytes = json::to_bytes(&header);
        let mut prefix = [0u8; 12];
        prefix[..8].copy_from_slice(MAGIC);
        prefix[8..].copy_from_slice(&(header_bytes.len() as i32).to_le_bytes());
        output.write_all(&prefix).map_err(dest)?;
        output.write_all(&header_bytes).map_err(dest)?;

        let body = match key {
            None => Body::Plain(BufWriter::with_capacity(1 << 20, output)),
            Some(key) => {
                let info = header.encryption.as_ref().expect("set above");
                let aad: [u8; 32] = Sha256::digest(&header_bytes).into();
                Body::Encrypted(AeadWriter::new(
                    output,
                    &key,
                    crypto::nonce_prefix(info)?,
                    info.segment_size as usize,
                    aad,
                ))
            }
        };
        let compress = header.compressed;
        Ok(Self {
            body,
            header,
            compress,
            content_bytes: 0,
            entry_count: 0,
            completed: false,
            progress: None,
            cancel: CancelToken::new(),
            buffer: Vec::new(),
            packed: Vec::new(),
        })
    }

    pub fn header(&self) -> &PackageHeader {
        &self.header
    }

    /// Uncompressed content bytes written so far (what progress bars measure against).
    pub fn content_bytes(&self) -> i64 {
        self.content_bytes
    }

    pub fn entry_count(&self) -> i32 {
        self.entry_count
    }

    /// Called after each chunk with the running content-byte total.
    pub fn set_progress(&mut self, progress: impl FnMut(i64) + Send + 'static) {
        self.progress = Some(Box::new(progress));
    }

    /// Long files stop between chunks once this is cancelled (the entry is marked abandoned first).
    pub fn set_cancel(&mut self, cancel: CancelToken) {
        self.cancel = cancel;
    }

    pub fn write_data(&mut self, name: &str, item_id: &str, data: &[u8], meta: Option<CiMap>) -> Result<()> {
        let header = EntryHeader {
            name: name.into(),
            item_id: item_id.into(),
            kind: EntryKind::Data,
            length: data.len() as i64,
            meta,
            ..EntryHeader::default()
        };
        self.write_entry(&header, Some(&mut &data[..]), true).map(|_| ())
    }

    pub fn write_json<T: serde::Serialize + ?Sized>(
        &mut self,
        name: &str,
        item_id: &str,
        value: &T,
        meta: Option<CiMap>,
    ) -> Result<()> {
        self.write_data(name, item_id, &json::to_bytes(value), meta)
    }

    /// Returns the number of content bytes actually read from `source`.
    pub fn write_file(
        &mut self,
        name: &str,
        item_id: &str,
        source: &mut dyn Read,
        meta: FileMeta,
        extra: Option<CiMap>,
    ) -> Result<i64> {
        let compressible = self.compress && !is_incompressible(name);
        let header = EntryHeader {
            name: name.into(),
            item_id: item_id.into(),
            kind: EntryKind::File,
            length: meta.length,
            attributes: meta.attributes as i32,
            created_ticks: meta.created.ticks(),
            modified_ticks: meta.modified.ticks(),
            meta: extra,
        };
        self.write_entry(&header, Some(source), compressible)
    }

    pub fn write_directory(&mut self, name: &str, item_id: &str, meta: FileMeta) -> Result<()> {
        let header = EntryHeader {
            name: name.into(),
            item_id: item_id.into(),
            kind: EntryKind::Directory,
            attributes: meta.attributes as i32,
            created_ticks: meta.created.ticks(),
            modified_ticks: meta.modified.ticks(),
            ..EntryHeader::default()
        };
        self.write_entry(&header, None, false).map(|_| ())
    }

    fn write_entry(&mut self, header: &EntryHeader, source: Option<&mut dyn Read>, compressible: bool) -> Result<i64> {
        if self.completed {
            return Err(Error::msg("The package has already been completed."));
        }
        let bytes = json::to_bytes(header);
        self.body.write_all(&[ENTRY_RECORD]).map_err(dest)?;
        self.write_i32(bytes.len() as i32)?;
        self.body.write_all(&bytes).map_err(dest)?;
        self.body.write_all(&header_check(&bytes)).map_err(dest)?;
        self.entry_count += 1;
        match source {
            None => Ok(0),
            Some(source) => self.write_content(source, compressible),
        }
    }

    fn write_content(&mut self, source: &mut dyn Read, mut compressible: bool) -> Result<i64> {
        let mut buffer = std::mem::take(&mut self.buffer);
        buffer.resize(CHUNK_SIZE, 0);
        let result = self.write_chunks(source, &mut buffer, &mut compressible);
        self.buffer = buffer;
        result
    }

    fn write_chunks(&mut self, source: &mut dyn Read, buffer: &mut [u8], compressible: &mut bool) -> Result<i64> {
        let mut hash = Sha256::new();
        let mut total = 0i64;
        loop {
            if self.cancel.is_cancelled() {
                // Keep the package readable: the reader discards an abandoned entry.
                self.write_i32(ABORTED_CHUNK)?;
                return Err(Error::Cancelled);
            }
            let n = match crypto::read_at_least(source, buffer) {
                Ok(n) => n,
                Err(e) => {
                    // Mark the entry as abandoned so the package stays readable; the reader discards it.
                    self.write_i32(ABORTED_CHUNK)?;
                    return Err(Error::SourceRead(e));
                }
            };
            if n == 0 {
                break;
            }
            let chunk = &buffer[..n];
            hash.update(chunk);

            let mut stored = false;
            if *compressible {
                // Quality 1 keeps up with gigabit networks and USB 3 drives; give up on data that doesn't shrink.
                if brotli_compress(chunk, window_for(n), &mut self.packed) && self.packed.len() < n - n / 10 {
                    let packed_len = self.packed.len() as i32;
                    self.write_i32(-packed_len)?;
                    self.write_i32(n as i32)?;
                    self.body.write_all(&self.packed).map_err(dest)?;
                    stored = true;
                } else {
                    *compressible = false;
                }
            }
            if !stored {
                self.write_i32(n as i32)?;
                self.body.write_all(chunk).map_err(dest)?;
            }

            total += n as i64;
            self.content_bytes += n as i64;
            if let Some(progress) = self.progress.as_mut() {
                progress(self.content_bytes);
            }
            if n < CHUNK_SIZE {
                break;
            }
        }
        self.write_i32(0)?;
        let digest: [u8; 32] = hash.finalize().into();
        self.body.write_all(&digest).map_err(dest)?;
        Ok(total)
    }

    /// Writes the end record. A package without one is reported as incomplete when read.
    pub fn complete(&mut self, cancelled: bool) -> Result<()> {
        if self.completed {
            return Ok(());
        }
        self.completed = true;
        let footer = json::to_bytes(&PackageFooter {
            entry_count: self.entry_count,
            content_bytes: self.content_bytes,
            completed_utc: Timestamp::now(),
            cancelled,
        });
        self.body.write_all(&[END_RECORD]).map_err(dest)?;
        self.write_i32(footer.len() as i32)?;
        self.body.write_all(&footer).map_err(dest)?;
        self.body.write_all(&header_check(&footer)).map_err(dest)?;
        match &mut self.body {
            Body::Encrypted(w) => {
                w.finish().map_err(dest)?;
                w.get_mut().flush().map_err(dest)
            }
            Body::Plain(w) => w.flush().map_err(dest),
        }
    }

    /// The underlying output, after [`PackageWriter::complete`].
    pub fn into_inner(self) -> Result<W> {
        match self.body {
            Body::Plain(w) => w.into_inner().map_err(|e| dest(e.into_error())),
            Body::Encrypted(w) => Ok(w.into_inner()),
        }
    }

    fn write_i32(&mut self, value: i32) -> Result<()> {
        self.body.write_all(&value.to_le_bytes()).map_err(dest)
    }
}

/// The smallest Brotli window that covers the chunk: a full 4 MB window costs a large allocation per call,
/// which dominated the time for folders of small files.
pub(crate) fn window_for(length: usize) -> i32 {
    let v = (length.max(2) - 1) as u32;
    let v = v.max(1);
    (32 - v.leading_zeros() as i32 + 1).clamp(10, 22)
}

fn brotli_compress(data: &[u8], window: i32, out: &mut Vec<u8>) -> bool {
    out.clear();
    let params =
        brotli::enc::BrotliEncoderParams { quality: 1, lgwin: window, size_hint: data.len(), ..Default::default() };
    brotli::BrotliCompress(&mut &data[..], out, &params).is_ok()
}
