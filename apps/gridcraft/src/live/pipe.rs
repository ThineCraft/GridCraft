//! DriveCraft's pipe: the room pass for a ShareCraft file.
//!
//! One line of JSON each way on `\\.\pipe\io.thinecraft.drivecraft.<user>`:
//! `{"room_pass":{"address":"<server>/<library>/<item>"}}`, answered `{"ok":{pass, room_url,
//! base_url, checkpoint_url, expires_at, can_edit}}` or `{"error":{reason, detail}}`. The
//! connection stays open while GridCraft is live: DriveCraft holds the file for as long as it is,
//! and a second `room_pass` on it renews the pass for a reconnect. Closing it releases the hold.
//!
//! Before anything is sent the pipe's server must run as this Windows user (another user could
//! have made the pipe name first), and every address in an answer must be on the ShareCraft
//! server the launch named. The pass is never logged, never put on a command line and never
//! written anywhere: [`Secret`] has no `Display` and its `Debug` hides it.

use std::fmt;
use std::io::Write as _;
use std::time::Duration;

use serde_json::{Value as Json, json};

/// The longest answer line read from the pipe.
const MAX_ANSWER_BYTES: u64 = 64 << 10;
/// The longest pass taken: it goes into an `Authorization` header.
const MAX_PASS_CHARS: usize = 512;
/// The longest address in an answer.
const MAX_URL_CHARS: usize = 2048;
/// The longest library or item id in a launch's address.
const MAX_ID_CHARS: usize = 128;

/// A secret (the room pass): shown nowhere, compared nowhere, sent only as a bearer.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    #[cfg(test)]
    pub fn new(text: String) -> Self {
        Self(text)
    }

    /// The secret itself (tests only: it leaves this process only through [`Secret::bearer`]).
    #[cfg(test)]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// `Bearer <pass>`.
    pub fn bearer(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// A ShareCraft file as DriveCraft names it: `<server>/<library>/<item>`, where `<server>` is the
/// URL origin without a trailing slash and the library and item are the sync API's ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    /// `https://host[:port]` (or `http://` for a server on this computer), as the launch wrote it.
    pub server: String,
    /// The server's origin with the scheme and host in lower case, for comparisons.
    origin: String,
    pub library: String,
    pub item: String,
}

impl Address {
    /// The address in a launch's `--sharecraft`, or `None` for anything else. Plain `http` is
    /// taken only for `localhost`, `127.0.0.1` and `[::1]`.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.rsplitn(3, '/');
        let item = parts.next()?;
        let library = parts.next()?;
        let server = parts.next()?;
        let id = |id: &str| !id.is_empty() && id.len() <= MAX_ID_CHARS && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        let origin = origin_of(server)?;
        if !id(item) || !id(library) || !origin.eq_ignore_ascii_case(server) {
            return None;
        }
        let plain = origin.strip_prefix("http://");
        if plain.is_some_and(|authority| !is_this_computer(authority)) || !(plain.is_some() || origin.starts_with("https://")) {
            return None;
        }
        Some(Self { server: server.to_string(), origin, library: library.to_string(), item: item.to_string() })
    }

    /// The address as DriveCraft takes it.
    pub fn text(&self) -> String {
        format!("{}/{}/{}", self.server, self.library, self.item)
    }

    /// The origin the room's socket must be on: `wss://` for `https://`, `ws://` for `http://`.
    fn socket_origin(&self) -> Option<String> {
        if let Some(rest) = self.origin.strip_prefix("https://") {
            Some(format!("wss://{rest}"))
        } else {
            self.origin.strip_prefix("http://").map(|rest| format!("ws://{rest}"))
        }
    }
}

