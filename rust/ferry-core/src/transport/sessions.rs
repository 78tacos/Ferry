//! The two ends of a network migration. The new PC listens (with a temporary firewall opening and LAN discovery)
//! and shows a pairing code; the old PC connects, scans, sends its inventory, and streams what the new PC picks.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::discovery::{DiscoveryResponder, TRANSFER_PORT, local_ipv4_addresses};
use super::firewall::TemporaryFirewallRule;
use super::pairing_code;
use super::secure_channel::{ErrorMessage, MessageType, SecureChannel, StatusMessage};
use crate::engine::{MigrationEngine, ProgressSink};
use crate::error::{CancelToken, Error, Result};
use crate::infrastructure::keep_awake::{self, KeepAwake};
use crate::infrastructure::{log, system_info, user_profiles};
use crate::json;
use crate::model::{
    CaptureOptions, Inventory, MachineInfo, MigrationProgress, MigrationReport, RestoreOptions, ScanOptions, Selection,
    UserProfileInfo,
};
use crate::packaging::{PackageHeader, PackageReader, PackageWriter};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HelloMessage {
    pub role: String,
    pub app_version: String,
    pub machine: MachineInfo,
    pub users: Vec<UserProfileInfo>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SelectionMessage {
    pub selection: Selection,
    pub options: CaptureOptions,
}

const POLL: Duration = Duration::from_millis(100);
/// After a wrong attempt with a code agreed in advance (which can't change), the next try waits this long.
const WRONG_CODE_DELAY: Duration = Duration::from_secs(2);

/// The firewall rule name and the discovery port are process-wide: one receiver holds them at a time, from a
/// successful start until it has finished closing, so an abandoned receiver can't delete a newer one's rule.
static SHARED_LISTEN: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

struct SharedListen;

impl SharedListen {
    fn acquire() -> Self {
        let (taken, freed) = &SHARED_LISTEN;
        let mut taken = taken.lock().unwrap_or_else(|e| e.into_inner());
        while *taken {
            taken = freed.wait(taken).unwrap_or_else(|e| e.into_inner());
        }
        *taken = true;
        SharedListen
    }
}

impl Drop for SharedListen {
    fn drop(&mut self) {
        let (taken, freed) = &SHARED_LISTEN;
        *taken.lock().unwrap_or_else(|e| e.into_inner()) = false;
        freed.notify_one();
    }
}

/// How the new PC listens.
#[derive(Clone, Debug)]
pub struct ReceiverOptions {
    /// A code agreed in advance (silent mode); otherwise a fresh one is generated and replaced after each wrong try.
    pub fixed_code: Option<String>,
    /// The usual port; any free port is used when it is taken (discovery tells the old PC which).
    pub port: u16,
    /// Shown to old PCs that find this one ("NEWPC — Joe").
    pub user_label: Option<String>,
    /// Address to listen on. Loopback (for testing on one PC) skips discovery and the firewall.
    pub bind_address: IpAddr,
}

impl Default for ReceiverOptions {
    fn default() -> Self {
        Self {
            fixed_code: None,
            port: TRANSFER_PORT,
            user_label: None,
            bind_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        }
    }
}

type CodeChanged = Box<dyn Fn(&str) + Send + Sync>;

/// The new PC's side: listens, shows a pairing code, and hands back a [`ReceiverSession`] once the old PC pairs.
/// Dropping it stops listening and closes the firewall opening (which waits on netsh).
pub struct NetworkReceiver {
    listener: TcpListener,
    fixed_code: Option<String>,
    code: Mutex<String>,
    port: u16,
    on_code_changed: Mutex<Option<CodeChanged>>,
    // Dropped in this order: discovery, firewall, keep-awake, then the shared gate last.
    discovery: Option<DiscoveryResponder>,
    firewall: Option<TemporaryFirewallRule>,
    _awake: KeepAwake,
    _shared: Option<SharedListen>,
}

impl NetworkReceiver {
    pub fn start(options: &ReceiverOptions) -> Result<Self> {
        let loopback_only = options.bind_address.is_loopback();
        // Loopback tests skip the shared rule and the discovery port, so they don't take the gate.
        let shared = (!loopback_only).then(SharedListen::acquire);
        let firewall = (!loopback_only).then(TemporaryFirewallRule::open);
        let listener = match TcpListener::bind(SocketAddr::new(options.bind_address, options.port)) {
            Ok(listener) => listener,
            // The usual port is taken; any port works because discovery tells the old PC which one.
            Err(_) => TcpListener::bind(SocketAddr::new(options.bind_address, 0))?,
        };
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        log::info(format!("Waiting for the old PC on {}:{port}", options.bind_address));
        let discovery = (!loopback_only).then(|| DiscoveryResponder::start(port, options.user_label.as_deref()));
        let code = match &options.fixed_code {
            Some(fixed) => pairing_code::display(fixed),
            None => pairing_code::generate(),
        };
        Ok(Self {
            listener,
            fixed_code: options.fixed_code.clone(),
            code: Mutex::new(code),
            port,
            on_code_changed: Mutex::new(None),
            discovery,
            firewall,
            _awake: keep_awake::start("Ferry is waiting for the old PC to connect"),
            _shared: shared,
        })
    }

    /// The code to show (it changes after a wrong attempt).
    pub fn code(&self) -> String {
        self.code.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// This PC's addresses, to show for typing in by hand.
    pub fn addresses(&self) -> Vec<String> {
        local_ipv4_addresses()
    }

    /// Called with the new code after a wrong attempt replaced it.
    pub fn on_code_changed(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        *self.on_code_changed.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(callback));
    }

    /// Waits for an old PC to connect with the right code.
    pub fn wait_for_sender(&self, cancel: &CancelToken) -> Result<ReceiverSession> {
        loop {
            let (stream, remote) = match self.listener.accept() {
                Ok(accepted) => accepted,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    cancel.check()?;
                    std::thread::sleep(POLL);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let paired = SecureChannel::accept(stream, &self.code(), cancel)
                .and_then(|channel| ReceiverSession::start(channel, cancel));
            match paired {
                Ok(session) => {
                    log::info(format!("Paired with {remote}"));
                    return Ok(session);
                }
                Err(Error::PairingFailed(reason)) => {
                    log::warn(format!("Pairing attempt from {remote} failed: {reason}"));
                    if self.fixed_code.is_none() {
                        // One guess per code: an attacker gets nothing from trying.
                        let code = pairing_code::generate();
                        *self.code.lock().unwrap_or_else(|e| e.into_inner()) = code.clone();
                        if let Some(callback) = self.on_code_changed.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                        {
                            callback(&code);
                        }
                    } else {
                        let until = Instant::now() + WRONG_CODE_DELAY;
                        while Instant::now() < until {
                            cancel.check()?;
                            std::thread::sleep(POLL);
                        }
                    }
                }
                Err(Error::Cancelled) if cancel.is_cancelled() => return Err(Error::Cancelled),
                Err(e) => log::debug(format!("Connection from {remote} dropped during pairing: {e}")),
            }
        }
    }
}

impl Drop for NetworkReceiver {
    fn drop(&mut self) {
        // Each step is independent; the gate (dropped last) frees the next receiver only after all of them.
        self.discovery.take();
        self.firewall.take();
    }
}

/// A paired connection on the new PC: receives the old PC's inventory, sends back choices, restores the stream.
pub struct ReceiverSession {
    channel: SecureChannel,
    peer: HelloMessage,
    /// Sleeping would drop the connection while someone is still choosing what to move.
    _awake: KeepAwake,
}

impl ReceiverSession {
    fn start(channel: SecureChannel, cancel: &CancelToken) -> Result<Self> {
        let peer: HelloMessage = channel.receive_json(MessageType::Hello, cancel, None)?;
        channel.send_json(
            MessageType::Hello,
            &HelloMessage {
                role: "receiver".into(),
                app_version: system_info::app_version().into(),
                machine: system_info::collect(),
                users: user_profiles::enumerate(),
            },
        )?;
        Ok(Self { channel, peer, _awake: keep_awake::start("Ferry is connected to the old PC") })
    }

    pub fn peer(&self) -> &HelloMessage {
        &self.peer
    }

    pub fn source_machine(&self) -> &MachineInfo {
        &self.peer.machine
    }

    pub fn remote_address(&self) -> &str {
        self.channel.remote_address()
    }

    /// Waits while the old PC scans (its progress arrives through `on_status`).
    pub fn receive_inventory(&self, on_status: Option<&dyn Fn(&str)>, cancel: &CancelToken) -> Result<Inventory> {
        self.channel.receive_json(MessageType::Inventory, cancel, on_status)
    }

    /// Sends the choices, then restores what the old PC streams back, as it arrives.
    pub fn restore(
        &self,
        engine: &MigrationEngine,
        selection: &Selection,
        capture_options: &CaptureOptions,
        options: &RestoreOptions,
        progress: Option<ProgressSink>,
        cancel: &CancelToken,
    ) -> Result<MigrationReport> {
        self.channel.send_json(
            MessageType::Selection,
            &SelectionMessage { selection: selection.clone(), options: capture_options.clone() },
        )?;
        let data = self.channel.data_reader(cancel.clone());
        let restored = (|| {
            let mut reader = PackageReader::open(Box::new(data.clone()) as Box<dyn Read + Send>, |_| None)?;
            let (manifest, _) = reader.read_manifest()?;
            // The old PC sent exactly what was chosen, with each item's handling recorded in the manifest.
            engine.restore(&mut reader, &manifest, &Selection::all(&manifest), options, progress, cancel)
        })();
        let report = match restored {
            Ok(report) => report,
            Err(Error::Cancelled) => {
                self.try_send(MessageType::Cancel, &[]);
                self.channel.abort();
                return Err(Error::Cancelled);
            }
            Err(e) => return Err(e),
        };

        if !report.cancelled && report.fatal_error.is_none() {
            let mut drain = data;
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                match drain.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => {
                        log::debug(format!("Stream ended early after restore: {e}"));
                        break;
                    }
                }
            }
            self.try_send(MessageType::Result, &json::to_bytes(&report));
            return Ok(report);
        }

        // Stopped here. The old PC may be blocked sending data nobody reads: tell it why, then hang up so its
        // writes fail at once (it reads the reason from what arrived before the connection closed).
        if report.cancelled {
            self.try_send(MessageType::Cancel, &[]);
        } else {
            let message = format!("The new PC stopped: {}", report.fatal_error.as_deref().unwrap_or_default());
            self.try_send(MessageType::Error, &json::to_bytes(&ErrorMessage { message }));
        }
        self.channel.abort();
        Ok(report)
    }

    /// Tells the old PC the migration was cancelled here.
    pub fn cancel(&self) {
        self.try_send(MessageType::Cancel, &[]);
    }

    fn try_send(&self, kind: MessageType, payload: &[u8]) {
        if let Err(e) = self.channel.send(kind, payload) {
            log::debug(format!("Could not tell the old PC ({kind:?}): {e}"));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SenderStage {
    Scanning,
    WaitingForChoices,
    Sending,
    WaitingForNewPc,
    Done,
}

type StageChanged = Box<dyn Fn(SenderStage) + Send + Sync>;

/// The old PC's side: connects with the pairing code, scans, sends the inventory, streams what the new PC picks.
pub struct SenderSession {
    channel: SecureChannel,
    peer: HelloMessage,
    on_stage: Mutex<Option<StageChanged>>,
    _awake: KeepAwake,
}

impl SenderSession {
    pub fn connect(host: &str, port: u16, code: &str, cancel: &CancelToken) -> Result<Self> {
        let channel = SecureChannel::connect(host, port, code, cancel)?;
        let hello = HelloMessage {
            role: "sender".into(),
            app_version: system_info::app_version().into(),
            machine: system_info::collect(),
            users: Vec::new(),
        };
        let paired = channel
            .send_json(MessageType::Hello, &hello)
            .and_then(|()| channel.receive_json::<HelloMessage>(MessageType::Hello, cancel, None));
        let peer = match paired {
            Ok(peer) => peer,
            Err(e) => {
                channel.abort();
                return Err(e);
            }
        };
        log::info(format!("Connected to {}", peer.machine.computer_name));
        Ok(Self {
            channel,
            peer,
            on_stage: Mutex::new(None),
            _awake: keep_awake::start("Ferry is connected to the new PC"),
        })
    }

    pub fn peer(&self) -> &HelloMessage {
        &self.peer
    }

    pub fn target_machine(&self) -> &MachineInfo {
        &self.peer.machine
    }

    pub fn on_stage_changed(&self, callback: impl Fn(SenderStage) + Send + Sync + 'static) {
        *self.on_stage.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(callback));
    }

    fn stage(&self, stage: SenderStage) {
        if let Some(callback) = self.on_stage.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            callback(stage);
        }
    }

    /// Scans, sends the inventory, waits for the new PC's choices and streams them. Returns this PC's capture
    /// report, and the new PC's restore report when it sent one back.
    pub fn run(
        &self,
        engine: &MigrationEngine,
        scan_options: &ScanOptions,
        progress: Option<ProgressSink>,
        cancel: &CancelToken,
    ) -> Result<(MigrationReport, Option<MigrationReport>)> {
        self.stage(SenderStage::Scanning);
        let inventory = self.scan_with_status(engine, scan_options, progress.clone(), cancel)?;

        self.channel.send_json(MessageType::Inventory, &inventory)?;
        self.stage(SenderStage::WaitingForChoices);
        let choice: SelectionMessage = self.channel.receive_json(MessageType::Selection, cancel, None)?;

        self.stage(SenderStage::Sending);
        let header = PackageHeader {
            source_computer: inventory.machine.computer_name.clone(),
            app_version: system_info::app_version().into(),
            compressed: true,
            ..PackageHeader::default()
        };
        let mut writer =
            PackageWriter::create(Box::new(self.channel.data_writer()) as Box<dyn Write + Send>, header, None)?;
        let mut capture =
            engine.capture(&inventory, &choice.selection, &choice.options, &mut writer, progress, cancel)?;
        drop(writer);
        capture.target = Some(self.peer.machine.clone());

        if capture.fatal_error.is_some()
            && let Some((cancelled, message)) = self.remote_reason()
        {
            // Writing failed because the new PC stopped; say why instead of "could not write".
            capture.fatal_error = (!cancelled).then_some(message);
            capture.cancelled = cancelled;
            if cancelled {
                capture.notes.push("The migration was cancelled on the new PC.".into());
            }
            return Ok((capture, None));
        }
        if capture.cancelled || capture.fatal_error.is_some() {
            // The new PC may already be gone.
            let _ = self.channel.send(MessageType::Cancel, &[]);
            self.channel.abort();
            return Ok((capture, None));
        }

        // The package writer flushed everything when it completed; this ends the stream.
        self.channel.send(MessageType::DataEnd, &[])?;
        self.stage(SenderStage::WaitingForNewPc);
        // Installs and finishing steps can take a while on the new PC.
        let restore = match self.channel.receive_json::<MigrationReport>(MessageType::Result, cancel, None) {
            Ok(report) => Some(report),
            Err(e @ Error::Cancelled) => return Err(e),
            Err(e) => {
                log::warn(format!("The new PC didn't send its results: {e}"));
                None
            }
        };
        self.stage(SenderStage::Done);
        Ok((capture, restore))
    }

    /// Scans, forwarding the latest progress line to the new PC every half second so its screen isn't frozen.
    fn scan_with_status(
        &self,
        engine: &MigrationEngine,
        options: &ScanOptions,
        progress: Option<ProgressSink>,
        cancel: &CancelToken,
    ) -> Result<Inventory> {
        let latest: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let sink: ProgressSink = {
            let latest = latest.clone();
            Arc::new(move |p: &MigrationProgress| {
                *latest.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(p.current_detail.clone().unwrap_or_else(|| p.phase.clone()));
                if let Some(progress) = &progress {
                    progress(p);
                }
            })
        };
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut sent: Option<String> = None;
                while !done.load(Ordering::Relaxed) {
                    let current = latest.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if current.is_some() && current != sent {
                        // A failed send is reported by the next send after the scan.
                        if self
                            .channel
                            .send_json(MessageType::Status, &StatusMessage { text: current.clone().unwrap() })
                            .is_err()
                        {
                            return;
                        }
                        sent = current;
                    }
                    let until = Instant::now() + Duration::from_millis(500);
                    while Instant::now() < until && !done.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            });
            let inventory = engine.scan(options, Some(sink), cancel);
            done.store(true, Ordering::Relaxed);
            inventory
        })
    }

    /// After a failed send, looks for a Cancel or Error the new PC sent before hanging up.
    fn remote_reason(&self) -> Option<(bool, String)> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let never = CancelToken::new();
        loop {
            match self.channel.receive_until(&never, deadline) {
                Ok((MessageType::Cancel, _)) => {
                    return Some((true, "The migration was cancelled on the new PC.".into()));
                }
                Ok((MessageType::Error, payload)) => {
                    return json::from_bytes::<ErrorMessage>(&payload).ok().map(|e| (false, e.message));
                }
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }
}
