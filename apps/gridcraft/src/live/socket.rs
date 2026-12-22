//! The room's connection on a thread of its own: DriveCraft's pipe (the pass and the hold), the
//! WebSocket, and the base and checkpoint transfers. It does what the browser page does for its
//! frame (`web/live-host.js`): it relays frames between the socket and the seat, peeks at the few
//! server messages it acts on itself, waits longer after each failure, fetches the bases the
//! editor asks for and uploads its checkpoints. It never reads an entry or a presence note.
//!
//! The seat stays on the UI thread ([`gridcraft_live_seat::LiveCore`] is not `Send`); this thread
//! talks to it through two channels and wakes the window on every event.
//!
//! - Every socket after the first is opened with a fresh pass, asked of DriveCraft on the same
//!   pipe connection (the pass is good for joining). Transfers renew it when it is old.
//! - Reconnects wait 1, 2, 4, 8 and 15 seconds, then 15 seconds each time. Five refusals of the
//!   same kind in a row stop it, as the browser's rule does; a plain close is not a refusal,
//!   neither is a room that is busy (`unavailable`), and of the upgrade's answers only a 4xx other
//!   than 429 (too many requests) is.
//! - A room that closes without a frame right after the join is an older server refusing a join
//!   that names an engine: it is taken as an engine mismatch.
//! - The pipe is released only on [`Command::Release`], [`Command::Leave`] or the end of trying.

use std::net::{TcpStream, ToSocketAddrs as _};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gridcraft_live_seat::{MAX_FRAME_BYTES, PageBase, PagePerson};
use serde_json::{Value as Json, json};

use super::pipe::{Address, PassError, PassSource, PipeError, RoomPass};
use super::transfer::{CheckpointJob, HashJob, Room, Transfer, TransferError};

/// How often the seat is ticked.
pub const TICK: Duration = Duration::from_millis(250);
/// The waits before each reconnect; the last repeats.
const WAITS_S: [u64; 5] = [1, 2, 4, 8, 15];
/// Refusals of one kind in a row after which the connection stops for good.
const MAX_REFUSALS: u32 = 5;
/// A pass older than this is renewed before a transfer (passes last five minutes).
const RENEW_AFTER: Duration = Duration::from_secs(4 * 60);
/// How long the socket waits for a frame before the thread looks at its commands again.
const READ_WAIT: Duration = Duration::from_millis(50);
/// The refusal a room's close right after the join counts as (an older server refusing a join that
/// names an engine closes that way).
const CLOSED_AFTER_JOIN: &str = "closed_after_join";
/// How long connecting and the upgrade may take.
const CONNECT_WAIT: Duration = Duration::from_secs(10);

/// The room's socket: the WebSocket, or a stand-in in tests.
pub trait Conn: Send {
    fn send(&mut self, text: &str) -> std::io::Result<()>;
    /// The next frame, waiting at most a short while.
    fn recv(&mut self) -> Recv;
    fn close(&mut self);
}

pub enum Recv {
    Frame(String),
    Idle,
    /// The socket closed: `clean` when the room sent a close frame, not when the connection
    /// failed or was reset.
    Closed {
        clean: bool,
    },
}

/// Why a socket did not open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialError {
    /// The server answered the upgrade with this status.
    Refused(u16),
    /// `403 sync_off` on the upgrade: desktop sync was turned off.
    SyncOff,
    Network,
}