/// Whether an authority (`host[:port]`) names this computer.
fn is_this_computer(authority: &str) -> bool {
    let host = if authority.starts_with('[') {
        authority.split_inclusive(']').next().unwrap_or(authority)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// The origin of `url` (`scheme://host[:port]`, scheme and host in lower case), when it is an
/// `http`, `https`, `ws` or `wss` URL whose authority has no user part. `None` otherwise.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_ok = !authority.is_empty()
        && authority.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
        && !authority.starts_with(':');
    host_ok.then(|| format!("{scheme}://{}", authority.to_ascii_lowercase()))
}
/// Whether `url` is on `origin` exactly and names a path under it.
fn on_origin(url: &str, origin: &str) -> bool {
    origin_of(url).as_deref() == Some(origin) && url.as_bytes().get(origin.len()) == Some(&b'/')
}

/// The room's addresses and its pass, from DriveCraft.
#[derive(Clone, Debug)]
pub struct RoomPass {
    pub pass: Secret,
    pub room_url: String,
    pub base_url: String,
    pub checkpoint_url: String,
    /// Whether the person may edit the file.
    pub can_edit: bool,
}

impl RoomPass {
    /// The document id: the room's last path segment.
    pub fn document(&self) -> Option<&str> {
        let id = self.room_url.rsplit('/').next()?;
        (!id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then_some(id)
    }
}

/// Why no pass came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassError {
    /// The file is edited one person at a time (`409 not_live`).
    NotLive,
    NotSignedIn,
    /// DriveCraft does not sync this file.
    UnknownFile,
    /// DriveCraft cannot reach the server now.
    Offline,
    Other,
    /// An address in the answer is not on the launch's server.
    WrongOrigin,
    /// The pipe could not be opened or read.
    Pipe,
}

impl PassError {
    /// Whether a later try may get a pass (the room then shows "trying again").
    pub fn may_retry(self) -> bool {
        matches!(self, Self::Offline)
    }
}

/// Reads one pipe answer for `address`: a pass whose addresses are all on the address's server.
pub fn parse_answer(line: &str, address: &Address) -> Result<RoomPass, PassError> {
    let answer: Json = serde_json::from_str(line.trim_end()).map_err(|_| PassError::Other)?;
    if let Some(error) = answer.get("error") {
        return Err(match error.get("reason").and_then(Json::as_str) {
            Some("not_live") => PassError::NotLive,
            Some("not_signed_in") => PassError::NotSignedIn,
            Some("unknown_file") => PassError::UnknownFile,
            Some("offline") => PassError::Offline,
            _ => PassError::Other,
        });
    }
    let ok = answer.get("ok").ok_or(PassError::Other)?;
    let text = |field: &str, max: usize| ok.get(field).and_then(Json::as_str).filter(|v| !v.is_empty() && v.len() <= max).map(str::to_string);
    let pass = text("pass", MAX_PASS_CHARS).filter(|p| p.bytes().all(|b| b.is_ascii_graphic())).ok_or(PassError::Other)?;
    let room_url = text("room_url", MAX_URL_CHARS).ok_or(PassError::Other)?;
    let base_url = text("base_url", MAX_URL_CHARS).ok_or(PassError::Other)?;
    let checkpoint_url = text("checkpoint_url", MAX_URL_CHARS).ok_or(PassError::Other)?;
    let can_edit = ok.get("can_edit").and_then(Json::as_bool).ok_or(PassError::Other)?;
    let socket_origin = address.socket_origin().ok_or(PassError::WrongOrigin)?;
    if !on_origin(&room_url, &socket_origin) || !on_origin(&base_url, &address.origin) || !on_origin(&checkpoint_url, &address.origin) {
        return Err(PassError::WrongOrigin);
    }
    // The socket library takes only a lower-case scheme.
    let room_url = lower_scheme(&room_url);
    let pass = RoomPass { pass: Secret(pass), room_url, base_url, checkpoint_url, can_edit };
    pass.document().ok_or(PassError::Other)?;
    Ok(pass)
}

/// `url` with its scheme in lower case.
fn lower_scheme(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => format!("{}://{rest}", scheme.to_ascii_lowercase()),
        None => url.to_string(),
    }
}

/// The request line for `address`.
pub fn request(address: &Address) -> String {
    let mut line = json!({ "room_pass": { "address": address.text() } }).to_string();
    line.push('\n');
    line
}

/// Where passes come from: DriveCraft's pipe, or a stand-in in tests. Dropping it releases the hold.
pub trait PassSource: Send {
    /// A pass for `address`; asking again renews it.
    fn room_pass(&mut self, address: &Address) -> Result<RoomPass, PassError>;
}

/// How long a renewal may wait for DriveCraft's answer.
pub const ANSWER_WAIT: Duration = Duration::from_secs(10);
/// How often an unanswered pipe is looked at again.
const POLL: Duration = Duration::from_millis(20);

