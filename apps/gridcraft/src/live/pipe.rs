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
use std::io::{BufRead, Write};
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
    /// `https://host[:port]` (or `http://` for a local server).
    pub server: String,
    pub library: String,
    pub item: String,
}

impl Address {
    /// The address in a launch's `--sharecraft`, or `None` for anything else.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.rsplitn(3, '/');
        let item = parts.next()?;
        let library = parts.next()?;
        let server = parts.next()?;
        let id = |id: &str| !id.is_empty() && id.len() <= MAX_ID_CHARS && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !id(item) || !id(library) || origin_of(server).as_deref() != Some(server) {
            return None;
        }
        Some(Self { server: server.to_string(), library: library.to_string(), item: item.to_string() })
    }

    /// The address as DriveCraft takes it.
    pub fn text(&self) -> String {
        format!("{}/{}/{}", self.server, self.library, self.item)
    }

    /// The origin the room's socket must be on: `wss://` for `https://`, `ws://` for `http://`.
    fn socket_origin(&self) -> Option<String> {
        if let Some(rest) = self.server.strip_prefix("https://") {
            Some(format!("wss://{rest}"))
        } else {
            self.server.strip_prefix("http://").map(|rest| format!("ws://{rest}"))
        }
    }
}

/// The origin of `url` (`scheme://host[:port]`, lower-case scheme and host as written), when it is
/// an `http`, `https`, `ws` or `wss` URL whose authority has no user part. `None` otherwise.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https" | "ws" | "wss") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_ok = !authority.is_empty()
        && authority.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
        && !authority.starts_with(':');
    host_ok.then(|| format!("{scheme}://{authority}"))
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
    if !on_origin(&room_url, &socket_origin) || !on_origin(&base_url, &address.server) || !on_origin(&checkpoint_url, &address.server) {
        return Err(PassError::WrongOrigin);
    }
    let pass = RoomPass { pass: Secret(pass), room_url, base_url, checkpoint_url, can_edit };
    pass.document().ok_or(PassError::Other)?;
    Ok(pass)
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

/// The open pipe to DriveCraft.
pub struct PipeClient {
    reader: std::io::BufReader<std::fs::File>,
    writer: std::fs::File,
}

impl PassSource for PipeClient {
    fn room_pass(&mut self, address: &Address) -> Result<RoomPass, PassError> {
        self.writer.write_all(request(address).as_bytes()).map_err(|_| PassError::Pipe)?;
        self.writer.flush().map_err(|_| PassError::Pipe)?;
        let mut line = String::new();
        let read = std::io::Read::take(&mut self.reader, MAX_ANSWER_BYTES).read_line(&mut line).map_err(|_| PassError::Pipe)?;
        if read == 0 || !line.ends_with('\n') {
            return Err(PassError::Pipe);
        }
        parse_answer(&line, address)
    }
}

/// The pipe's name for this Windows user.
pub fn pipe_name(user: &str) -> String {
    format!(r"\\.\pipe\io.thinecraft.drivecraft.{user}")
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

/// Opens DriveCraft's pipe, starting DriveCraft (once) when it is not there, and waits up to
/// `timeout` for it. The server must run as this user before the client is handed out.
#[cfg(windows)]
pub fn connect_drivecraft(timeout: Duration) -> Result<PipeClient, PipeError> {
    let user = winsafe::GetUserName().map_err(|_| PipeError::Unavailable)?;
    let name = pipe_name(&user);
    let start = super::now();
    let mut started = false;
    loop {
        match std::fs::OpenOptions::new().read(true).write(true).open(&name) {
            Ok(file) => {
                check_server(&file, same_user)?;
                let writer = file.try_clone().map_err(|_| PipeError::NotRunning)?;
                return Ok(PipeClient { reader: std::io::BufReader::new(file), writer });
            }
            Err(error) => {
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
                } else {
                    log::debug!("live: DriveCraft's pipe is not there yet ({})", error.kind());
                }
            }
        }
        if start.elapsed() >= timeout {
            return Err(PipeError::NotRunning);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(not(windows))]
pub fn connect_drivecraft(_timeout: Duration) -> Result<PipeClient, PipeError> {
    Err(PipeError::Unavailable)
}

/// Refuses a pipe whose server process is not this user's: `owner_is_me` answers for the server's
/// process id.
#[cfg(windows)]
pub fn check_server(file: &std::fs::File, owner_is_me: impl Fn(u32) -> std::io::Result<bool>) -> Result<(), PipeError> {
    let handle = std::os::windows::io::OwnedHandle::from(file.try_clone().map_err(|_| PipeError::WrongOwner)?);
    let pipe = interprocess::os::windows::named_pipe::PipeStream::<
        interprocess::os::windows::named_pipe::pipe_mode::Bytes,
        interprocess::os::windows::named_pipe::pipe_mode::Bytes,
    >::try_from(handle)
    .map_err(|_| PipeError::WrongOwner)?;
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
        ] {
            assert_eq!(Address::parse(bad), None, "{bad}");
        }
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
        use std::io::{BufRead as _, Write as _};

        // A pipe this process serves; the owner check is told it belongs to someone else.
        let name = format!(r"\\.\pipe\gridcraft-live-test-{}", std::process::id());
        let listener = interprocess::os::windows::named_pipe::PipeListenerOptions::new()
            .path(std::path::Path::new(&name))
            .create_duplex::<interprocess::os::windows::named_pipe::pipe_mode::Bytes>()
            .unwrap();
        let server = std::thread::spawn(move || {
            // The first line it hears; the test writes a marker after the checks.
            let mut got = String::new();
            let _ = std::io::BufReader::new(listener.accept().unwrap()).read_line(&mut got);
            got
        });
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&name).unwrap();
        assert_eq!(check_server(&file, |_| Ok(false)), Err(PipeError::WrongOwner));
        assert_eq!(check_server(&file, |_| Err(std::io::Error::other("unreadable"))), Err(PipeError::WrongOwner));
        // The real check: this process's own pipe is served by this user.
        assert_eq!(check_server(&file, same_user), Ok(()));
        (&file).write_all(b"marker\n").unwrap();
        assert_eq!(server.join().unwrap(), "marker\n", "nothing is sent to a pipe before its owner is checked");
        // The System process is never this user's.
        assert!(!same_user(4).unwrap_or(false));
    }
}
