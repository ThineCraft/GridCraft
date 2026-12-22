//! Desktop live co-authoring (the ThineCraft bundle build): a file opened from a ShareCraft
//! library with `--sharecraft <server>/<library>/<item>` joins the file's live room, as the
//! browser editor does inside its ShareCraft page.
//!
//! - [`pipe`] asks DriveCraft for a room pass; the pipe stays open while the window is live, and
//!   DriveCraft holds the file for that long.
//! - [`socket`] runs the room's socket and transfers on a thread; [`LiveHost`] keeps the live seat
//!   (`gridcraft-live-seat`, shared with the browser) on the UI thread and is the screen's
//!   [`LiveLink`] while the session is shared.
//! - Until the room is joined (or at most 15 seconds) the window shows the local copy read-only
//!   with "Joining live editing…" (plan ruling P2). When the file is not live, or the join gives
//!   up, the pipe is closed first and only then does the window become editable, so DriveCraft
//!   treats later saves as ordinary uploads. While live, Save never writes the local file: the
//!   room keeps the file from its checkpoints.
//! - [`strip`] shows the state.
//!
//! The pass is never logged, never on a command line and never stored.

// A room admits only editors naming the same engine: a bundle that cannot name its own would
// never be let in, so it does not build.
const _: () = assert!(
    !matches!(gridcraft_engine::coauthor::ENGINE_ID.as_bytes(), b"unknown"),
    "the live engine id is \"unknown\": build the ThineCraft bundle from a git checkout or set GRIDCRAFT_BUILD_SHA"
);

pub mod notes;
pub mod pipe;
pub mod socket;
pub mod strip;
pub mod transfer;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gridcraft_engine::Session;
use gridcraft_engine::coauthor::{CellId, GRIDCRAFT_LIVE_FORMAT};
use gridcraft_engine::core::CellRef;
use gridcraft_live_seat::{CrashNotes, LiveCore, LiveEditorMsg, LivePageMsg, LiveSeat, Refused};
use gridcraft_ui_egui::SheetApp;
use gridcraft_ui_egui::live::{LiveLink, OtherPlace, READ_ONLY_REASON, SAVED_BY_ROOM};
use serde_json::Value as Json;

use pipe::Address;
use socket::{Command, Event};
pub use strip::{LiveState, StripView, Why};
use transfer::{CheckpointJob, HashJob};

/// The longest the window waits to join before it becomes editable, not live.
pub const JOIN_LIMIT: Duration = Duration::from_secs(15);
/// How long DriveCraft may take to start and open its pipe.
pub const PIPE_WAIT: Duration = Duration::from_secs(10);

/// What the window does with the shown workbook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The local copy, read-only.
    ReadOnly,
    /// The room's workbook, through the seat.
    Shared,
    /// An ordinary workbook.
    Local,
}

/// Whether this window has changes the stored file may not hold. Once the room has confirmed all
/// of this window's changes they lie at or before the log's head at that moment, so a stored
/// version through that position holds them, whether it is reported before or after the
/// confirmation reaches this window.
#[derive(Debug, Default)]
struct Unsaved {
    unsaved: bool,
    /// The position a stored version must reach, once every change was confirmed.
    need: Option<u64>,
    head: u64,
    /// The furthest position the room reported stored.
    stored: Option<u64>,
}

impl Unsaved {
    fn sent(&mut self) {
        self.unsaved = true;
        self.need = None;
    }

    fn head(&mut self, seq: u64) {
        self.head = self.head.max(seq);
    }

    /// The room confirmed every change this window sent.
    fn confirmed(&mut self) {
        if self.unsaved && self.need.is_none() {
            self.need = Some(self.head);
            self.settle();
        }
    }

    fn saved(&mut self, through: u64) {
        self.stored = Some(self.stored.map_or(through, |stored| stored.max(through)));
        self.settle();
    }

    fn settle(&mut self) {
        if let (Some(need), Some(stored)) = (self.need, self.stored)
            && stored >= need
        {
            self.unsaved = false;
            self.need = None;
        }
    }
}

