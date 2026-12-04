//! Encrypted, authenticated message channel between the two PCs, wire-compatible with Ferry 1.0.
//!
//! Handshake: both sides send an ephemeral P-256 public key and a nonce. Session keys come from HKDF over the ECDH
//! secret mixed with a key stretched from the pairing code shown on the new PC, salted with the handshake transcript.
//! Each side then proves it derived the same keys by sending an encrypted confirmation. A wrong code (or anyone in
//! the middle) fails that step; passive listeners learn nothing, even about the code.
//!
//! Frames: u32 BE length | AES-256-GCM(type byte + payload) | 16-byte tag, with a per-direction counter nonce.
//!
//! Reads wait in short slices so a cancel token or a deadline can stop them. Writes block: they only stall while
//! the other PC stops reading, and it hangs up (see [`SecureChannel::abort`]) rather than leaving them waiting.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag};
use hkdf::Hkdf;
use p256::PublicKey;
use p256::ecdh::EphemeralSecret;
use p256::pkcs8::{DecodePublicKey, EncodePublicKey};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::pairing_code;
use crate::error::{CancelToken, Error, Result, io_message};
use crate::json;

const MAGIC: &[u8; 8] = b"FERRYNET";
const PROTOCOL_VERSION: u8 = 1;
const MAX_FRAME: usize = 64 << 20;
const TAG_SIZE: usize = 16;
/// Before pairing is proven, only a tiny confirmation frame is acceptable.
const MAX_CONFIRM_FRAME: usize = 256;
/// How long a read waits before looking at its cancel token and deadline again.
const POLL: Duration = Duration::from_millis(200);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Package data is sent in messages of this size.
const DATA_CHUNK: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    Confirm = 1,
    Hello = 2,
    Status = 3,
    Inventory = 4,
    Selection = 5,
    Data = 6,
    DataEnd = 7,
    Result = 8,
    Error = 9,
    Cancel = 10,
}

