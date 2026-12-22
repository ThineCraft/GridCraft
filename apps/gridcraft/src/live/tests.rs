//! The live host against a stand-in DriveCraft pipe, a stand-in room socket and stand-in
//! transfers: the window's states, the pipe's hold, the pass, and Save while live.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use gridcraft_engine::core::{CellRef, Value};
use gridcraft_live_seat::PageBase;
use gridcraft_ui_egui::Services;
use serde_json::{Value as Json, json};

use super::pipe::{PassError, PassSource, RoomPass, Secret};
use super::socket::{Conn, DialError, Recv};
use super::transfer::{CheckpointJob, HashJob, Room, Transfer, TransferError};
use super::*;

const DOC: &str = "0f6b2a1c-0000-4000-8000-000000000001";
const SECRET: &str = "rp_SECRET";

fn address() -> Address {
    Address::parse("https://share.example.com/lib-1/item-1").unwrap()
}

fn pass(n: usize, can_edit: bool) -> RoomPass {
    RoomPass {
        pass: Secret::new(format!("{SECRET}{n}x")),
        room_url: format!("wss://share.example.com/ws/docs/{DOC}"),
        base_url: format!("https://share.example.com/api/docs/{DOC}/live-base"),
        checkpoint_url: format!("https://share.example.com/api/docs/{DOC}/live-checkpoint"),
        can_edit,
    }
}

/// Records every log line, to check the pass never reaches one.
struct Capture(Mutex<Vec<String>>);

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        if let Ok(mut lines) = self.0.lock() {
            lines.push(format!("{} {}", record.target(), record.args()));
        }
    }
    fn flush(&self) {}
}

fn captured() -> &'static Capture {
    static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();
    CAPTURE.get_or_init(|| {
        let capture: &'static Capture = Box::leak(Box::new(Capture(Mutex::default())));
        log::set_logger(capture).expect("the live tests own the test logger");
        log::set_max_level(log::LevelFilter::Trace);
        capture
    })
}

/// The stand-in DriveCraft: a fresh pass each time it is asked, or one refusal.
struct FakePipe {
    refuse: Arc<Mutex<Option<PassError>>>,
    can_edit: bool,
    asked: Arc<AtomicUsize>,
    released: Arc<AtomicBool>,
}

impl PassSource for FakePipe {
    fn room_pass(&mut self, _: &Address) -> Result<RoomPass, PassError> {
        let n = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        match *self.refuse.lock().unwrap() {
            Some(error) => Err(error),
            None => Ok(pass(n, self.can_edit)),
        }
    }
}

impl Drop for FakePipe {
    fn drop(&mut self) {
        self.released.store(true, Ordering::SeqCst);
    }
}

/// How the stand-in room answers a join.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
    Answer,
    Silent,
    Mismatch,
    /// Closes cleanly without a frame on the first join, then answers.
    CloseOnceSilently,
}

/// The stand-in room: what it sends (`None` closes), what it heard, and the passes it was given.
struct RoomState {
    join: Join,
    incoming: VecDeque<Option<String>>,
    heard: Vec<String>,
    bearers: Vec<String>,
    dials: usize,
    client: Option<String>,
    seq: u64,
    /// The status every upgrade is answered with, while set.
    refuse_dial: Option<u16>,
}

type SharedRoom = Arc<Mutex<RoomState>>;

fn joined_frames(seq: u64) -> Vec<String> {
    vec![
        json!({"type":"live_joined","session":"00000000-0000-0000-0000-00000000005e","participant":1,"place":{"is":"new"},
            "can_edit":true,"heartbeat_ms":60_000,"people":[]})
        .to_string(),
        json!({"type":"catchup","base":seq,"revision":"r1","from":seq,"head":seq}).to_string(),
    ]
}

struct FakeConn {
    room: SharedRoom,
}