struct Shared {
    core: LiveCore,
    /// What the screen's own changes produced, sent after the call.
    out: RefCell<Vec<LiveEditorMsg>>,
}

/// The live session beside the window.
pub struct LiveHost {
    shared: Rc<Shared>,
    worker: socket::Worker,
    state: LiveState,
    started: Instant,
    join_limit: Duration,
    /// The session was live once: the room's workbook is what the window shows from then on.
    been_live: bool,
    /// The thread stopped trying.
    ended: bool,
    /// The pipe is closed: DriveCraft no longer holds the file.
    released: bool,
    /// The file's name, shown as the workbook's title while shared.
    title: String,
    unsaved: Unsaved,
    /// Save was asked for and waits for a stored version.
    save_asked: bool,
    saved_shown: bool,
}

/// Wiring the host to its pipe, socket and transfers (stand-ins in tests).
pub struct Parts {
    pub connect_pipe: socket::ConnectPipe,
    pub dial: socket::Dial,
    pub transfer: Arc<dyn transfer::Transfer>,
    pub notes: Arc<dyn CrashNotes>,
}

/// Notes kept nowhere, when the app has no data folder.
struct NoNotes;

impl CrashNotes for NoNotes {
    fn read(&self, _: &str) -> Option<String> {
        None
    }
    fn write(&self, _: &str, _: &str) {}
    fn remove(&self, _: &str) {}
}

impl Parts {
    /// The real ones: DriveCraft's pipe, the WebSocket, HTTPS, and notes in `data`/live-notes.
    pub fn real(data: Option<std::path::PathBuf>) -> Self {
        let notes: Arc<dyn CrashNotes> = match data {
            Some(data) => Arc::new(notes::FileNotes::in_data_folder(data)),
            None => Arc::new(NoNotes),
        };
        Self {
            connect_pipe: Box::new(|| {
                // The first answer must come while the window still waits to join.
                let first_answer_by = now() + JOIN_LIMIT.saturating_sub(Duration::from_secs(1));
                pipe::connect_drivecraft(PIPE_WAIT, first_answer_by).map(|client| Box::new(client) as Box<dyn pipe::PassSource>)
            }),
            dial: Box::new(socket::dial),
            transfer: Arc::new(transfer::Https::new()),
            notes,
        }
    }
}

impl LiveHost {
    /// Starts joining `address`'s room for the file at `path`.
    pub fn start(ctx: egui::Context, address: Address, path: &std::path::Path, parts: Parts) -> std::io::Result<Self> {
        // The join limit is checked on a frame: one is due when it passes, whatever else happens.
        ctx.request_repaint_after(JOIN_LIMIT);
        let wake: socket::Wake = Arc::new(move || ctx.request_repaint());
        let worker = socket::spawn(address, parts.connect_pipe, parts.dial, parts.transfer, wake)?;
        let core = LiveCore::with_flag(parts.notes, Rc::default());
        let title = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(Self {
            shared: Rc::new(Shared { core, out: RefCell::default() }),
            worker,
            state: LiveState::Joining,
            started: now(),
            join_limit: JOIN_LIMIT,
            been_live: false,
            ended: false,
            released: false,
            title,
            unsaved: Unsaved::default(),
            save_asked: false,
            saved_shown: false,
        })
    }

    #[cfg(test)]
    pub fn state(&self) -> LiveState {
        self.state
    }

    /// What the strip shows.
    pub fn strip(&self) -> StripView {
        StripView {
            text: self.state.text(),
            saved: self.saved_shown && matches!(self.state, LiveState::Live { .. }),
            retry: self.state == LiveState::Retrying,
        }
    }

    /// Draws the strip; Retry tries to connect now.
    pub fn show_strip(&mut self, ui: &mut egui::Ui) {
        if strip::show(ui, &self.strip()) {
            let _ = self.worker.commands.send(Command::Retry);
        }
    }

    /// Leaves the room and releases the file (the window is closing).
    pub fn leave(&mut self) {
        let _ = self.worker.commands.send(Command::Leave);
    }

    fn now_ms(&self) -> u64 {
        now_ms()
    }

