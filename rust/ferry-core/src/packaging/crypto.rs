//! Password-based encryption for migration files: PBKDF2-SHA256 → AES-256-GCM in authenticated segments
//! (the "STREAM" construction): each segment's nonce carries its index and a last-segment flag, so
//! reordering, truncation and tampering are all detected.

use std::io::{self, Read, Write};

use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;
use unicode_normalization::UnicodeNormalization;

use super::EncryptionInfo;
use crate::error::{Error, Result};

pub const ITERATIONS: i32 = 600_000;
pub const SEGMENT_SIZE: i32 = 256 * 1024;
const NONCE_PREFIX_LENGTH: usize = 7;
const KEY_CHECK_LABEL: &[u8] = b"ferry-key-check-v1";
const TAG_SIZE: usize = 16;

pub(crate) fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

/// A 256-bit key that is wiped when dropped.
pub struct Key(pub [u8; 32]);

impl Drop for Key {
    fn drop(&mut self) {
        // Volatile writes so the compiler can't drop the wipe as a dead store.
        for b in self.0.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

pub fn create_for_password(password: &str) -> (EncryptionInfo, Key) {
    let mut salt = [0u8; 16];
    let mut prefix = [0u8; NONCE_PREFIX_LENGTH];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    rand::rngs::OsRng.fill_bytes(&mut prefix);
    let key = derive(password, &salt, ITERATIONS as u32);
    let info = EncryptionInfo {
        iterations: ITERATIONS,
        salt: b64().encode(salt),
        nonce_prefix: b64().encode(prefix),
        key_check: b64().encode(key_check(&key)),
        segment_size: SEGMENT_SIZE,
        ..EncryptionInfo::default()
    };
    (info, key)
}

pub fn derive_key(password: &str, info: &EncryptionInfo) -> Result<Key> {
    if info.algorithm != "AES-256-GCM-STREAM" || info.kdf != "PBKDF2-SHA256" {
        return Err(Error::invalid(format!("Unsupported encryption {}/{}.", info.algorithm, info.kdf)));
    }
    // The header isn't authenticated until the key is known, so refuse values that would stall or exhaust memory.
    if !(100_000..=10_000_000).contains(&info.iterations) || !(4096..=16 << 20).contains(&info.segment_size) {
        return Err(Error::invalid("The migration file header is damaged (implausible encryption settings)."));
    }
    let damaged = || Error::invalid("The migration file header is damaged.");
    let salt = b64().decode(&info.salt).map_err(|_| damaged())?;
    let expected = b64().decode(&info.key_check).map_err(|_| damaged())?;
    let key = derive(password, &salt, info.iterations as u32);
    if !constant_time_eq(&key_check(&key), &expected) {
        return Err(Error::WrongPassword);
    }
    Ok(key)
}

pub(crate) fn nonce_prefix(info: &EncryptionInfo) -> Result<[u8; NONCE_PREFIX_LENGTH]> {
    let bytes =
        b64().decode(&info.nonce_prefix).map_err(|_| Error::invalid("The migration file header is damaged."))?;
    bytes.try_into().map_err(|_| Error::invalid("The migration file header is damaged."))
}

fn derive(password: &str, salt: &[u8], iterations: u32) -> Key {
    let normalized: String = password.nfc().collect();
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(normalized.as_bytes(), salt, iterations, &mut key);
    Key(key)
}

fn key_check(key: &Key) -> [u8; 16] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&key.0).expect("HMAC takes any key length");
    mac.update(KEY_CHECK_LABEL);
    let full = mac.finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn build_nonce(prefix: &[u8; NONCE_PREFIX_LENGTH], counter: u32, last: bool) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..NONCE_PREFIX_LENGTH].copy_from_slice(prefix);
    nonce[NONCE_PREFIX_LENGTH..NONCE_PREFIX_LENGTH + 4].copy_from_slice(&counter.to_be_bytes());
    nonce[11] = last as u8;
    nonce
}

/// Encrypts everything written to it as AES-GCM segments. The last segment is always shorter than a full
/// one, which is how the reader recognises it; call [`AeadWriter::finish`] to write it.
pub struct AeadWriter<W: Write> {
    inner: W,
    cipher: Aes256Gcm,
    prefix: [u8; NONCE_PREFIX_LENGTH],
    aad: [u8; 32],
    buffer: Vec<u8>,
    segment_size: usize,
    counter: u32,
    finished: bool,
}