/// The pipe's two directions: DriveCraft's pipe, or a stand-in in tests. `read` never blocks: it
/// returns `Ok(0)` when nothing has arrived yet (a closed pipe reads the same, and is found out
/// by the answer's deadline).
pub trait Channel: Send {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize>;
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize>;
}

/// The open pipe to DriveCraft. A request that is not answered by its deadline breaks it: the
/// pipe is never used again, and dropping it releases the hold.
pub struct PipeClient {
    channel: Box<dyn Channel>,
    /// When the first answer must have come (the join's limit); later ones get [`ANSWER_WAIT`].
    first_deadline: Option<std::time::Instant>,
    broken: bool,
}

impl PipeClient {
    pub fn new(channel: Box<dyn Channel>, first_deadline: Option<std::time::Instant>) -> Self {
        Self { channel, first_deadline, broken: false }
    }

    fn exchange(&mut self, request: &[u8], deadline: std::time::Instant) -> Result<String, PassError> {
        let mut sent = 0;
        while sent < request.len() {
            match self.channel.write(&request[sent..]) {
                Ok(0) => {}
                Ok(n) => sent += n,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return Err(PassError::Pipe),
            }
            if sent < request.len() {
                if super::now() >= deadline {
                    return Err(PassError::Pipe);
                }
                std::thread::sleep(POLL);
            }
        }
        let mut answer = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            match self.channel.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    answer.extend_from_slice(&buf[..n]);
                    if let Some(end) = answer.iter().position(|&b| b == b'\n') {
                        // One answer per request: anything after the line is not ours.
                        answer.truncate(end + 1);
                        return String::from_utf8(answer).map_err(|_| PassError::Other);
                    }
                    if answer.len() as u64 > MAX_ANSWER_BYTES {
                        return Err(PassError::Pipe);
                    }
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return Err(PassError::Pipe),
            }
            if super::now() >= deadline {
                return Err(PassError::Pipe);
            }
            std::thread::sleep(POLL);
        }
    }
}

impl PassSource for PipeClient {
    fn room_pass(&mut self, address: &Address) -> Result<RoomPass, PassError> {
        if self.broken {
            return Err(PassError::Pipe);
        }
        let deadline = self.first_deadline.take().unwrap_or_else(|| super::now() + ANSWER_WAIT);
        match self.exchange(request(address).as_bytes(), deadline) {
            Ok(line) => parse_answer(&line, address),
            Err(error) => {
                log::info!("live: DriveCraft did not answer on its pipe in time; the pipe is closed");
                self.broken = true;
                Err(error)
            }
        }
    }
}

/// The pipe's name for this Windows user.
pub fn pipe_name(user: &str) -> String {
    format!(r"\\.\pipe\io.thinecraft.drivecraft.{user}")
}

/// The user part of the pipe's name, from the same source as DriveCraft's: `USERNAME`, or the
/// account's name when that is unset.
#[cfg(windows)]
pub fn pipe_user() -> Option<String> {
    match std::env::var("USERNAME") {
        Ok(user) if !user.is_empty() => Some(user),
        _ => winsafe::GetUserName().ok(),
    }
}

/// Why the pipe could not be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeError {
    /// No DriveCraft answered within the wait.
    NotRunning,
    /// The pipe's server is not this user's process.
    WrongOwner,
    /// Not on Windows, or no user name.
    Unavailable,
}

/// DriveCraft's command: `drivecraft-app.exe --hidden` from this executable's own folder. Nothing
/// else goes on its command line.
pub fn drivecraft_command(exe: &std::path::Path) -> Option<std::process::Command> {
    let mut command = std::process::Command::new(exe.parent()?.join("drivecraft-app.exe"));
    command.arg("--hidden");
    Some(command)
}

#[cfg(windows)]
type WinPipe = interprocess::os::windows::named_pipe::DuplexPipeStream<interprocess::os::windows::named_pipe::pipe_mode::Bytes>;

/// DriveCraft's pipe in non-blocking mode.
#[cfg(windows)]
struct WinChannel(WinPipe);

#[cfg(windows)]
impl Channel for WinChannel {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        (&self.0).write(bytes)
    }
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        std::io::Read::read(&mut &self.0, buf)
    }
}