impl Conn for FakeConn {
    fn send(&mut self, text: &str) -> std::io::Result<()> {
        let mut room = self.room.lock().unwrap();
        room.heard.push(text.to_string());
        let frame: Json = serde_json::from_str(text).unwrap_or_default();
        match frame["type"].as_str() {
            Some("live_join") => {
                room.client = frame["client"].as_str().map(str::to_string);
                match room.join {
                    Join::Answer => {
                        let seq = room.seq;
                        room.incoming.extend(joined_frames(seq).into_iter().map(Some));
                    }
                    Join::Silent => {}
                    Join::Mismatch => {
                        room.incoming.push_back(Some(r#"{"type":"engine_mismatch","room_engine":"older"}"#.to_string()));
                        room.incoming.push_back(None);
                    }
                    Join::CloseOnceSilently => {
                        room.join = Join::Answer;
                        room.incoming.push_back(None);
                    }
                }
            }
            Some("entry") => {
                room.seq += 1;
                // Written in the server's field order (`type` first, the entry's `seq` first).
                let rest = json!({"at_ms":1_795_219_200_000_i64,"seed":7,"kind":"change","participant":1,"client":room.client,
                    "local":frame["local"],"seen":frame["seen"],"payload":frame["payload"],"cancelled":false})
                .to_string();
                let entry = format!(r#"{{"type":"entry","entry":{{"seq":{},{}}}"#, room.seq, &rest[1..]);
                room.incoming.push_back(Some(entry));
            }
            _ => {}
        }
        Ok(())
    }

    fn recv(&mut self) -> Recv {
        let next = self.room.lock().unwrap().incoming.pop_front();
        match next {
            Some(Some(frame)) => Recv::Frame(frame),
            Some(None) => Recv::Closed { clean: true },
            None => {
                std::thread::sleep(Duration::from_millis(5));
                Recv::Idle
            }
        }
    }

    fn close(&mut self) {}
}

/// The room's HTTP side. Every call checks the pass as the server does: one DriveCraft gave out
/// first has run out when `first_pass_expired`.
#[derive(Default)]
struct FakeTransfer {
    uploads: Mutex<Vec<(String, String)>>,
    refused: Mutex<Vec<String>>,
    first_pass_expired: bool,
    sync_off: bool,
}

impl FakeTransfer {
    /// `expires`: the call checks the pass's age (the base, fetched at the join, comes first).
    fn check(&self, room: &Room, expires: bool) -> Result<(), TransferError> {
        if self.sync_off {
            return Err(TransferError::SyncOff);
        }
        if expires && self.first_pass_expired && room.pass.expose() == format!("{SECRET}1x") {
            self.refused.lock().unwrap().push(room.pass.expose().to_string());
            return Err(TransferError::Status(401));
        }
        Ok(())
    }
}

impl Transfer for FakeTransfer {
    fn base(&self, room: &Room, revision: Option<&str>, at: u64) -> Result<PageBase, TransferError> {
        self.check(room, false)?;
        let bytes = gridcraft_engine::io::save_bytes(&gridcraft_engine::model::Workbook::new(), "base.xlsx").map_err(|_| TransferError::Network)?;
        Ok(PageBase { revision: revision.map(str::to_string), at, bytes, session_data: None, stamp: None })
    }
    fn checkpoint(&self, room: &Room, job: &CheckpointJob) -> Result<(), TransferError> {
        self.check(room, true)?;
        self.uploads.lock().unwrap().push((job.ticket.clone(), room.pass.expose().to_string()));
        Ok(())
    }
    fn hash(&self, _: &Room, _: &HashJob) -> Result<(), TransferError> {
        Ok(())
    }
}

#[derive(Default)]
struct MemoryNotes(Mutex<std::collections::BTreeMap<String, String>>);

impl CrashNotes for MemoryNotes {
    fn read(&self, key: &str) -> Option<String> {
        self.0.lock().unwrap().get(key).cloned()
    }
    fn write(&self, key: &str, value: &str) {
        self.0.lock().unwrap().insert(key.to_string(), value.to_string());
    }
    fn remove(&self, key: &str) {
        self.0.lock().unwrap().remove(key);
    }
}

struct Harness {
    host: LiveHost,
    app: SheetApp,
    room: SharedRoom,
    asked: Arc<AtomicUsize>,
    released: Arc<AtomicBool>,
    transfer: Arc<FakeTransfer>,
    refuse: Arc<Mutex<Option<PassError>>>,
}

fn harness(refuse: Option<PassError>, join: Join) -> Harness {
    harness_with(refuse, join, FakeTransfer::default())
}

fn harness_with(refuse: Option<PassError>, join: Join, transfer: FakeTransfer) -> Harness {
    harness_full(refuse, join, transfer, false)
}

/// DriveCraft's pipe that opens but never answers; dropping it sets `released`.
struct SilentChannel(Arc<AtomicBool>);

impl super::pipe::Channel for SilentChannel {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        Ok(bytes.len())
    }
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
}

impl Drop for SilentChannel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// `silent_pipe`: DriveCraft opens its pipe but never answers (its first answer is due in 300 ms,
/// standing in for the join's limit).
fn harness_full(refuse: Option<PassError>, join: Join, transfer: FakeTransfer, silent_pipe: bool) -> Harness {
    captured();
    let mut session = Session::new();
    session.new_workbook();
    session.execute("cell.set", json!({"cell":"A1","input":"local"})).unwrap();
    let app = SheetApp::new(session, Services::default());
    let room: SharedRoom = Arc::new(Mutex::new(RoomState {
        join,
        incoming: VecDeque::new(),
        heard: Vec::new(),
        bearers: Vec::new(),
        dials: 0,
        client: None,
        seq: 0,
        refuse_dial: None,
    }));
    let (asked, released) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let refuse = Arc::new(Mutex::new(refuse));
    let pipe = FakePipe { refuse: Arc::clone(&refuse), can_edit: true, asked: Arc::clone(&asked), released: Arc::clone(&released) };
    let dial_room = Arc::clone(&room);
    let transfer = Arc::new(transfer);
    let parts = Parts {
        connect_pipe: Box::new(move || {
            if silent_pipe {
                let released = Arc::clone(&pipe.released);
                drop(pipe);
                released.store(false, Ordering::SeqCst);
                let channel = Box::new(SilentChannel(released));
                return Ok(Box::new(super::pipe::PipeClient::new(channel, Some(now() + Duration::from_millis(300)))) as Box<dyn PassSource>);
            }
            Ok(Box::new(pipe) as Box<dyn PassSource>)
        }),
        dial: Box::new(move |pass: &RoomPass| -> Result<Box<dyn Conn>, DialError> {
            let mut room = dial_room.lock().unwrap();
            room.dials += 1;
            room.bearers.push(pass.pass.bearer());
            room.incoming.clear();
            if let Some(status) = room.refuse_dial {
                return Err(DialError::Refused(status));
            }
            Ok(Box::new(FakeConn { room: Arc::clone(&dial_room) }))
        }),
        transfer: Arc::clone(&transfer) as Arc<dyn Transfer>,
        notes: Arc::new(MemoryNotes::default()),
    };
    let host = LiveHost::start(egui::Context::default(), address(), Path::new("C:/Files/Budget.xlsx"), parts).unwrap();
    Harness { host, app, room, asked, released, transfer, refuse }
}

impl Harness {
    fn frame(&mut self) {
        self.host.during(&mut self.app, |_| ());
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..1000 {
            self.frame();
            if done(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let heard = self.room.lock().unwrap().heard.iter().map(|frame| frame.chars().take(80).collect::<String>()).collect::<Vec<_>>();
        let log = captured().0.lock().unwrap().iter().filter(|line| line.contains("live")).rev().take(30).cloned().collect::<Vec<_>>();
        panic!(
            "timed out waiting for {what}; state {:?} {:?} asked {}; the room heard {heard:?}; log {log:#?}",
            self.host.state(),
            self.host.unsaved,
            self.host.save_asked
        );
    }

    fn edit(&mut self, text: &str) -> Result<Json, String> {
        self.host.during(&mut self.app, |app| app.run("cell.set", json!({"cell":"A1","input":text})))
    }

    fn a1(&mut self) -> Value {
        self.host.during(&mut self.app, |app| app.session.doc().unwrap().wb.sheet(0).unwrap().value(CellRef::parse("A1").unwrap()))
    }

    fn is_live(&mut self) -> bool {
        self.host.during(&mut self.app, |app| app.is_live())
    }

    fn heard(&self, kind: &str) -> usize {
        let marker = format!(r#""type":"{kind}""#);
        self.room.lock().unwrap().heard.iter().filter(|frame| frame.contains(&marker)).count()
    }

    fn push(&self, frame: Option<String>) {
        self.room.lock().unwrap().incoming.push_back(frame);
    }

    /// Presses Retry (skipping the waits) until done.
    fn retry_until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..1000 {
            let _ = self.host.worker.commands.send(Command::Retry);
            self.frame();
            if done(self) {
                return;
            }
            // Longer than the thread's wait for a command: it dials once none is waiting.
            std::thread::sleep(Duration::from_millis(80));
        }
        panic!("timed out retrying for {what}; state {:?}", self.host.state());
    }
}

fn live(h: &Harness) -> bool {
    matches!(h.host.state(), LiveState::Live { .. })
}

#[test]
fn window_is_read_only_until_joined() {
    let mut h = harness(None, Join::Silent);
    h.until("the join", |h| h.heard("live_join") == 1);
    assert_eq!(h.host.state(), LiveState::Joining);
    assert_eq!(h.host.strip().text, strip::JOINING);
    assert_eq!(h.edit("typed early"), Err(READ_ONLY_REASON.to_string()), "nothing is typed before the join");
    assert_eq!(h.a1(), Value::Text("local".into()), "the local copy is shown meanwhile");
    // The room answers.
    for frame in joined_frames(0) {
        h.push(Some(frame));
    }
    h.until("live", live);
    assert_eq!(h.host.strip().text, strip::LIVE);
    assert!(h.edit("7").is_ok());
    h.until("the entry", |h| h.heard("entry") == 1);
    assert!(!h.released.load(Ordering::SeqCst), "the file stays held while live");
}

#[test]
fn gives_up_joining_after_15_seconds_and_unlocks() {
    let mut h = harness(None, Join::Silent);
    h.host.join_limit = Duration::from_millis(300);
    h.until("giving up", |h| h.host.state() == LiveState::NotLive(Why::Unreachable));
    assert_eq!(h.host.strip().text, strip::UNREACHABLE);
    h.until("editable", |h| h.released.load(Ordering::SeqCst));
    assert!(!h.is_live());
    assert!(h.edit("mine").is_ok(), "the window is editable, not live");
    assert_eq!(h.a1(), Value::Text("mine".into()), "the local copy is kept and edited");
}

#[test]
fn not_live_releases_the_pipe_before_unlocking() {
    let mut h = harness(None, Join::Silent);
    h.host.join_limit = Duration::from_millis(200);
    for _ in 0..1000 {
        let released = Arc::clone(&h.released);
        let (editable, held) = h.host.during(&mut h.app, |app| (!app.is_live(), !released.load(Ordering::SeqCst)));
        if editable {
            assert!(!held, "the window became editable while DriveCraft still held the file");
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("never unlocked");
}

#[test]
fn not_live_answer_shows_not_live_text() {
    let mut h = harness(Some(PassError::NotLive), Join::Answer);
    h.until("not live", |h| h.host.state() == LiveState::NotLive(Why::NotLive) && h.released.load(Ordering::SeqCst));
    assert_eq!(h.host.strip().text, strip::NOT_LIVE);
    h.until("editable", |h| h.host.mode() == Mode::Local);
    assert!(h.edit("mine").is_ok());
    assert_eq!(h.room.lock().unwrap().dials, 0, "no room is joined without a pass");
}

#[test]
fn socket_drop_shows_retrying_and_renews_pass() {
    let mut h = harness(None, Join::Answer);
    h.until("live", live);
    h.push(None);
    h.until("retrying", |h| h.host.state() == LiveState::Retrying);
    let view = h.host.strip();
    assert_eq!((view.text, view.retry), (strip::RETRYING, true));
    assert!(h.edit("offline").is_err(), "changes wait for the connection");
    assert!(!h.released.load(Ordering::SeqCst), "the hold is kept while trying again");
    h.until("live again", live);
    let room = h.room.lock().unwrap();
    assert_eq!(room.dials, 2);
    assert_ne!(room.bearers[0], room.bearers[1], "the reconnect carries a fresh pass");
    assert_eq!(h.asked.load(Ordering::SeqCst), 2, "the pass was renewed on the same pipe");
}

#[test]
fn engine_mismatch_shows_version_text_and_stops() {
    {
        let mut h = harness(None, Join::Mismatch);
        h.until("the version text", |h| h.host.state() == LiveState::WrongVersion);
        assert_eq!(h.host.strip().text, strip::WRONG_VERSION);
        h.until("released", |h| h.released.load(Ordering::SeqCst));
        // Longer than the first reconnect wait: no second socket.
        for _ in 0..150 {
            h.frame();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(h.room.lock().unwrap().dials, 1, "a mismatch is not retried");
        assert_eq!(h.host.state(), LiveState::WrongVersion);
        assert!(h.edit("mine").is_ok(), "the file opens on its own");
    }
}

#[test]
fn save_while_live_requests_checkpoint_and_shows_saved_to_sharecraft() {
    let mut h = harness(None, Join::Answer);
    h.until("live", live);
    assert!(h.edit("7").is_ok());
    h.until("the entry confirmed", |h| h.heard("entry") == 1 && h.room.lock().unwrap().incoming.is_empty());
    for _ in 0..20 {
        h.frame();
    }
    let saved = h.host.during(&mut h.app, |app| app.run("file.save", json!({})));
    assert!(saved.is_ok());
    assert!(!h.host.strip().saved, "not stored yet");
    // The room asks this window for the checkpoint and stores it.
    h.push(Some(
        json!({"type":"checkpoint_ticket","ticket":"6f0b8a52-1c1d-4c55-9a64-2f1d1f8d0a01","purpose":"write","at":1,"base":"r1","major":null})
            .to_string(),
    ));
    h.until("the upload", |h| !h.transfer.uploads.lock().unwrap().is_empty());
    h.push(Some(r#"{"type":"saved","revision":"r2","through":1,"verified":false,"major":false}"#.to_string()));
    h.until("saved", |h| h.host.strip().saved);
    assert_eq!(h.host.strip().text, strip::LIVE);
    let uploads = h.transfer.uploads.lock().unwrap();
    assert!(uploads[0].1.starts_with(SECRET), "the upload carries the room pass");
}

#[test]
fn pass_never_appears_in_logs_or_args() {
    let capture = captured();
    let mut h = harness(None, Join::Answer);
    h.until("live", live);
    h.push(None);
    h.until("live again", |h| h.room.lock().unwrap().dials == 2 && live(h));
    assert!(h.room.lock().unwrap().bearers.iter().all(|bearer| bearer.starts_with("Bearer rp_")), "the pass goes as the bearer");
    let lines = capture.0.lock().unwrap();
    assert!(!lines.is_empty());
    assert!(lines.iter().all(|line| !line.contains(SECRET)), "a log line holds the pass");
    assert!(!format!("{:?}", pass(1, true)).contains(SECRET), "Debug shows the pass");
    let command = super::pipe::drivecraft_command(Path::new("C:/Program Files/ThineCraft/gridcraft.exe")).unwrap();
    assert!(command.get_args().all(|arg| !arg.to_string_lossy().contains(SECRET)));
}

#[test]
fn checkpoint_after_pass_expiry_asks_for_a_fresh_pass() {
    // The first pass ran out after the socket opened on it: the room's HTTP side refuses it.
    let mut h = harness_with(None, Join::Answer, FakeTransfer { first_pass_expired: true, ..FakeTransfer::default() });
    h.until("live", live);
    let asked = h.asked.load(Ordering::SeqCst);
    h.push(Some(
        json!({"type":"checkpoint_ticket","ticket":"6f0b8a52-1c1d-4c55-9a64-2f1d1f8d0a02","purpose":"write","at":0,"base":"r1","major":null})
            .to_string(),
    ));
    h.until("the upload", |h| !h.transfer.uploads.lock().unwrap().is_empty());
    assert!(h.asked.load(Ordering::SeqCst) > asked, "DriveCraft was asked for a fresh pass on the open pipe");
    assert!(!h.transfer.refused.lock().unwrap().is_empty(), "the old pass was tried and refused");
    let uploads = h.transfer.uploads.lock().unwrap();
    assert_ne!(uploads[0].1, format!("{SECRET}1x"), "the upload went with the fresh pass");
    assert_eq!(h.heard("checkpoint_failed"), 0, "the ticket was not given back");
    assert!(!h.released.load(Ordering::SeqCst));
}

#[test]
fn sync_off_turns_the_file_not_live_and_releases_the_pipe() {
    let mut h = harness_with(None, Join::Answer, FakeTransfer { sync_off: true, ..FakeTransfer::default() });
    h.until("not live", |h| h.host.state() == LiveState::NotLive(Why::SyncOff));
    assert_eq!(h.host.strip().text, strip::SYNC_OFF);
    for _ in 0..1000 {
        let released = Arc::clone(&h.released);
        let (editable, held) = h.host.during(&mut h.app, |app| (!app.is_live() && !app.files_locked, !released.load(Ordering::SeqCst)));
        if editable {
            assert!(!held, "the window became editable while DriveCraft still held the file");
            assert!(h.edit("mine").is_ok());
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("never unlocked");
}

#[test]
fn drivecraft_that_never_answers_unlocks_after_the_join_limit() {
    let mut h = harness_full(None, Join::Answer, FakeTransfer::default(), true);
    h.host.join_limit = Duration::from_millis(400);
    h.until("the pipe given up", |h| h.released.load(Ordering::SeqCst));
    h.until("editable", |h| h.host.mode() == Mode::Local);
    assert_eq!(h.host.state(), LiveState::NotLive(Why::Other));
    assert_eq!(h.host.strip().text, strip::WENT_WRONG);
    assert!(h.edit("mine").is_ok(), "the file opens on its own");
    assert_eq!(h.room.lock().unwrap().dials, 0, "no room is joined without a pass");
}

#[test]
fn one_silent_close_after_join_retries() {
    let mut h = harness(None, Join::CloseOnceSilently);
    h.until("live after the second socket", live);
    assert_eq!(h.room.lock().unwrap().dials, 2, "the close was retried, not taken as another version");
    assert!(!h.released.load(Ordering::SeqCst), "the hold is kept");
}

#[test]
fn upgrade_429_and_5xx_keep_retrying() {
    let mut h = harness(None, Join::Answer);
    h.until("live", live);
    for status in [429, 502, 503, 524] {
        h.room.lock().unwrap().refuse_dial = Some(status);
        if live(&h) {
            h.push(None);
            h.until("retrying", |h| h.host.state() == LiveState::Retrying);
        }
        let before = h.room.lock().unwrap().dials;
        h.retry_until("more than five tries", |h| h.room.lock().unwrap().dials >= before + 8);
        assert_eq!(h.host.state(), LiveState::Retrying, "{status} never ends the session");
        assert!(!h.released.load(Ordering::SeqCst), "the hold is kept");
    }
    h.room.lock().unwrap().refuse_dial = None;
    h.retry_until("live again", live);
    // A 4xx is a refusal: five in a row stop it.
    h.room.lock().unwrap().refuse_dial = Some(403);
    h.push(None);
    h.retry_until("stopped", |h| matches!(h.host.state(), LiveState::NotLive(_)) && h.released.load(Ordering::SeqCst));
    assert_eq!(h.host.strip().text, strip::KEPT_FAILING);
}

#[test]
fn offline_renewal_keeps_retrying() {
    let mut h = harness(None, Join::Answer);
    h.until("live", live);
    *h.refuse.lock().unwrap() = Some(PassError::Offline);
    h.push(None);
    h.until("retrying", |h| h.host.state() == LiveState::Retrying);
    h.retry_until("more than five renewals", |h| h.asked.load(Ordering::SeqCst) >= 9);
    assert_eq!(h.host.state(), LiveState::Retrying);
    assert!(!h.released.load(Ordering::SeqCst), "the pipe is held while trying again");
    assert_eq!(h.room.lock().unwrap().dials, 1, "no socket without a pass");
    *h.refuse.lock().unwrap() = None;
    h.retry_until("live again", live);
}

#[test]
fn each_end_reason_has_its_own_strip_text() {
    use super::pipe::PipeError;
    use super::socket::End;
    let text = |end| LiveState::ended(end).text();
    assert_eq!(text(End::NoPass(PassError::NotLive)), "Not live: this file is edited one person at a time.");
    assert_eq!(text(End::NoPass(PassError::NotSignedIn)), "Not live: DriveCraft is not signed in to ShareCraft.");
    assert_eq!(text(End::NoPass(PassError::Offline)), "Not live: ShareCraft could not be reached.");
    assert_eq!(text(End::SyncOff), "Not live: desktop sync is off for this site.");
    assert_eq!(text(End::NoPass(PassError::UnknownFile)), "Not live: DriveCraft does not sync this file.");
    assert_eq!(text(End::Repeated), "Not live: the connection to ShareCraft kept failing.");
    assert_eq!(text(End::WrongVersion), strip::WRONG_VERSION);
    for other in [
        End::NoPass(PassError::Other),
        End::NoPass(PassError::Pipe),
        End::NoPass(PassError::WrongOrigin),
        End::NoPipe(PipeError::NotRunning),
        End::CannotOpen,
        End::Removed,
    ] {
        assert_eq!(text(other), "Not live: something went wrong.", "{other:?}");
    }
}