impl MessageType {
    fn from_byte(b: u8) -> Option<Self> {
        use MessageType::*;
        Some(match b {
            1 => Confirm,
            2 => Hello,
            3 => Status,
            4 => Inventory,
            5 => Selection,
            6 => Data,
            7 => DataEnd,
            8 => Result,
            9 => Error,
            10 => Cancel,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StatusMessage {
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ErrorMessage {
    pub message: String,
}

/// A paired connection. Clones share it; the connection closes when the last clone goes.
#[derive(Clone)]
pub struct SecureChannel {
    inner: Arc<Inner>,
}

struct Inner {
    socket: TcpStream,
    send: Mutex<SendHalf>,
    receive: Mutex<ReceiveHalf>,
    remote_address: String,
}

struct SendHalf {
    stream: TcpStream,
    cipher: Aes256Gcm,
    direction: u32,
    counter: u64,
}

struct ReceiveHalf {
    stream: TcpStream,
    cipher: Aes256Gcm,
    direction: u32,
    counter: u64,
    /// Set once the stream can't be trusted (a bad frame, a failed tag, a frame cut off): every later read fails.
    broken: Option<String>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn closed() -> Error {
    Error::Io(io::Error::new(io::ErrorKind::ConnectionAborted, "The other PC closed the connection."))
}

fn timed_out() -> Error {
    Error::Io(io::Error::new(io::ErrorKind::TimedOut, "The other PC stopped answering."))
}

fn is_timeout(e: &Error) -> bool {
    e.io().is_some_and(|e| e.kind() == io::ErrorKind::TimedOut)
}

/// Fills `buf`, waiting in slices so `cancel` and `deadline` are honoured. On failure, also says whether any of
/// `buf` had been read (the stream is then out of step).
fn read_full(
    stream: &mut TcpStream,
    buf: &mut [u8],
    cancel: &CancelToken,
    deadline: Option<Instant>,
) -> std::result::Result<(), (Error, bool)> {
    let mut filled = 0;
    while filled < buf.len() {
        if cancel.is_cancelled() {
            return Err((Error::Cancelled, filled > 0));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err((timed_out(), filled > 0));
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Err((closed(), filled > 0)),
            Ok(n) => filled += n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err((closed(), filled > 0)),
            Err(e) => return Err((Error::Io(e), filled > 0)),
        }
    }
    Ok(())
}

fn build_nonce(direction: u32, counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&direction.to_be_bytes());
    nonce[4..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

/// Same length and bytes, compared without stopping early.
fn fixed_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Keep-alive, so a PC that vanishes (sleep, unplugged cable) is noticed, and no Nagle delay on small messages.
fn configure(stream: &TcpStream) -> Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{SO_KEEPALIVE, SO_RCVBUF, SO_SNDBUF, SOCKET, SOL_SOCKET, setsockopt};

    stream.set_nodelay(true)?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(POLL))?;
    let socket = SOCKET(stream.as_raw_socket() as usize);
    for (option, value) in [(SO_KEEPALIVE, 1i32), (SO_SNDBUF, 1 << 20), (SO_RCVBUF, 1 << 20)] {
        // SAFETY: a live socket and a 4-byte option value, as these options expect.
        let failed = unsafe { setsockopt(socket, SOL_SOCKET, option, Some(&value.to_ne_bytes())) } != 0;
        if failed {
            crate::infrastructure::log::debug(format!("Could not set socket option {option}"));
        }
    }
    Ok(())
}

fn build_hello(public_key: &[u8], nonce: &[u8; 32]) -> Vec<u8> {
    let mut hello = Vec::with_capacity(MAGIC.len() + 3 + public_key.len() + nonce.len());
    hello.extend_from_slice(MAGIC);
    hello.push(PROTOCOL_VERSION);
    hello.extend_from_slice(&(public_key.len() as u16).to_be_bytes());
    hello.extend_from_slice(public_key);
    hello.extend_from_slice(nonce);
    hello
}

fn read_hello(stream: &mut TcpStream, cancel: &CancelToken, deadline: Instant) -> Result<Vec<u8>> {
    let mut head = [0u8; MAGIC.len() + 3];
    read_full(stream, &mut head, cancel, Some(deadline)).map_err(|(e, _)| e)?;
    if &head[..MAGIC.len()] != MAGIC {
        return Err(Error::invalid("The other side isn't Ferry."));
    }
    if head[MAGIC.len()] != PROTOCOL_VERSION {
        return Err(Error::PairingFailed(
            "The two PCs are running incompatible versions of Ferry. Use the same version on both.".into(),
        ));
    }
    let key_length = u16::from_be_bytes([head[MAGIC.len() + 1], head[MAGIC.len() + 2]]) as usize;
    if key_length == 0 || key_length > 512 {
        return Err(Error::invalid("Bad handshake."));
    }
    let mut hello = head.to_vec();
    hello.resize(head.len() + key_length + 32, 0);
    read_full(stream, &mut hello[head.len()..], cancel, Some(deadline)).map_err(|(e, _)| e)?;
    Ok(hello)
}

fn hello_public_key(hello: &[u8]) -> &[u8] {
    let key_length = u16::from_be_bytes([hello[MAGIC.len() + 1], hello[MAGIC.len() + 2]]) as usize;
    &hello[MAGIC.len() + 3..MAGIC.len() + 3 + key_length]
}

/// The key stretched from the pairing code, the same on both PCs.
fn pairing_key(code: &str) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(pairing_code::normalize(code).as_bytes(), b"ferry-pairing-v1", 100_000, &mut key);
    key
}

impl SecureChannel {
    /// Old PC side: connects to the new PC and pairs using the code shown there.
    pub fn connect(host: &str, port: u16, code: &str, cancel: &CancelToken) -> Result<SecureChannel> {
        let unreachable = || {
            Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "Could not reach {host}. Check that Ferry is waiting on the new PC and both PCs are on the same network."
                ),
            ))
        };
        let addresses: Vec<SocketAddr> = (host, port)
            .to_socket_addrs()
            .map_err(|e| Error::Io(io::Error::new(e.kind(), format!("Could not reach {host}: {}", io_message(&e)))))?
            .collect();
        let started = Instant::now();
        let mut last_error = None;
        let mut stream = None;
        for address in &addresses {
            cancel.check()?;
            let Some(left) = CONNECT_TIMEOUT.checked_sub(started.elapsed()).filter(|d| !d.is_zero()) else { break };
            match TcpStream::connect_timeout(address, left) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last_error = Some(e),
            }
        }
        let stream = match (stream, last_error) {
            (Some(s), _) => s,
            (None, Some(e)) if e.kind() != io::ErrorKind::TimedOut => {
                return Err(Error::Io(io::Error::new(e.kind(), format!("Could not reach {host}: {}", io_message(&e)))));
            }
            _ => return Err(unreachable()),
        };
        configure(&stream)?;
        // Something that accepts the connection but never answers mustn't leave the old PC waiting forever.
        match Self::handshake(stream, code, true, cancel, Instant::now() + HANDSHAKE_TIMEOUT) {
            Err(e) if is_timeout(&e) => Err(Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{host} accepted the connection but didn't answer like Ferry does."),
            ))),
            other => other,
        }
    }

    /// New PC side: runs the handshake on an accepted connection.
    pub fn accept(stream: TcpStream, code: &str, cancel: &CancelToken) -> Result<SecureChannel> {
        configure(&stream)?;
        Self::handshake(stream, code, false, cancel, Instant::now() + HANDSHAKE_TIMEOUT)
    }

    fn handshake(
        mut stream: TcpStream,
        code: &str,
        is_initiator: bool,
        cancel: &CancelToken,
        deadline: Instant,
    ) -> Result<SecureChannel> {
        let secret = EphemeralSecret::random(&mut OsRng);
        // SubjectPublicKeyInfo with an uncompressed point, as .NET's ExportSubjectPublicKeyInfo writes it.
        let public_key =
            secret.public_key().to_public_key_der().map_err(|_| Error::msg("Could not create a key for pairing."))?;
        let mut nonce = [0u8; 32];
        OsRng.fill_bytes(&mut nonce);
        let ours = build_hello(public_key.as_bytes(), &nonce);

        let theirs = if is_initiator {
            stream.write_all(&ours)?;
            read_hello(&mut stream, cancel, deadline)?
        } else {
            let theirs = read_hello(&mut stream, cancel, deadline)?;
            stream.write_all(&ours)?;
            theirs
        };

        let (initiator_hello, responder_hello) = if is_initiator { (&ours, &theirs) } else { (&theirs, &ours) };
        let transcript: [u8; 32] =
            Sha256::new().chain_update(initiator_hello).chain_update(responder_hello).finalize().into();
        let peer =
            PublicKey::from_public_key_der(hello_public_key(&theirs)).map_err(|_| Error::invalid("Bad handshake."))?;
        let shared = secret.diffie_hellman(&peer);
        let mut ikm = Vec::with_capacity(64);
        ikm.extend_from_slice(shared.raw_secret_bytes());
        ikm.extend_from_slice(&pairing_key(code));
        let hkdf = Hkdf::<Sha256>::new(Some(&transcript), &ikm);
        let mut initiator_key = [0u8; 32];
        let mut responder_key = [0u8; 32];
        hkdf.expand(b"ferry initiator v1", &mut initiator_key).expect("32 bytes is a valid HKDF length");
        hkdf.expand(b"ferry responder v1", &mut responder_key).expect("32 bytes is a valid HKDF length");
        ikm.fill(0);

        let (send_key, receive_key, send_direction, receive_direction) =
            if is_initiator { (&initiator_key, &responder_key, 1, 2) } else { (&responder_key, &initiator_key, 2, 1) };
        let channel = Self::new(stream, send_key, receive_key, send_direction, receive_direction)?;
        initiator_key.fill(0);
        responder_key.fill(0);

        // Key confirmation: the initiator proves first, so a wrong code is caught before the new PC reveals anything.
        let confirmed = if is_initiator {
            channel
                .send(MessageType::Confirm, &transcript)
                .and_then(|()| channel.expect_confirm(&transcript, cancel, deadline))
        } else {
            channel
                .expect_confirm(&transcript, cancel, deadline)
                .and_then(|()| channel.send(MessageType::Confirm, &transcript))
        };
        match confirmed {
            Ok(()) => Ok(channel),
            Err(e @ Error::Cancelled) => Err(e),
            Err(e) if is_timeout(&e) => Err(e),
            Err(Error::Io(_) | Error::InvalidData(_)) => {
                channel.abort();
                Err(Error::PairingFailed(if is_initiator {
                    "The new PC didn't accept the code. Check the code shown on the new PC (it changes after a wrong attempt) and try again.".into()
                } else {
                    "Someone tried to connect with the wrong code.".into()
                }))
            }
            Err(e) => Err(e),
        }
    }

    fn new(
        stream: TcpStream,
        send_key: &[u8; 32],
        receive_key: &[u8; 32],
        send_direction: u32,
        receive_direction: u32,
    ) -> Result<Self> {
        let remote_address = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        let send_stream = stream.try_clone()?;
        let receive_stream = stream.try_clone()?;
        Ok(Self {
            inner: Arc::new(Inner {
                socket: stream,
                send: Mutex::new(SendHalf {
                    stream: send_stream,
                    cipher: Aes256Gcm::new(send_key.into()),
                    direction: send_direction,
                    counter: 0,
                }),
                receive: Mutex::new(ReceiveHalf {
                    stream: receive_stream,
                    cipher: Aes256Gcm::new(receive_key.into()),
                    direction: receive_direction,
                    counter: 0,
                    broken: None,
                }),
                remote_address,
            }),
        })
    }

    fn expect_confirm(&self, transcript: &[u8; 32], cancel: &CancelToken, deadline: Instant) -> Result<()> {
        let (kind, payload) = self.receive_with(cancel, MAX_CONFIRM_FRAME, Some(deadline))?;
        if kind != MessageType::Confirm || !fixed_time_eq(&payload, transcript) {
            return Err(Error::invalid("Bad confirmation."));
        }
        Ok(())
    }

    /// The other PC's address and port.
    pub fn remote_address(&self) -> &str {
        &self.inner.remote_address
    }

    // ───────────────────────────── Messages ─────────────────────────────

    pub fn send(&self, kind: MessageType, payload: &[u8]) -> Result<()> {
        if payload.len() + 1 > MAX_FRAME {
            return Err(Error::msg("Message too large."));
        }
        let mut half = lock(&self.inner.send);
        let plain_length = payload.len() + 1;
        let mut frame = Vec::with_capacity(4 + plain_length + TAG_SIZE);
        frame.extend_from_slice(&((plain_length + TAG_SIZE) as u32).to_be_bytes());
        frame.push(kind as u8);
        frame.extend_from_slice(payload);
        let nonce = build_nonce(half.direction, half.counter);
        half.counter += 1;
        let tag = half
            .cipher
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), b"", &mut frame[4..])
            .map_err(|_| Error::msg("Could not encrypt a message."))?;
        frame.extend_from_slice(&tag);
        half.stream.write_all(&frame)?;
        Ok(())
    }

    pub fn send_json<T: Serialize + ?Sized>(&self, kind: MessageType, value: &T) -> Result<()> {
        self.send(kind, &json::to_bytes(value))
    }

    /// The next message. Waits until one arrives, `cancel` is set, or the connection fails.
    pub fn receive(&self, cancel: &CancelToken) -> Result<(MessageType, Vec<u8>)> {
        self.receive_with(cancel, MAX_FRAME, None)
    }

    /// Like [`Self::receive`], giving up with a timeout error at `deadline`.
    pub fn receive_until(&self, cancel: &CancelToken, deadline: Instant) -> Result<(MessageType, Vec<u8>)> {
        self.receive_with(cancel, MAX_FRAME, Some(deadline))
    }

    fn receive_with(
        &self,
        cancel: &CancelToken,
        max_frame: usize,
        deadline: Option<Instant>,
    ) -> Result<(MessageType, Vec<u8>)> {
        let mut half = lock(&self.inner.receive);
        if let Some(reason) = &half.broken {
            return Err(Error::invalid(reason.clone()));
        }
        let mut length = [0u8; 4];
        if let Err((e, partial)) = read_full(&mut half.stream, &mut length, cancel, deadline) {
            return Err(self.fail(&mut half, e, partial));
        }
        let length = u32::from_be_bytes(length) as usize;
        if length < TAG_SIZE + 1 || length > max_frame + TAG_SIZE {
            return Err(self.break_with(&mut half, "Bad frame from the other PC."));
        }
        let mut frame = vec![0u8; length];
        if let Err((e, _)) = read_full(&mut half.stream, &mut frame, cancel, deadline) {
            return Err(self.fail(&mut half, e, true));
        }
        let nonce = build_nonce(half.direction, half.counter);
        half.counter += 1;
        let plain_length = length - TAG_SIZE;
        let tag = Tag::clone_from_slice(&frame[plain_length..]);
        frame.truncate(plain_length);
        if half.cipher.decrypt_in_place_detached(Nonce::from_slice(&nonce), b"", &mut frame, &tag).is_err() {
            // Counters are now out of step and data may be missing: the connection can't be trusted any more.
            return Err(self.break_with(&mut half, "The connection was damaged or tampered with."));
        }
        let kind = MessageType::from_byte(frame[0])
            .ok_or_else(|| Error::invalid(format!("Unexpected message {} from the other PC.", frame[0])))?;
        frame.remove(0);
        Ok((kind, frame))
    }

    /// A read that stopped part-way through a frame leaves the stream out of step, so later reads fail too.
    fn fail(&self, half: &mut ReceiveHalf, error: Error, partial: bool) -> Error {
        if partial && half.broken.is_none() {
            half.broken = Some("The transfer was interrupted.".into());
        }
        error
    }

    fn break_with(&self, half: &mut ReceiveHalf, reason: &str) -> Error {
        half.broken = Some(reason.to_string());
        self.abort();
        Error::invalid(reason)
    }

    /// Shuts the connection down at once, so the other PC's pending reads and writes fail instead of waiting.
    pub fn abort(&self) {
        let _ = self.inner.socket.shutdown(Shutdown::Both);
    }

    /// Waits for a message of the given type, passing Status messages to `on_status`.
    pub fn receive_json<T: serde::de::DeserializeOwned>(
        &self,
        expected: MessageType,
        cancel: &CancelToken,
        on_status: Option<&dyn Fn(&str)>,
    ) -> Result<T> {
        loop {
            let (kind, payload) = self.receive(cancel)?;
            if kind == expected {
                return json::from_bytes(&payload);
            }
            match kind {
                MessageType::Status => {
                    if let Some(on_status) = on_status {
                        on_status(&json::from_bytes::<StatusMessage>(&payload)?.text);
                    }
                }
                MessageType::Error => return Err(Error::Remote(json::from_bytes::<ErrorMessage>(&payload)?.message)),
                MessageType::Cancel => {
                    return Err(Error::Remote("The migration was cancelled on the other PC.".into()));
                }
                other => return Err(Error::invalid(format!("Unexpected {other:?} message from the other PC."))),
            }
        }
    }

    /// A writer carrying package data as Data messages. [`DataWriter::complete`] sends the closing DataEnd.
    pub fn data_writer(&self) -> DataWriter {
        DataWriter { channel: self.clone(), buffer: Vec::with_capacity(DATA_CHUNK), completed: false }
    }

    /// A reader of the package data the other PC sends. Clones share their position.
    pub fn data_reader(&self, cancel: CancelToken) -> DataReader {
        DataReader { channel: self.clone(), cancel, state: Arc::new(Mutex::new(ReadState::default())) }
    }
}

