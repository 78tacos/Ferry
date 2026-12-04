//! Pairing, the encrypted channel and a whole network migration over loopback, ported from Ferry 1.0's
//! SecureChannelTests and the network cases of ReviewRegressionTests.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::engine::{CaptureContext, EntryStream, MigrationEngine, RestoreContext, ScanContext};
use crate::error::{CancelToken, Error, Result};
use crate::migrators::Migrator;
use crate::model::{
    CaptureOptions, InventoryItem, MigrationCategory, MigrationReport, RestoreOptions, ScanOptions, Selection,
};
use crate::test_support;

/// Two items whose content is their name; records what it restores.
#[derive(Default)]
struct FakeMigrator {
    restored: Arc<Mutex<Vec<String>>>,
    completed: Arc<Mutex<Vec<String>>>,
}

impl Migrator for FakeMigrator {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::Files
    }

    fn order(&self) -> i32 {
        1
    }

    fn scan(&self, ctx: &ScanContext, _cancel: &CancelToken) -> Result<()> {
        let mut alpha = self.new_item("a", "Group", "Alpha", None);
        alpha.size_bytes = 100;
        ctx.add(alpha);
        let mut beta = self.new_item("b", "Group", "Beta", None);
        beta.selected_by_default = false;
        beta.size_bytes = 200;
        ctx.add(beta);
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        for item in items {
            ctx.writer.write_data(&self.entry(&[&item.id[5..]]), &item.id, item.name.as_bytes(), None)?;
            ctx.results.file_done(item, item.name.len() as i64);
        }
        Ok(())
    }

    fn restore_entry(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        entry: &mut EntryStream,
        _cancel: &CancelToken,
    ) -> Result<()> {
        let bytes = entry.read_all_bytes()?;
        self.restored.lock().unwrap().push(String::from_utf8(bytes).unwrap());
        ctx.results.file_done(item, 1);
        Ok(())
    }

    fn complete_restore(&self, _ctx: &RestoreContext, items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        self.completed.lock().unwrap().extend(items.iter().map(|i| i.name.clone()));
        Ok(())
    }
}

type OnFirstRestore = Box<dyn FnOnce() + Send>;

/// Writes lots of data so the transfer is still going when the new PC cancels.
#[derive(Default)]
struct BulkMigrator {
    on_first_restore: Mutex<Option<OnFirstRestore>>,
}

impl Migrator for BulkMigrator {
    fn id(&self) -> &'static str {
        "bulk"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::Files
    }

    fn order(&self) -> i32 {
        1
    }

    fn scan(&self, ctx: &ScanContext, _cancel: &CancelToken) -> Result<()> {
        let mut item = self.new_item("all", "Bulk", "Bulk data", None);
        item.size_bytes = 200 << 20;
        ctx.add(item);
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        let noise = noise(1 << 20, 1);
        for i in 0..200 {
            ctx.writer.write_data(&self.entry(&[&i.to_string()]), &items[0].id, &noise, None)?;
        }
        Ok(())
    }

    fn restore_entry(
        &self,
        _ctx: &RestoreContext,
        _item: &InventoryItem,
        entry: &mut EntryStream,
        cancel: &CancelToken,
    ) -> Result<()> {
        entry.skip()?;
        if let Some(callback) = self.on_first_restore.lock().unwrap().take() {
            callback();
        }
        // Slow reader: lets the sender fill the connection's buffers before the cancel lands.
        thread::sleep(Duration::from_millis(50));
        cancel.check()
    }
}