pub type Dial = Box<dyn Fn(&RoomPass) -> Result<Box<dyn Conn>, DialError> + Send>;
pub type ConnectPipe = Box<dyn FnOnce() -> Result<Box<dyn PassSource>, PipeError> + Send>;
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// What the UI asks of the thread.
pub enum Command {
    Send(String),
    /// The editor cannot follow the room: close, and join again after a wait.
    Reset(&'static str),
    Load {
        revision: Option<String>,
        at: u64,
    },
    Checkpoint(CheckpointJob),
    Hash(HashJob),
    /// The session is live: waits and refusal counts start afresh.
    Live,
    /// The person asked to try now.
    Retry,
    /// Close the socket and release DriveCraft's hold, without leaving the place.
    Release,
    /// Leave the place, close, and release the hold.
    Leave,
    /// A transfer finished (sent by the transfer's own thread).
    JobDone {
        generation: u64,
        job: Job,
        retried: bool,
        result: Result<Option<PageBase>, TransferError>,
    },
}

/// A transfer the editor asked for.
pub enum Job {
    Base { revision: Option<String>, at: u64 },
    Checkpoint(CheckpointJob),
    Hash(HashJob),
}

/// Why the thread stopped trying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// DriveCraft gave no pass (`not_live`, or anything else that is not a wait).
    NoPass(PassError),
    /// No DriveCraft pipe.
    NoPipe(PipeError),
    /// The room runs another engine, protocol or build.
    WrongVersion,
    /// The server removed this place.
    Removed,
    /// The document cannot be opened from the room's log.
    CannotOpen,
    /// Five refusals in a row.
    Repeated,
    /// Desktop sync was turned off for this file (`403 sync_off` from a transfer).
    SyncOff,
}

/// What the thread tells the UI.
pub enum Event {
    /// The first pass came: the session may start.
    Pass {
        document: String,
        can_edit: bool,
    },
    Open,
    Frame(String),
    Closed,
    Base(PageBase),
    People(Vec<PagePerson>),
    /// The room stored a version covering the log through `through`.
    Saved {
        through: u64,
    },
    /// The log reached this position (read from an entry frame's start; nothing else of it).
    Head(u64),
    /// Not connected; trying again after a wait.
    Retrying,
    Ended(End),
    /// The pipe is closed: DriveCraft no longer holds the file. Always the last event.
    Released,
    Tick,
}

/// The thread's ends of the channels.
pub struct Worker {
    pub commands: Sender<Command>,
    pub events: Receiver<Event>,
}

/// The reconnect waits and the refusal count.
#[derive(Default)]
pub struct Backoff {
    attempt: usize,
    last: Option<String>,
    repeats: u32,
}

impl Backoff {
    /// The wait before the next connection.
    pub fn wait(&mut self) -> Duration {
        let seconds = WAITS_S.get(self.attempt).copied().unwrap_or(WAITS_S[WAITS_S.len() - 1]);
        self.attempt += 1;
        Duration::from_secs(seconds)
    }

    /// Counts a refusal of `kind`; true once there were [`MAX_REFUSALS`] of it in a row.
    pub fn refused(&mut self, kind: &str) -> bool {
        if kind == "unavailable" {
            return false;
        }
        if self.last.as_deref() == Some(kind) {
            self.repeats += 1;
        } else {
            self.last = Some(kind.to_string());
            self.repeats = 1;
        }
        self.repeats >= MAX_REFUSALS
    }
}

/// Starts the thread for `address`. `connect_pipe` opens DriveCraft's pipe, `dial` the socket,
/// `transfer` the HTTP calls; `wake` is called after every event.
pub fn spawn(address: Address, connect_pipe: ConnectPipe, dial: Dial, transfer: Arc<dyn Transfer>, wake: Wake) -> std::io::Result<Worker> {
    let (commands, inbox) = std::sync::mpsc::channel();
    let (outbox, events) = std::sync::mpsc::channel();
    let own = commands.clone();
    std::thread::Builder::new().name("live-room".into()).spawn(move || {
        let mut room = Thread { address, dial, transfer, wake, events: outbox, own, inbox };
        room.run(connect_pipe);
    })?;
    Ok(Worker { commands, events })
}

struct Thread {
    address: Address,
    dial: Dial,
    transfer: Arc<dyn Transfer>,
    wake: Wake,
    events: Sender<Event>,
    own: Sender<Command>,
    inbox: Receiver<Command>,
}