/// Package data out, as Data messages of up to 512 KiB. Flushing sends what is buffered.
pub struct DataWriter {
    channel: SecureChannel,
    buffer: Vec<u8>,
    completed: bool,
}

impl DataWriter {
    fn send_buffer(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            self.channel.send(MessageType::Data, &self.buffer).map_err(Error::into_io)?;
            self.buffer.clear();
        }
        Ok(())
    }

    /// Sends what is left, then DataEnd.
    pub fn complete(&mut self) -> Result<()> {
        if self.completed {
            return Ok(());
        }
        self.completed = true;
        self.send_buffer().map_err(Error::from_io)?;
        self.channel.send(MessageType::DataEnd, &[])
    }
}

impl Write for DataWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(DATA_CHUNK - self.buffer.len());
        self.buffer.extend_from_slice(&data[..n]);
        if self.buffer.len() == DATA_CHUNK {
            self.send_buffer()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_buffer()
    }
}

#[derive(Default)]
struct ReadState {
    current: Vec<u8>,
    position: usize,
    ended: bool,
    /// Once the stream has failed (cancelled, an error, a drop), every later read fails the same way rather than
    /// waiting on a connection that will never deliver more data.
    failure: Option<Error>,
    received: u64,
}

/// Package data in. Error and Cancel messages from the other PC end it with [`Error::Remote`].
#[derive(Clone)]
pub struct DataReader {
    channel: SecureChannel,
    cancel: CancelToken,
    state: Arc<Mutex<ReadState>>,
}