/// Bytes that don't compress, the same for a given seed.
fn noise(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn pair(server_code: &str, client_code: &str) -> (Result<SecureChannel>, Result<SecureChannel>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_code = server_code.to_string();
    let server = thread::spawn(move || -> Result<SecureChannel> {
        let (stream, _) = listener.accept()?;
        SecureChannel::accept(stream, &server_code, &CancelToken::new())
    });
    let client = SecureChannel::connect("127.0.0.1", port, client_code, &CancelToken::new());
    (server.join().unwrap(), client)
}

fn loopback(code: Option<&str>) -> ReceiverOptions {
    ReceiverOptions {
        fixed_code: code.map(str::to_string),
        port: 0,
        user_label: None,
        bind_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
    }
}

fn no_shadow() -> CaptureOptions {
    CaptureOptions { use_shadow_copy: false, ..Default::default() }
}

fn no_restore_point() -> RestoreOptions {
    RestoreOptions { create_restore_point: false, ..Default::default() }
}

fn no_winget() -> ScanOptions {
    ScanOptions { query_winget: false, ..Default::default() }
}

#[test]
fn paired_pcs_exchange_messages_and_streams() {
    let (server, client) = pair("ABCDE-FGHJK", "abcde fghjk");
    let (server, client) = (server.unwrap(), client.unwrap());
    let cancel = CancelToken::new();

    client.send_json(MessageType::Status, &StatusMessage { text: "scanning".into() }).unwrap();
    client.send_json(MessageType::Hello, &HelloMessage { role: "sender".into(), ..Default::default() }).unwrap();
    let statuses = Mutex::new(Vec::new());
    let on_status = |text: &str| statuses.lock().unwrap().push(text.to_string());
    let hello: HelloMessage = server.receive_json(MessageType::Hello, &cancel, Some(&on_status)).unwrap();
    assert_eq!(hello.role, "sender");
    assert_eq!(*statuses.lock().unwrap(), ["scanning"]);

    let payload = noise(3_000_000, 7);
    let received = thread::scope(|s| {
        s.spawn(|| {
            let mut writer = server.data_writer();
            writer.write_all(&payload).unwrap();
            writer.complete().unwrap();
        });
        let mut received = Vec::new();
        client.data_reader(cancel.clone()).read_to_end(&mut received).unwrap();
        received
    });
    assert!(received == payload, "the stream arrived changed ({} of {} bytes)", received.len(), payload.len());
}

#[test]
fn a_wrong_code_fails_on_both_sides() {
    let (server, client) = pair("ABCDE-FGHJK", "ZZZZZ-ZZZZZ");
    assert!(matches!(client, Err(Error::PairingFailed(_))), "{:?}", client.err());
    assert!(matches!(server, Err(Error::PairingFailed(_))), "{:?}", server.err());
}

#[test]
fn a_generated_code_is_replaced_after_a_wrong_attempt() {
    let receiver = Arc::new(NetworkReceiver::start(&loopback(None)).unwrap());
    let first = receiver.code();
    let (changed_tx, changed) = mpsc::channel();
    receiver.on_code_changed(move |code| {
        let _ = changed_tx.send(code.to_string());
    });
    let cancel = CancelToken::new();
    let waiting = {
        let (receiver, cancel) = (receiver.clone(), cancel.clone());
        thread::spawn(move || receiver.wait_for_sender(&cancel).map(|_| ()))
    };

    let wrong = SenderSession::connect("127.0.0.1", receiver.port(), "ZZZZZ-ZZZZZ", &CancelToken::new());
    assert!(matches!(wrong, Err(Error::PairingFailed(_))), "{:?}", wrong.err());
    let replaced = changed.recv_timeout(Duration::from_secs(10)).expect("the code should change");
    assert_ne!(replaced, first);
    assert_eq!(receiver.code(), replaced);
    assert!(pairing_code::looks_valid(&replaced));

    cancel.cancel();
    assert!(matches!(waiting.join().unwrap(), Err(Error::Cancelled)));
}

#[test]
fn the_receiver_streams_a_restore_from_the_sender() {
    // The full network flow: NetworkReceiver + SenderSession over loopback, restoring through the engine.
    test_support::init();
    let receiver = NetworkReceiver::start(&loopback(Some("TESTC-ODE22"))).unwrap();
    let restored = Arc::new(Mutex::new(Vec::new()));
    let completed = Arc::new(Mutex::new(Vec::new()));

    let (capture, restore, report) = thread::scope(|s| {
        let receiving = s.spawn(|| {
            let cancel = CancelToken::new();
            let session = receiver.wait_for_sender(&cancel).unwrap();
            assert_eq!(session.peer().role, "sender");
            let inventory = session.receive_inventory(None, &cancel).unwrap();
            let fake = FakeMigrator { restored: restored.clone(), completed: completed.clone() };
            let engine = MigrationEngine::new(vec![Box::new(fake)]);
            session
                .restore(&engine, &Selection::all(&inventory), &no_shadow(), &no_restore_point(), None, &cancel)
                .unwrap()
        });

        let cancel = CancelToken::new();
        let sender = SenderSession::connect("127.0.0.1", receiver.port(), "testc ode22", &cancel).unwrap();
        assert_eq!(sender.peer().role, "receiver");
        let stages = Arc::new(Mutex::new(Vec::new()));
        let seen = stages.clone();
        sender.on_stage_changed(move |stage| seen.lock().unwrap().push(stage));
        let engine = MigrationEngine::new(vec![Box::new(FakeMigrator::default())]);
        let (capture, restore) = sender.run(&engine, &no_winget(), None, &cancel).unwrap();
        assert_eq!(
            *stages.lock().unwrap(),
            [
                SenderStage::Scanning,
                SenderStage::WaitingForChoices,
                SenderStage::Sending,
                SenderStage::WaitingForNewPc,
                SenderStage::Done
            ]
        );
        (capture, restore, receiving.join().unwrap())
    });

    assert!(capture.fatal_error.is_none(), "{:?}", capture.fatal_error);
    assert!(capture.target.is_some());
    assert_eq!(*restored.lock().unwrap(), ["Alpha", "Beta"]);
    assert_eq!(*completed.lock().unwrap(), ["Alpha", "Beta"]);
    assert!(report.fatal_error.is_none(), "{:?}", report.fatal_error);
    let restore = restore.expect("the new PC sends its report back");
    assert_eq!(restore.items.len(), report.items.len());
}

#[test]
fn cancelling_on_the_new_pc_does_not_leave_the_old_pc_hanging() {
    test_support::init();
    let receiver = Arc::new(NetworkReceiver::start(&loopback(Some("CANCE-LTEST"))).unwrap());
    let cancel = CancelToken::new();
    let receiving = {
        let (receiver, cancel) = (receiver.clone(), cancel.clone());
        thread::spawn(move || -> Result<MigrationReport> {
            let session = receiver.wait_for_sender(&CancelToken::new())?;
            let inventory = session.receive_inventory(None, &CancelToken::new())?;
            let later = cancel.clone();
            let bulk = BulkMigrator {
                on_first_restore: Mutex::new(Some(Box::new(move || {
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(200));
                        later.cancel();
                    });
                }))),
            };
            let engine = MigrationEngine::new(vec![Box::new(bulk)]);
            session.restore(&engine, &Selection::all(&inventory), &no_shadow(), &no_restore_point(), None, &cancel)
        })
    };

    let started = Instant::now();
    let sender = SenderSession::connect("127.0.0.1", receiver.port(), "CANCE-LTEST", &CancelToken::new()).unwrap();
    let (done_tx, done) = mpsc::channel();
    thread::spawn(move || {
        let engine = MigrationEngine::new(vec![Box::new(BulkMigrator::default())]);
        let _ = done_tx.send(sender.run(&engine, &no_winget(), None, &CancelToken::new()));
    });
    let (capture, restore) =
        done.recv_timeout(Duration::from_secs(30)).expect("the old PC should stop once the new PC cancels").unwrap();
    assert!(capture.cancelled || capture.fatal_error.is_some(), "The old PC should report that the transfer stopped.");
    assert!(restore.is_none());

    match receiving.join().unwrap() {
        Ok(report) => assert!(report.cancelled, "{:?}", report.fatal_error),
        Err(e) => assert!(matches!(e, Error::Cancelled), "{e}"),
    }
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[test]
fn a_cancel_from_the_old_pc_stops_the_new_pc_instead_of_hanging() {
    // The old PC's stream ends with Cancel mid-way; every later read must fail rather than wait.
    let (server, client) = pair("ABCDE-FGHJK", "ABCDE-FGHJK");
    let (server, client) = (server.unwrap(), client.unwrap());
    client.send(MessageType::Data, b"partial").unwrap();
    client.send(MessageType::Cancel, &[]).unwrap();

    let mut stream = server.data_reader(CancelToken::new());
    let mut buffer = [0u8; 100];
    let mut got = 0;
    while got < 7 {
        let read = stream.read(&mut buffer[got..]).unwrap();
        assert!(read > 0);
        got += read;
    }
    assert_eq!(&buffer[..got], b"partial");

    let first = stream.read(&mut buffer).unwrap_err();
    assert!(matches!(Error::from_io(first), Error::Remote(_)));
    let started = Instant::now();
    let second = stream.read(&mut buffer).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(matches!(Error::from_io(second), Error::Remote(_)));
}