    fn mode(&self) -> Mode {
        match self.state {
            LiveState::Joining => Mode::ReadOnly,
            LiveState::Live { .. } | LiveState::Retrying => Mode::Shared,
            LiveState::NotLive(_) | LiveState::WrongVersion => {
                // The pipe closes before the window becomes editable.
                if self.released { Mode::Local } else { Mode::ReadOnly }
            }
        }
    }

    /// Runs one call into the app (`raw_input_hook`, `logic` or `ui`) with the live session's
    /// state applied: the local copy read-only while joining, the room's workbook lent to it
    /// while shared, nothing once the file is not live.
    pub fn during<T>(&mut self, app: &mut SheetApp, call: impl FnOnce(&mut SheetApp) -> T) -> T {
        self.pump();
        self.take_finished(app);
        let mode = self.mode();
        app.files_locked = mode != Mode::Local;
        let result = match mode {
            Mode::Local => call(app),
            Mode::ReadOnly => {
                app.live = Some(Box::new(ReadOnlyLink));
                let result = call(app);
                app.live = None;
                result
            }
            Mode::Shared => {
                let now = self.now_ms();
                let shared = Rc::clone(&self.shared);
                let title = self.title.clone();
                let mut shown = std::mem::replace(&mut app.session, Session::new());
                let (before, result) = shared.core.during(&mut shown, now, |session| {
                    std::mem::swap(session, &mut app.session);
                    app.live = Some(if shared.core.is_lent() {
                        if let Some(doc) = app.session.active_mut()
                            && doc.title != title
                        {
                            doc.title = title.clone();
                        }
                        Box::new(DesktopLink(Rc::clone(&shared))) as Box<dyn LiveLink>
                    } else {
                        Box::new(ReadOnlyLink)
                    });
                    let result = call(app);
                    app.live = None;
                    std::mem::swap(session, &mut app.session);
                    result
                });
                app.session = shown;
                self.dispatch(before);
                result
            }
        };
        let produced = std::mem::take(&mut *self.shared.out.borrow_mut());
        self.dispatch(produced);
        self.after_call(app, mode);
        result
    }

    /// The room's workbook, unshared, once a session that was live has stopped.
    fn take_finished(&self, app: &mut SheetApp) {
        if !self.been_live || self.shared.core.is_lent() {
            return;
        }
        if let Ok(mut seat) = self.shared.core.seat().try_borrow_mut()
            && let Some(finished) = seat.take_finished()
        {
            app.session = finished;
        }
    }

    /// Save while shared stores nothing locally: it is shown done once the room stored a version
    /// with this window's changes.
    fn after_call(&mut self, app: &mut SheetApp, mode: Mode) {
        if !app.toast.as_ref().is_some_and(|(text, _)| text == SAVED_BY_ROOM) {
            return;
        }
        match mode {
            Mode::Shared => {
                app.toast = None;
                self.save_asked = true;
                self.show_saved_if_done();
            }
            _ => app.toast = Some((self.state.text().to_string(), gridcraft_ui_egui::now_ms())),
        }
    }

    fn show_saved_if_done(&mut self) {
        if self.save_asked && !self.unsaved.unsaved {
            self.save_asked = false;
            self.saved_shown = true;
        }
    }

    /// Takes the thread's events into the seat.
    fn pump(&mut self) {
        while let Ok(event) = self.worker.events.try_recv() {
            match event {
                Event::Pass { document, can_edit } => {
                    self.hear(LivePageMsg::Start { document, format: GRIDCRAFT_LIVE_FORMAT.to_string(), can_edit });
                }
                Event::Open => self.hear(LivePageMsg::Open),
                Event::Frame(frame) => self.hear(LivePageMsg::Frame(frame)),
                Event::Closed => {
                    self.hear(LivePageMsg::Closed);
                    if matches!(self.state, LiveState::Live { .. }) {
                        self.state = LiveState::Retrying;
                    }
                }
                Event::Base(base) => self.hear(LivePageMsg::Base(base)),
                Event::People(people) => self.hear(LivePageMsg::People(people)),
                Event::Saved { through } => {
                    self.unsaved.saved(through);
                    self.show_saved_if_done();
                }
                Event::Head(seq) => self.unsaved.head(seq),
                Event::Retrying => {
                    if matches!(self.state, LiveState::Live { .. }) {
                        self.state = LiveState::Retrying;
                    }
                }
                Event::Ended(end) => {
                    log::info!("live: not live any more ({end:?})");
                    self.not_live(LiveState::ended(end), false);
                }
                Event::Released => self.released = true,
                Event::Tick => self.hear(LivePageMsg::Tick),
            }
        }
        if self.state == LiveState::Joining && self.started.elapsed() >= self.join_limit {
            log::info!("live: the room was not joined in time; the file opens on its own");
            self.not_live(LiveState::NotLive(Why::Unreachable), true);
        }
    }