impl DataReader {
    /// Total package bytes received so far (compressed, as sent).
    pub fn bytes_received(&self) -> u64 {
        lock(&self.state).received
    }

    fn next_chunk(&self, state: &mut ReadState) -> Result<bool> {
        loop {
            let (kind, payload) = self.channel.receive(&self.cancel)?;
            match kind {
                MessageType::Data => {
                    state.received += payload.len() as u64;
                    state.current = payload;
                    state.position = 0;
                    return Ok(true);
                }
                MessageType::DataEnd => {
                    state.ended = true;
                    return Ok(false);
                }
                MessageType::Error => return Err(Error::Remote(json::from_bytes::<ErrorMessage>(&payload)?.message)),
                MessageType::Cancel => return Err(Error::Remote("The migration was cancelled on the old PC.".into())),
                MessageType::Status => {}
                other => return Err(Error::invalid(format!("Unexpected {other:?} message during transfer."))),
            }
        }
    }
}

impl Read for DataReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = lock(&self.state);
        while state.position == state.current.len() {
            if state.ended {
                return Ok(0);
            }
            if let Some(failure) = &state.failure {
                return Err(same_error(failure).into_io());
            }
            match self.next_chunk(&mut state) {
                Ok(true) => {}
                Ok(false) => return Ok(0),
                Err(e) => {
                    state.failure = Some(same_error(&e));
                    return Err(e.into_io());
                }
            }
        }
        let n = buf.len().min(state.current.len() - state.position);
        buf[..n].copy_from_slice(&state.current[state.position..state.position + n]);
        state.position += n;
        Ok(n)
    }
}