#[cfg(windows)]
impl Drop for WinChannel {
    /// Closes the handle now. Without this the pipe library hands a stream with unread writes to
    /// a background thread that keeps it open until the other side reads them, so a DriveCraft
    /// that stopped answering would go on holding the file.
    fn drop(&mut self) {
        self.0.assume_flushed();
    }
}

/// Opens the pipe `name` for overlapped I/O, with the server allowed to identify this client but
/// not to act as it, and refuses it unless its server runs as this user. Nothing is sent before.
#[cfg(windows)]
fn open_pipe(name: &str, owner_is_me: impl Fn(u32) -> std::io::Result<bool>) -> Result<Option<WinPipe>, PipeError> {
    use std::os::windows::fs::OpenOptionsExt as _;
    /// `FILE_FLAG_OVERLAPPED`: the pipe library reads and writes overlapped.
    const OVERLAPPED: u32 = 0x4000_0000;
    /// `SECURITY_IDENTIFICATION` (std adds `SECURITY_SQOS_PRESENT`).
    const IDENTIFICATION: u32 = 0x0001_0000;
    let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).custom_flags(OVERLAPPED).security_qos_flags(IDENTIFICATION).open(name) else {
        return Ok(None);
    };
    let pipe = WinPipe::try_from(std::os::windows::io::OwnedHandle::from(file)).map_err(|_| PipeError::WrongOwner)?;
    check_server(&pipe, owner_is_me)?;
    Ok(Some(pipe))
}