/// The connection's state.
struct Link {
    pipe: Option<Box<dyn PassSource>>,
    pass: RoomPass,
    pass_at: Instant,
    /// Every socket after the first needs a fresh pass.
    used: bool,
    conn: Option<Box<dyn Conn>>,
    generation: u64,
    frames: usize,
    sent: usize,
    next_dial: Option<Instant>,
    backoff: Backoff,
    /// The highest log position seen.
    head: u64,
}

/// Whether the thread goes on.
enum Flow {
    Go,
    Stop,
}

impl Thread {
    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
        (self.wake)();
    }

    /// Stops: closes the socket (leaving the place first when `leave`), drops the pipe and says so.
    fn finish(&self, link: Option<&mut Link>, end: Option<End>, leave: bool) {
        if let Some(link) = link {
            if let Some(mut conn) = link.conn.take() {
                if leave {
                    let _ = conn.send(&json!({"type":"leave"}).to_string());
                }
                conn.close();
            }
            // Closing the pipe releases DriveCraft's hold.
            link.pipe = None;
        }
        if let Some(end) = end {
            self.emit(Event::Ended(end));
        }
        self.emit(Event::Released);
    }

    fn run(&mut self, connect_pipe: ConnectPipe) {
        let mut pipe = match connect_pipe() {
            Ok(pipe) => pipe,
            Err(error) => {
                log::info!("live: no DriveCraft pipe ({error:?})");
                return self.finish(None, Some(End::NoPipe(error)), false);
            }
        };
        let pass = match pipe.room_pass(&self.address) {
            Ok(pass) => pass,
            Err(error) => {
                log::info!("live: DriveCraft gave no room pass ({error:?})");
                drop(pipe);
                return self.finish(None, Some(End::NoPass(error)), false);
            }
        };
        let Some(document) = pass.document().map(str::to_string) else {
            drop(pipe);
            return self.finish(None, Some(End::NoPass(PassError::Other)), false);
        };
        self.emit(Event::Pass { document, can_edit: pass.can_edit });
        let mut link = Link {
            pipe: Some(pipe),
            pass,
            pass_at: super::now(),
            used: false,
            conn: None,
            generation: 0,
            frames: 0,
            sent: 0,
            next_dial: Some(super::now()),
            backoff: Backoff::default(),
            head: 0,
        };
        let mut last_tick = super::now();
        loop {
            // A pipe that broke (DriveCraft stopped answering) has released the hold.
            if link.pipe.is_none() {
                return self.finish(Some(&mut link), Some(End::NoPass(PassError::Pipe)), false);
            }
            // Commands first; with no socket, wait for one a little.
            loop {
                let next = if link.conn.is_some() {
                    self.inbox.try_recv().map_err(|e| matches!(e, TryRecvError::Disconnected))
                } else {
                    self.inbox.recv_timeout(READ_WAIT).map_err(|e| matches!(e, RecvTimeoutError::Disconnected))
                };
                match next {
                    Ok(command) => {
                        if let Flow::Stop = self.command(&mut link, command) {
                            return;
                        }
                    }
                    // The window is gone: leave.
                    Err(true) => return self.finish(Some(&mut link), None, true),
                    Err(false) => break,
                }
            }
            if link.conn.is_none()
                && link.next_dial.is_some_and(|at| super::now() >= at)
                && let Flow::Stop = self.dial(&mut link)
            {
                return;
            }
            if let Some(conn) = link.conn.as_mut() {
                match conn.recv() {
                    Recv::Frame(frame) => {
                        link.frames += 1;
                        if let Flow::Stop = self.frame(&mut link, frame) {
                            return;
                        }
                    }
                    Recv::Idle => {}
                    Recv::Closed { clean } => {
                        link.conn = None;
                        self.emit(Event::Closed);
                        if clean && link.sent > 0 && link.frames == 0 {
                            // An older server closes on a join that names an engine; once could be
                            // anything, so it counts as a refusal like any other.
                            log::info!("live: the room closed right after the join");
                            if link.backoff.refused(CLOSED_AFTER_JOIN) {
                                log::info!("live: the room closed right after the join five times; another version");
                                return self.finish(Some(&mut link), Some(End::WrongVersion), false);
                            }
                        }
                        self.again(&mut link);
                    }
                }
            }
            if last_tick.elapsed() >= TICK {
                last_tick = super::now();
                self.emit(Event::Tick);
            }
        }
    }

    /// Schedules the next socket after a wait and says so.
    fn again(&self, link: &mut Link) {
        link.next_dial = Some(super::now() + link.backoff.wait());
        self.emit(Event::Retrying);
    }

    /// A refusal of `kind`: stops after five in a row, otherwise tries again after a wait.
    fn refused(&self, link: &mut Link, kind: &str) -> Flow {
        if link.backoff.refused(kind) {
            log::info!("live: refused five times in a row ({kind}); stopped");
            return Flow::Stop;
        }
        self.again(link);
        Flow::Go
    }

    /// A fresh pass from DriveCraft on the open pipe. A pipe that fails is dropped at once, which
    /// releases the hold; the thread then ends.
    fn renew(&self, link: &mut Link) -> Result<(), PassError> {
        let asked = link.pipe.as_mut().ok_or(PassError::Pipe)?.room_pass(&self.address);
        if asked.as_ref().err() == Some(&PassError::Pipe) {
            link.pipe = None;
        }
        let pass = asked?;
        link.pass = pass;
        link.pass_at = super::now();
        Ok(())
    }

    fn dial(&self, link: &mut Link) -> Flow {
        link.next_dial = None;
        if link.used || link.pass_at.elapsed() >= RENEW_AFTER {
            match self.renew(link) {
                Ok(()) => {}
                Err(error) if error.may_retry() => {
                    self.again(link);
                    return Flow::Go;
                }
                Err(error) => {
                    log::info!("live: DriveCraft gave no room pass to reconnect ({error:?})");
                    self.finish(Some(link), Some(End::NoPass(error)), false);
                    return Flow::Stop;
                }
            }
        }
        link.used = true;
        match (self.dial)(&link.pass) {
            Ok(conn) => {
                link.conn = Some(conn);
                link.generation += 1;
                link.frames = 0;
                link.sent = 0;
                self.emit(Event::Open);
                Flow::Go
            }
            // Only a 4xx answer is a refusal of this person or this file. A server error (also
            // a proxy's, such as Cloudflare's 52x) or 429 (too many requests) passes: it is
            // retried like a network failure.
            Err(DialError::Refused(status @ 400..=499)) if status != 429 => {
                log::info!("live: the room refused the connection ({status})");
                match self.refused(link, &format!("http_{status}")) {
                    Flow::Go => Flow::Go,
                    Flow::Stop => {
                        self.finish(Some(link), Some(End::Repeated), false);
                        Flow::Stop
                    }
                }
            }
            Err(DialError::SyncOff) => {
                log::info!("live: desktop sync is off for this file; not live");
                self.finish(Some(link), Some(End::SyncOff), false);
                Flow::Stop
            }
            Err(DialError::Refused(status)) => {
                log::info!("live: the server did not open the room ({status}); trying again");
                self.again(link);
                Flow::Go
            }
            Err(DialError::Network) => {
                self.again(link);
                Flow::Go
            }
        }
    }

    fn frame(&self, link: &mut Link, frame: String) -> Flow {
        if let Some(seq) = entry_seq(&frame)
            && seq > link.head
        {
            link.head = seq;
            self.emit(Event::Head(seq));
        }
        let peeked = peek(&frame);
        self.emit(Event::Frame(frame));
        let Some(message) = peeked else { return Flow::Go };
        let end = match message.get("type").and_then(Json::as_str) {
            Some("people") => {
                if let Some(people) = message.get("people").and_then(Json::as_array) {
                    self.emit(Event::People(people_of(people)));
                }
                None
            }
            Some("live_joined") => {
                if let Some(people) = message.get("people").and_then(Json::as_array) {
                    self.emit(Event::People(people_of(people)));
                }
                None
            }
            Some("saved") => {
                if let Some(through) = message.get("through").and_then(Json::as_u64) {
                    log::debug!("live: the room stored a version through {through}");
                    self.emit(Event::Saved { through });
                }
                None
            }
            Some("engine_mismatch" | "incompatible" | "build_refused") => Some(End::WrongVersion),
            Some("cannot_open") => Some(End::CannotOpen),
            Some("removed") => Some(End::Removed),
            _ => None,
        };
        match end {
            Some(end) => {
                self.finish(Some(link), Some(end), false);
                Flow::Stop
            }
            None => Flow::Go,
        }
    }

    fn command(&self, link: &mut Link, command: Command) -> Flow {
        match command {
            Command::Send(text) => {
                if let Some(conn) = link.conn.as_mut() {
                    link.sent += 1;
                    if conn.send(&text).is_err() {
                        log::debug!("live: a frame could not be sent; the socket is closing");
                    }
                }
            }
            Command::Reset(kind) => {
                log::info!("live: the editor asked to reconnect ({kind})");
                if let Some(mut conn) = link.conn.take() {
                    conn.close();
                    self.emit(Event::Closed);
                }
                if let Flow::Stop = self.refused(link, kind) {
                    self.finish(Some(link), Some(End::Repeated), false);
                    return Flow::Stop;
                }
            }
            Command::Load { revision, at } => self.start(link, Job::Base { revision, at }, false),
            Command::Checkpoint(job) => self.start(link, Job::Checkpoint(job), false),
            Command::Hash(job) => self.start(link, Job::Hash(job), false),
            Command::JobDone { generation, job, retried, result } => return self.done(link, generation, job, retried, result),
            Command::Live => link.backoff = Backoff::default(),
            Command::Retry => {
                if link.conn.is_none() {
                    link.next_dial = Some(super::now());
                }
            }
            Command::Release => {
                self.finish(Some(link), None, false);
                return Flow::Stop;
            }
            Command::Leave => {
                self.finish(Some(link), None, true);
                return Flow::Stop;
            }
        }
        Flow::Go
    }

    /// The room's HTTP side with a pass that is not about to run out.
    fn room(&self, link: &mut Link) -> Room {
        if link.pass_at.elapsed() >= RENEW_AFTER
            && let Err(error) = self.renew(link)
        {
            log::info!("live: the pass could not be renewed for a transfer ({error:?})");
        }
        Room::from(&link.pass)
    }

    /// Runs `job` on a thread of its own with the current pass; the result comes back as
    /// [`Command::JobDone`].
    fn start(&self, link: &mut Link, job: Job, retried: bool) {
        let room = self.room(link);
        let (generation, own, transfer) = (link.generation, self.own.clone(), Arc::clone(&self.transfer));
        let wake = Arc::clone(&self.wake);
        let spawned = std::thread::Builder::new().name("live-transfer".into()).spawn(move || {
            let result = match &job {
                Job::Base { revision, at } => transfer.base(&room, revision.as_deref(), *at).map(Some),
                Job::Checkpoint(checkpoint) => transfer.checkpoint(&room, checkpoint).map(|()| None),
                Job::Hash(hash) => transfer.hash(&room, hash).map(|()| None),
            };
            let _ = own.send(Command::JobDone { generation, job, retried, result });
            wake();
        });
        if spawned.is_err() {
            log::warn!("live: no thread for a transfer; the editor is asked to join again");
            let _ = self.own.send(Command::Reset("transfer"));
        }
    }

    /// A finished transfer. A refused pass (`401`) is renewed once and the transfer tried once
    /// more; `sync_off` ends the session.
    fn done(&self, link: &mut Link, generation: u64, job: Job, retried: bool, result: Result<Option<PageBase>, TransferError>) -> Flow {
        match result {
            Err(TransferError::SyncOff) => {
                log::info!("live: desktop sync is off for this file; not live");
                self.finish(Some(link), Some(End::SyncOff), false);
                return Flow::Stop;
            }
            Err(TransferError::Status(401)) if !retried => match self.renew(link) {
                Ok(()) => {
                    log::info!("live: a transfer's pass was refused; trying once with a fresh pass");
                    self.start(link, job, true);
                    return Flow::Go;
                }
                Err(error) => log::info!("live: no fresh pass for a transfer ({error:?})"),
            },
            _ => {}
        }
        if generation != link.generation || link.conn.is_none() {
            return Flow::Go;
        }
        match (job, result) {
            (Job::Base { .. }, Ok(Some(base))) => self.emit(Event::Base(base)),
            (Job::Base { .. }, Ok(None)) => {}
            (Job::Base { .. }, Err(error)) => {
                log::info!("live: the base could not be fetched ({error:?})");
                return self.command(link, Command::Reset("base_fetch"));
            }
            (Job::Checkpoint(_) | Job::Hash(_), Ok(_)) => {}
            (Job::Checkpoint(CheckpointJob { ticket, .. }) | Job::Hash(HashJob { ticket, .. }), Err(error)) => {
                log::info!("live: a checkpoint transfer failed ({error:?}); the ticket goes back");
                if let Some(conn) = link.conn.as_mut() {
                    let _ = conn.send(&json!({"type":"checkpoint_failed","ticket":ticket}).to_string());
                }
            }
        }
        Flow::Go
    }
}