/// A copy of a stream failure to report again on the next read.
fn same_error(e: &Error) -> Error {
    match e {
        Error::Cancelled => Error::Cancelled,
        Error::Remote(text) => Error::Remote(text.clone()),
        Error::InvalidData(text) => Error::InvalidData(text.clone()),
        Error::Io(io) => Error::Io(io::Error::new(io.kind(), io_message(io))),
        other => Error::msg(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
    }

    /// The DER prefix .NET writes for a P-256 SubjectPublicKeyInfo with an uncompressed point.
    const SPKI_PREFIX: &str = "3059301306072a8648ce3d020106082a8648ce3d030107034200";

    #[test]
    fn hello_keys_are_the_spki_dotnet_writes_and_reads() {
        let secret = EphemeralSecret::random(&mut OsRng);
        let der = secret.public_key().to_public_key_der().unwrap();
        let der = der.as_bytes();
        assert_eq!(der.len(), 91);
        assert_eq!(&der[..26], unhex(SPKI_PREFIX).as_slice());
        assert_eq!(der[26], 0x04, "uncompressed point");

        // The curve's generator, encoded the way .NET exports a key, is accepted.
        let generator = format!(
            "{SPKI_PREFIX}04{}{}",
            "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
            "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5"
        );
        assert!(PublicKey::from_public_key_der(&unhex(&generator)).is_ok());

        let nonce = [7u8; 32];
        let hello = build_hello(der, &nonce);
        assert_eq!(&hello[..8], b"FERRYNET");
        assert_eq!(hello[8], 1);
        assert_eq!(&hello[9..11], &91u16.to_be_bytes());
        assert_eq!(hello_public_key(&hello), der);
        assert_eq!(&hello[hello.len() - 32..], &nonce);
    }

    #[test]
    fn the_pairing_key_matches_ferry_1_0() {
        // PBKDF2-SHA256("ABCDEFGHJK", "ferry-pairing-v1", 100 000 iterations), computed independently.
        let expected = unhex("e2612f2651ba8152cfceb498a188287ac0d0f3268e4e7a1996860807018e6710");
        assert_eq!(pairing_key("abcde-fghjk").as_slice(), expected.as_slice());
        assert_eq!(pairing_key("ABCDE FGHJK").as_slice(), expected.as_slice());
    }

    #[test]
    fn nonces_carry_the_direction_and_counter_big_endian() {
        let nonce = build_nonce(2, 0x0102_0304_0506_0708);
        assert_eq!(nonce.as_slice(), &[0, 0, 0, 2, 1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