/// Opens DriveCraft's pipe, starting DriveCraft (once) when it is not there, and waits up to
/// `timeout` for it. The server must run as this user before the client is handed out. The first
/// answer must come by `first_deadline`.
#[cfg(windows)]
pub fn connect_drivecraft(timeout: Duration, first_deadline: std::time::Instant) -> Result<PipeClient, PipeError> {
    let name = pipe_name(&pipe_user().ok_or(PipeError::Unavailable)?);
    let start = super::now();
    let mut started = false;
    loop {
        if let Some(pipe) = open_pipe(&name, same_user)? {
            pipe.set_nonblocking(true).map_err(|_| PipeError::NotRunning)?;
            return Ok(PipeClient::new(Box::new(WinChannel(pipe)), Some(first_deadline)));
        }
        if !started {
            started = true;
            match std::env::current_exe().ok().as_deref().and_then(drivecraft_command) {
                Some(mut command) => {
                    if let Err(error) = command.spawn() {
                        log::info!("live: DriveCraft could not be started ({})", error.kind());
                    }
                }
                None => log::info!("live: no folder to start DriveCraft from"),
            }
        }
        if start.elapsed() >= timeout {
            return Err(PipeError::NotRunning);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(not(windows))]
pub fn connect_drivecraft(_timeout: Duration, _first_deadline: std::time::Instant) -> Result<PipeClient, PipeError> {
    Err(PipeError::Unavailable)
}

/// Refuses a pipe whose server process is not this user's: `owner_is_me` answers for the server's
/// process id.
#[cfg(windows)]
fn check_server(pipe: &WinPipe, owner_is_me: impl Fn(u32) -> std::io::Result<bool>) -> Result<(), PipeError> {
    let pid = pipe.server_process_id().map_err(|_| PipeError::WrongOwner)?;
    match owner_is_me(pid) {
        Ok(true) => Ok(()),
        _ => {
            log::warn!("live: DriveCraft's pipe is served by another user's process; not used");
            Err(PipeError::WrongOwner)
        }
    }
}
/// Whether process `pid` runs as the same Windows user as this one.
#[cfg(windows)]
pub fn same_user(pid: u32) -> std::io::Result<bool> {
    use winsafe::{EqualSid, HACCESSTOKEN, HPROCESS, TokenInfo, co};
    let failed = |_| std::io::Error::other("the process's user could not be read");
    let process = HPROCESS::OpenProcess(co::PROCESS::QUERY_LIMITED_INFORMATION, false, pid).map_err(failed)?;
    let token = process.OpenProcessToken(co::TOKEN::QUERY).map_err(failed)?;
    let theirs = token.GetTokenInformation(co::TOKEN_INFORMATION_CLASS::User).map_err(failed)?;
    let current = HACCESSTOKEN::GetCurrentProcessToken();
    let ours = current.GetTokenInformation(co::TOKEN_INFORMATION_CLASS::User).map_err(failed)?;
    match (theirs, ours) {
        (TokenInfo::User(theirs), TokenInfo::User(ours)) => match (theirs.User.Sid(), ours.User.Sid()) {
            (Some(theirs), Some(ours)) => EqualSid(theirs, ours).map_err(failed),
            _ => Ok(false),
        },
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address() -> Address {
        Address::parse("https://share.example.com/lib-1/item_2").unwrap()
    }

    fn ok_answer(room: &str, base: &str, checkpoint: &str) -> String {
        json!({"ok":{"pass":"rp_test","room_url":room,"base_url":base,"checkpoint_url":checkpoint,"expires_at":"2026-12-21T10:00:00Z","can_edit":true}})
            .to_string()
    }

    #[test]
    fn addresses_name_a_server_a_library_and_an_item() {
        let a = address();
        assert_eq!((a.server.as_str(), a.library.as_str(), a.item.as_str()), ("https://share.example.com", "lib-1", "item_2"));
        assert_eq!(a.text(), "https://share.example.com/lib-1/item_2");
        for bad in [
            "share.example.com/a/b",
            "https://share.example.com/a",
            "https://share.example.com/x/a/b",
            "https://u@h/a/b",
            "ftp://h/a/b",
            "https://h/a/../b",
            "https://h/a/",
            "http://share.example.com/a/b",
            "http://localhost.example.com/a/b",
            "ws://localhost/a/b",
        ] {
            assert_eq!(Address::parse(bad), None, "{bad}");
        }
        // Plain http only on this computer.
        for local in ["http://localhost:8080/a/b", "http://127.0.0.1/a/b", "http://[::1]:3000/a/b"] {
            assert!(Address::parse(local).is_some(), "{local}");
        }
        // Scheme and host compare without case; DriveCraft is given the address as written.
        let mixed = Address::parse("HTTPS://Share.Example.COM/lib-1/item_2").unwrap();
        assert_eq!(mixed.text(), "HTTPS://Share.Example.COM/lib-1/item_2");
        let answer = serde_json::json!({"ok":{"pass":"rp_1","room_url":"wss://share.example.com/ws/docs/d1",
            "base_url":"https://SHARE.example.com/api/docs/d1/live-base","checkpoint_url":"https://share.example.com/api/docs/d1/live-checkpoint",
            "expires_at":"2026-12-22T00:00:00Z","can_edit":true}});
        assert!(parse_answer(&answer.to_string(), &mixed).is_ok());
        let upper = answer.to_string().replace("wss://share", "WSS://share");
        assert_eq!(parse_answer(&upper, &mixed).unwrap().room_url, "wss://share.example.com/ws/docs/d1", "the socket gets a lower-case scheme");
    }

    #[test]
    fn urls_on_another_origin_are_refused() {
        let a = address();
        let good = ok_answer(
            "wss://share.example.com/ws/docs/d1",
            "https://share.example.com/api/docs/d1/live-base",
            "https://share.example.com/api/docs/d1/live-checkpoint",
        );
        assert!(parse_answer(&good, &a).is_ok());
        for (room, base, checkpoint) in [
            (
                "wss://evil.example.com/ws/docs/d1",
                "https://share.example.com/api/docs/d1/live-base",
                "https://share.example.com/api/docs/d1/live-checkpoint",
            ),
            (
                "ws://share.example.com/ws/docs/d1",
                "https://share.example.com/api/docs/d1/live-base",
                "https://share.example.com/api/docs/d1/live-checkpoint",
            ),
            (
                "wss://share.example.com/ws/docs/d1",
                "https://share.example.com.evil.net/api/docs/d1/live-base",
                "https://share.example.com/api/docs/d1/live-checkpoint",
            ),
            (
                "wss://share.example.com/ws/docs/d1",
                "https://share.example.com/api/docs/d1/live-base",
                "http://share.example.com/api/docs/d1/live-checkpoint",
            ),
            (
                "wss://share.example.com:444/ws/docs/d1",
                "https://share.example.com/api/docs/d1/live-base",
                "https://share.example.com/api/docs/d1/live-checkpoint",
            ),
            (
                "wss://share.example.com@evil.net/ws/docs/d1",
                "https://share.example.com/api/docs/d1/live-base",
                "https://share.example.com/api/docs/d1/live-checkpoint",
            ),
        ] {
            assert_eq!(parse_answer(&ok_answer(room, base, checkpoint), &a).err(), Some(PassError::WrongOrigin), "{room} {base} {checkpoint}");
        }
    }

    #[test]
    fn error_answers_name_their_reason() {
        let a = address();
        let error = |reason: &str| json!({"error":{"reason":reason,"detail":"x"}}).to_string();
        assert_eq!(parse_answer(&error("not_live"), &a).err(), Some(PassError::NotLive));
        assert_eq!(parse_answer(&error("unknown_file"), &a).err(), Some(PassError::UnknownFile));
        assert_eq!(parse_answer(&error("offline"), &a).err(), Some(PassError::Offline));
        assert_eq!(parse_answer(&error("strange"), &a).err(), Some(PassError::Other));
        assert_eq!(parse_answer("not json", &a).err(), Some(PassError::Other));
    }

    #[cfg(windows)]
    #[test]
    fn pipe_server_of_another_user_is_refused() {
        use std::io::BufRead as _;
        // A pipe this process serves; the owner check is told it belongs to someone else.
        let name = format!(r"\\.\pipe\gridcraft-live-test-{}", std::process::id());
        let listener = interprocess::os::windows::named_pipe::PipeListenerOptions::new()
            .path(std::path::Path::new(&name))
            .create_duplex::<interprocess::os::windows::named_pipe::pipe_mode::Bytes>()
            .unwrap();
        // For each connection the server says it accepted it (`None`), then the first line sent on
        // it. The thread is never joined: nothing here waits on it without a limit.
        let (tell, heard) = std::sync::mpsc::channel::<Option<String>>();
        std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok(stream) = listener.accept() else { return };
                let _ = tell.send(None);
                let mut got = String::new();
                let _ = std::io::BufReader::new(stream).read_line(&mut got);
                let _ = tell.send(Some(got));
            }
        });
        let next = || heard.recv_timeout(Duration::from_secs(5)).expect("the test pipe's server answers");
        let lines = std::cell::RefCell::new(Vec::new());
        // The owner is asked while the client is still connected. Waiting there for the server's
        // accept keeps a client from leaving first: the listener would drop it unheard and wait for
        // another.
        let accepted = || {
            while let Some(line) = next() {
                lines.borrow_mut().push(line);
            }
        };
        let open = |owner: &dyn Fn(u32) -> std::io::Result<bool>| {
            for _ in 0..200 {
                match open_pipe(&name, |pid| {
                    accepted();
                    owner(pid)
                }) {
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    other => return other,
                }
            }
            panic!("the test pipe never opened");
        };
        assert_eq!(open(&|_| Ok(false)).err(), Some(PipeError::WrongOwner));
        assert_eq!(open(&|_| Err(std::io::Error::other("unreadable"))).err(), Some(PipeError::WrongOwner));
        // The real check: this process's own pipe is served by this user.
        let pipe = open(&same_user).unwrap().unwrap();
        (&pipe).write_all(b"marker\n").unwrap();
        drop(pipe);
        lines.borrow_mut().push(next().expect("the accepted connection's line"));
        assert_eq!(*lines.borrow(), ["", "", "marker\n"], "nothing is sent to a pipe before its owner is checked");
        // The System process is never this user's.
        assert!(!same_user(4).unwrap_or(false));
    }

    /// The real client over a real pipe: reads never wait, an answer written in two parts is read
    /// as one line, and a dropped client closes its end at once even with a request unread.
    #[cfg(windows)]
    #[test]
    fn real_pipe_nonblocking_reads_return_promptly_and_join_split_lines() {
        use interprocess::os::windows::named_pipe::{PipeListenerOptions, pipe_mode::Bytes};
        use std::io::{BufRead as _, Write as _};
        let name = format!(r"\\.\pipe\gridcraft-live-real-{}", std::process::id());
        let listener = PipeListenerOptions::new().path(std::path::Path::new(&name)).create_duplex::<Bytes>().unwrap();
        let (next, go) = std::sync::mpsc::channel::<()>();
        let (accepted, second_accepted) = std::sync::mpsc::channel::<()>();
        let (report, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // First connection: DriveCraft answers late, in two parts.
            let mut first = std::io::BufReader::new(listener.accept().unwrap());
            let mut request = String::new();
            first.read_line(&mut request).unwrap();
            let answer = format!("{}\n", serde_json::json!({"error":{"reason":"not_live","detail":""}}));
            let (head, tail) = answer.split_at(answer.len() / 2);
            first.get_mut().write_all(head.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            first.get_mut().write_all(tail.as_bytes()).unwrap();
            // Second connection: DriveCraft never reads the request; once the client is dropped
            // its end is closed, so writing to it fails.
            let second = listener.accept().unwrap();
            accepted.send(()).unwrap();
            go.recv().unwrap();
            std::thread::sleep(Duration::from_millis(200));
            let after_drop = (&second).write_all(b"late\n");
            report.send((request, after_drop.is_err())).unwrap();
        });
        let connect = || {
            for _ in 0..200 {
                match open_pipe(&name, same_user) {
                    Ok(Some(pipe)) => {
                        pipe.set_nonblocking(true).unwrap();
                        return WinChannel(pipe);
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(error) => panic!("{error:?}"),
                }
            }
            panic!("the test pipe never opened");
        };
        let a = Address::parse("https://share.example.com/lib-1/item-1").unwrap();

        let mut channel = connect();
        let started = super::super::now();
        assert_eq!(Channel::read(&mut channel, &mut [0_u8; 64]).unwrap(), 0);
        assert!(started.elapsed() < Duration::from_secs(1), "an empty pipe is read without waiting");
        let mut client = PipeClient::new(Box::new(channel), Some(super::super::now() + Duration::from_secs(5)));
        assert_eq!(client.room_pass(&a).err(), Some(PassError::NotLive), "the answer's two parts are read as one line");

        let mut second = connect();
        Channel::write(&mut second, request(&a).as_bytes()).unwrap();
        // A client gone before the accept would leave the server waiting for another.
        second_accepted.recv_timeout(Duration::from_secs(5)).expect("the second connection is accepted");
        drop(second);
        next.send(()).unwrap();
        let (heard, closed) = outcome.recv_timeout(Duration::from_secs(5)).expect("the test pipe's server finishes");
        assert_eq!(heard, request(&a));
        assert!(closed, "a dropped client's end closes at once, its request unread");
        drop(client);
    }

    /// A stand-in pipe: what DriveCraft has sent so far, and whether it ever answers.
    struct Scripted {
        answer: Vec<u8>,
        heard: usize,
    }

    impl Channel for Scripted {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.heard += 1;
            Ok(bytes.len())
        }
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            // A byte at a time, as a slow pipe might.
            match self.answer.first() {
                Some(&byte) if !buf.is_empty() => {
                    buf[0] = byte;
                    self.answer.remove(0);
                    Ok(1)
                }
                _ => Ok(0),
            }
        }
    }

    #[test]
    fn an_unanswered_request_breaks_the_pipe_by_its_deadline() {
        let a = Address::parse("https://share.example.com/lib-1/item-1").unwrap();
        let silent = Scripted { answer: Vec::new(), heard: 0 };
        let mut client = PipeClient::new(Box::new(silent), Some(super::super::now() + Duration::from_millis(100)));
        let asked = super::super::now();
        assert_eq!(client.room_pass(&a).err(), Some(PassError::Pipe));
        assert!(asked.elapsed() < Duration::from_secs(5), "the wait ends at the deadline");
        assert_eq!(client.room_pass(&a).err(), Some(PassError::Pipe), "a pipe that missed its deadline is not used again");

        let answer = format!("{}\n", serde_json::json!({"error":{"reason":"not_live","detail":""}}));
        let slow = Scripted { answer: answer.into_bytes(), heard: 0 };
        let mut client = PipeClient::new(Box::new(slow), Some(super::super::now() + Duration::from_secs(5)));
        assert_eq!(client.room_pass(&a).err(), Some(PassError::NotLive), "an answer in pieces is read whole");
    }
}