    /// Stops the session in `state`: the seat stops, the thread is told to release the pipe
    /// (`release`, when it did not stop by itself), and the window unlocks once it has.
    fn not_live(&mut self, state: LiveState, release: bool) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.state = state;
        self.save_asked = false;
        self.saved_shown = false;
        if release {
            let _ = self.worker.commands.send(Command::Release);
        }
        if self.shared.core.seat().try_borrow().is_ok_and(|seat| seat.is_active()) {
            // Whatever the stop says goes nowhere: the socket is closing.
            let _ = self.shared.core.hear(LivePageMsg::Stop, self.now_ms());
            if !self.been_live
                && let Ok(mut seat) = self.shared.core.seat().try_borrow_mut()
            {
                // Never shown: the local copy stays.
                drop(seat.take_finished());
            }
        }
    }

    fn hear(&mut self, message: LivePageMsg) {
        if self.ended {
            return;
        }
        let out = self.shared.core.hear(message, self.now_ms());
        self.dispatch(out);
    }

    /// Sends what the seat produced to the thread, and follows its state.
    fn dispatch(&mut self, out: Vec<LiveEditorMsg>) {
        for message in out {
            if self.ended {
                return;
            }
            let command = match message {
                LiveEditorMsg::Send(frame) => {
                    if frame.starts_with(r#"{"type":"entry""#) {
                        self.unsaved.sent();
                        self.saved_shown = false;
                    }
                    Command::Send(frame)
                }
                LiveEditorMsg::Reset { kind } => Command::Reset(kind),
                LiveEditorMsg::Load { revision, at } => Command::Load { revision, at },
                LiveEditorMsg::Checkpoint { ticket, at, base, bytes, session_data, .. } => {
                    Command::Checkpoint(CheckpointJob { ticket, at, base, bytes, session_data })
                }
                LiveEditorMsg::Hash { ticket, at, sha256, session_sha256 } => Command::Hash(HashJob { ticket, at, sha256, session_sha256 }),
                LiveEditorMsg::Notice(notice) => {
                    let kind = notice.get("kind").and_then(Json::as_str).unwrap_or_default().to_string();
                    if matches!(kind.as_str(), "engine_mismatch" | "incompatible" | "build_refused") {
                        self.not_live(LiveState::WrongVersion, true);
                        return;
                    }
                    log::info!("live: notice {kind}");
                    continue;
                }
                LiveEditorMsg::State { phase, can_edit, waiting } => {
                    if waiting == 0 {
                        self.unsaved.confirmed();
                        self.show_saved_if_done();
                    }
                    if phase == "live" {
                        if !matches!(self.state, LiveState::Live { .. }) {
                            let _ = self.worker.commands.send(Command::Live);
                        }
                        self.state = LiveState::Live { view_only: !can_edit };
                        self.been_live = true;
                    } else if matches!(self.state, LiveState::Live { .. }) {
                        self.state = LiveState::Retrying;
                    }
                    continue;
                }
            };
            let _ = self.worker.commands.send(command);
        }
    }
}

impl Drop for LiveHost {
    fn drop(&mut self) {
        self.leave();
    }
}

/// The screen's link while the window is read-only: every change is refused.
struct ReadOnlyLink;