/// A server message the thread reads itself, read from the frame's start where the server writes
/// its type, so an entry or a presence note is never parsed here.
fn peek(frame: &str) -> Option<Json> {
    const PEEKED: &[&str] = &["people", "live_joined", "saved", "engine_mismatch", "incompatible", "build_refused", "cannot_open", "removed"];
    let rest = frame.strip_prefix(r#"{"type":""#)?;
    let kind = &rest[..rest.find('"')?];
    if !PEEKED.contains(&kind) {
        return None;
    }
    let message: Json = serde_json::from_str(frame).ok()?;
    (message.get("type").and_then(Json::as_str) == Some(kind)).then_some(message)
}

/// An entry frame's position, read from the frame's start where the server writes it; the rest
/// of the entry is never read here.
fn entry_seq(frame: &str) -> Option<u64> {
    let rest = frame.strip_prefix(r#"{"type":"entry","entry":{"seq":"#)?;
    let digits = &rest[..rest.find(|c: char| !c.is_ascii_digit())?];
    if digits.is_empty() || digits.len() > 19 {
        return None;
    }
    digits.parse().ok()
}

/// Colours for other people's places, by participant number.
const COLOURS: [&str; 8] = ["#1f77b4", "#d62728", "#2ca02c", "#9467bd", "#ff7f0e", "#17becf", "#e377c2", "#8c564b"];

/// The room's people as the seat takes them: names, initials and colours, as the page makes them.
fn people_of(people: &[Json]) -> Vec<PagePerson> {
    people
        .iter()
        .take(gridcraft_live_seat::MAX_PEOPLE)
        .filter_map(|person| {
            let participant = u32::try_from(person.get("participant")?.as_u64()?).ok()?;
            let name: String = person.get("name")?.as_str()?.chars().take(gridcraft_live_seat::MAX_NAME_CHARS).collect();
            Some(PagePerson {
                participant,
                initials: initials(&name),
                colour: COLOURS[participant as usize % COLOURS.len()].to_string(),
                connected: person.get("connected").and_then(Json::as_bool) == Some(true),
                name,
            })
        })
        .collect()
}

/// The first letters of the first and last words, in capitals.
fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let first = words.first().and_then(|w| w.chars().next());
    let last = (words.len() > 1).then(|| words.last().and_then(|w| w.chars().next())).flatten();
    first.into_iter().chain(last).flat_map(char::to_uppercase).take(gridcraft_live_seat::MAX_INITIALS_CHARS).collect()
}

// ---- the WebSocket ----

struct WsConn {
    ws: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
}

impl Conn for WsConn {
    fn send(&mut self, text: &str) -> std::io::Result<()> {
        self.ws.send(tungstenite::Message::text(text)).map_err(std::io::Error::other)
    }

    fn recv(&mut self) -> Recv {
        match self.ws.read() {
            Ok(tungstenite::Message::Text(text)) => Recv::Frame(text.as_str().to_owned()),
            Ok(tungstenite::Message::Close(_)) => {
                // The reply goes out on the flush.
                let _ = self.ws.flush();
                Recv::Closed { clean: true }
            }
            Ok(_) => {
                // Pings are answered on the next flush.
                let _ = self.ws.flush();
                Recv::Idle
            }
            Err(tungstenite::Error::Io(error)) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Recv::Idle,
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => Recv::Closed { clean: true },
            Err(_) => Recv::Closed { clean: false },
        }
    }

    fn close(&mut self) {
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
    }
}

fn set_timeouts(stream: &tungstenite::stream::MaybeTlsStream<TcpStream>, read: Duration) {
    let tcp = match stream {
        tungstenite::stream::MaybeTlsStream::Plain(tcp) => tcp,
        tungstenite::stream::MaybeTlsStream::Rustls(tls) => &tls.sock,
        _ => return,
    };
    let _ = tcp.set_read_timeout(Some(read));
}

/// The TLS settings: the operating system's verifier (the transfers' trust source too), with ring
/// as the crypto provider. `None`, said once in the log, when the verifier cannot be set up.
fn tls_config() -> Option<Arc<rustls::ClientConfig>> {
    use rustls_platform_verifier::BuilderVerifierExt as _;
    static CONFIG: OnceLock<Option<Arc<rustls::ClientConfig>>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let built = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .and_then(|builder| builder.with_platform_verifier());
            match built {
                Ok(builder) => Some(Arc::new(builder.with_no_client_auth())),
                Err(_) => {
                    log::warn!("live: the system's certificate verifier could not be loaded; secure connections will fail");
                    None
                }
            }
        })
        .clone()
}