impl<W: Write> AeadWriter<W> {
    pub fn new(inner: W, key: &Key, prefix: [u8; NONCE_PREFIX_LENGTH], segment_size: usize, aad: [u8; 32]) -> Self {
        Self {
            inner,
            cipher: Aes256Gcm::new_from_slice(&key.0).expect("32-byte key"),
            prefix,
            aad,
            buffer: Vec::with_capacity(segment_size + TAG_SIZE),
            segment_size,
            counter: 0,
            finished: false,
        }
    }

    fn seal(&mut self, last: bool) -> io::Result<()> {
        let nonce = build_nonce(&self.prefix, self.counter, last);
        self.counter = self.counter.wrapping_add(1);
        let tag = self
            .cipher
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), &self.aad, &mut self.buffer)
            .map_err(|_| io::Error::other("encryption failed"))?;
        self.buffer.extend_from_slice(&tag);
        self.inner.write_all(&self.buffer)?;
        self.buffer.clear();
        Ok(())
    }

    /// Writes the final segment. Nothing may be written afterwards.
    pub fn finish(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if self.buffer.len() == self.segment_size {
            self.seal(false)?;
        }
        self.seal(true)?;
        self.inner.flush()
    }

    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for AeadWriter<W> {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        if self.finished {
            return Err(io::Error::other("the encrypted stream has already been finished"));
        }
        let total = data.len();
        while !data.is_empty() {
            if self.buffer.len() == self.segment_size {
                self.seal(false)?;
            }
            let n = data.len().min(self.segment_size - self.buffer.len());
            self.buffer.extend_from_slice(&data[..n]);
            data = &data[n..];
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Segments are only written when full; flushing a partial one would end the stream.
        Ok(())
    }
}

/// Decrypts and verifies a stream written by [`AeadWriter`].
pub struct AeadReader<R: Read> {
    inner: R,
    cipher: Aes256Gcm,
    prefix: [u8; NONCE_PREFIX_LENGTH],
    aad: [u8; 32],
    input: Vec<u8>,
    plain_len: usize,
    position: usize,
    counter: u32,
    final_seen: bool,
}

impl<R: Read> AeadReader<R> {
    pub fn new(inner: R, key: &Key, prefix: [u8; NONCE_PREFIX_LENGTH], segment_size: usize, aad: [u8; 32]) -> Self {
        Self {
            inner,
            cipher: Aes256Gcm::new_from_slice(&key.0).expect("32-byte key"),
            prefix,
            aad,
            input: vec![0u8; segment_size + TAG_SIZE],
            plain_len: 0,
            position: 0,
            counter: 0,
            final_seen: false,
        }
    }

    fn open_next_segment(&mut self) -> io::Result<()> {
        let got = read_at_least(&mut self.inner, &mut self.input)?;
        if got < TAG_SIZE {
            return Err(invalid_data("The migration file is incomplete: it ends before its last encrypted block."));
        }
        let last = got < self.input.len();
        let length = got - TAG_SIZE;
        let nonce = build_nonce(&self.prefix, self.counter, last);
        self.counter = self.counter.wrapping_add(1);
        let (body, tag) = self.input[..got].split_at_mut(length);
        let tag = Tag::clone_from_slice(tag);
        self.cipher.decrypt_in_place_detached(Nonce::from_slice(&nonce), &self.aad, body, &tag).map_err(|_| {
            invalid_data("The migration file is damaged or has been modified (an encrypted block failed verification).")
        })?;
        self.plain_len = length;
        self.position = 0;
        self.final_seen = last;
        Ok(())
    }

    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> Read for AeadReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.position == self.plain_len {
            if self.final_seen {
                return Ok(0);
            }
            self.open_next_segment()?;
        }
        let n = buf.len().min(self.plain_len - self.position);
        buf[..n].copy_from_slice(&self.input[self.position..self.position + n]);
        self.position += n;
        Ok(n)
    }
}

/// Fills `buf` completely, or as far as the stream goes. Returns how much was read.
pub(crate) fn read_at_least<R: Read + ?Sized>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match r.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// An I/O error carrying a "damaged data" message; the package reader turns these into `Error::InvalidData`.
pub(crate) fn invalid_data(text: &str) -> io::Error {
    Error::invalid(text).into_io()
}