impl LiveLink for ReadOnlyLink {
    fn may_edit(&self) -> bool {
        false
    }
    fn offline(&self) -> bool {
        false
    }
    fn submit(&self, _: &mut Session, _: &str, _: Json, _: i32) -> Result<(), String> {
        Err(READ_ONLY_REASON.to_string())
    }
    fn undo(&self, _: &mut Session) -> Result<(), String> {
        Err(READ_ONLY_REASON.to_string())
    }
    fn redo(&self, _: &mut Session) -> Result<(), String> {
        Err(READ_ONLY_REASON.to_string())
    }
    fn set_editing(&self, _: bool) {}
    fn others(&self) -> Vec<OtherPlace> {
        Vec::new()
    }
    fn undo_labels(&self) -> Vec<String> {
        Vec::new()
    }
    fn history_waiting(&self) -> bool {
        false
    }
    fn cell_identity(&self, _: usize, _: CellRef) -> Option<CellId> {
        None
    }
    fn find_cell(&self, _: CellId) -> Option<(usize, CellRef)> {
        None
    }
}

/// The screen's link to the seat while shared: each call moves the shown session into the
/// coauthor and back, and keeps what it produced for the thread.
pub struct DesktopLink(Rc<Shared>);

impl DesktopLink {
    fn local(&self, session: &mut Session, call: impl FnOnce(&mut LiveSeat, u64) -> Result<Vec<LiveEditorMsg>, Refused>) -> Result<(), String> {
        let now = now_ms();
        let result = {
            let mut seat = self.0.core.seat().try_borrow_mut().map_err(|_| "the live session is busy".to_string())?;
            seat.with_session(session, |seat| call(seat, now))
        };
        match result {
            Ok(out) => {
                self.0.out.borrow_mut().extend(out);
                Ok(())
            }
            Err(refused) => {
                self.0.out.borrow_mut().extend(refused.out);
                Err(refused.error.to_string())
            }
        }
    }
}

/// The process clock, read in one place. The workspace keeps the std clock out of code the browser
/// build runs (it traps on wasm); this module is built only for the desktop bundle.
#[allow(clippy::disallowed_methods)] // off wasm only: `live` is never built for the browser
fn now() -> Instant {
    Instant::now()
}

/// The seat's clock for the link's own calls: the same process clock as the host's.
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    u64::try_from(START.get_or_init(now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl LiveLink for DesktopLink {
    fn may_edit(&self) -> bool {
        self.0.core.seat().try_borrow().is_ok_and(|seat| seat.may_edit())
    }
    fn offline(&self) -> bool {
        self.0.core.seat().try_borrow().is_ok_and(|seat| seat.offline())
    }
    fn submit(&self, session: &mut Session, id: &str, params: Json, origin_year: i32) -> Result<(), String> {
        self.local(session, |seat, now| seat.submit(id, params, origin_year, now))
    }
    fn undo(&self, session: &mut Session) -> Result<(), String> {
        self.local(session, LiveSeat::undo)
    }
    fn redo(&self, session: &mut Session) -> Result<(), String> {
        self.local(session, LiveSeat::redo)
    }
    fn set_editing(&self, editing: bool) {
        if let Ok(mut seat) = self.0.core.seat().try_borrow_mut() {
            seat.set_editing(editing);
        }
    }
    fn others(&self) -> Vec<OtherPlace> {
        self.0.core.seat().try_borrow().map(|seat| seat.others()).unwrap_or_default()
    }
    fn undo_labels(&self) -> Vec<String> {
        self.0.core.seat().try_borrow().map(|seat| seat.undo_labels()).unwrap_or_default()
    }
    fn history_waiting(&self) -> bool {
        self.0.core.seat().try_borrow().map_or(true, |seat| seat.history_waiting())
    }
    fn cell_identity(&self, sheet: usize, cell: CellRef) -> Option<CellId> {
        self.0.core.seat().try_borrow().ok()?.cell_identity(sheet, cell)
    }
    fn find_cell(&self, id: CellId) -> Option<(usize, CellRef)> {
        self.0.core.seat().try_borrow().ok()?.find_cell(id)
    }
}

#[cfg(test)]
mod tests;