/// Opens the room's socket with the pass as `Authorization: Bearer` on the upgrade.
pub fn dial(pass: &RoomPass) -> Result<Box<dyn Conn>, DialError> {
    use tungstenite::client::IntoClientRequest as _;
    let mut request = pass.room_url.as_str().into_client_request().map_err(|_| DialError::Network)?;
    let mut bearer = tungstenite::http::HeaderValue::from_str(&pass.pass.bearer()).map_err(|_| DialError::Network)?;
    bearer.set_sensitive(true);
    request.headers_mut().insert(tungstenite::http::header::AUTHORIZATION, bearer);
    let uri = request.uri();
    let host = uri.host().ok_or(DialError::Network)?.trim_start_matches('[').trim_end_matches(']').to_string();
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
    let tcp = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|_| DialError::Network)?
        .find_map(|addr| TcpStream::connect_timeout(&addr, CONNECT_WAIT).ok())
        .ok_or(DialError::Network)?;
    let _ = tcp.set_read_timeout(Some(CONNECT_WAIT));
    let _ = tcp.set_write_timeout(Some(CONNECT_WAIT));
    let _ = tcp.set_nodelay(true);
    let config = tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(MAX_FRAME_BYTES)).max_frame_size(Some(MAX_FRAME_BYTES));
    let connector = match (uri.scheme_str(), tls_config()) {
        (Some("wss"), Some(config)) => Some(tungstenite::Connector::Rustls(config)),
        (Some("wss"), None) => return Err(DialError::Network),
        _ => Some(tungstenite::Connector::Plain),
    };
    match tungstenite::client_tls_with_config(request, tcp, Some(config), connector) {
        Ok((ws, _)) => {
            set_timeouts(ws.get_ref(), READ_WAIT);
            Ok(Box::new(WsConn { ws }))
        }
        Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => {
            let status = response.status().as_u16();
            if status == 403 && response.body().as_deref().is_some_and(super::transfer::is_sync_off) {
                Err(DialError::SyncOff)
            } else {
                Err(DialError::Refused(status))
            }
        }
        Err(_) => Err(DialError::Network),
    }
}
