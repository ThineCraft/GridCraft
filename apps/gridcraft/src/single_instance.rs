//! One GridCraft per Windows sign-in or Linux/BSD display, in the ThineCraft bundle build: a launch
//! that only names files hands them to the GridCraft that is already running, where they open
//! like File > Open, and exits.
//!
//! Ported from PdfCraft's `single_instance.rs` (same protocol and election), less its Combine
//! option and PDF open parameters. The first GridCraft listens on a Unix domain socket. On
//! Windows (10 1803 and later) it is in `%LOCALAPPDATA%\GridCraft` and is named after the
//! Windows session (`instance-s1.sock` for session 1), so two sign-ins of the same user never
//! open files in each other's windows. On Linux and the BSDs it is in `$XDG_RUNTIME_DIR/gridcraft`
//! and is named after the display. Either way it lives in a folder only the user can reach. The
//! exchange is one line each way: a JSON request naming absolute paths, and `ok`.
//!
//! Every failure falls back to the old behaviour: a launch that can't hand its files over within
//! a few seconds opens its own window. `--new-window`, any other option, or no files at all also
//! starts a window of its own. macOS keeps its current behaviour (Finder opens reach the running
//! app through Apple events), so this module is not built there.
//!
//! On Windows the socket comes from `uds_windows`, already in the lockfile through zbus: `std` has
//! no Unix sockets on Windows, and calling Winsock directly would need `unsafe`, which the
//! workspace forbids.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

#[cfg(all(unix, not(target_os = "macos")))]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use uds_windows::{UnixListener, UnixStream};

use craft_host::Wake;
use craft_platform::open::{FileIntake, IntakeSender};

/// Longest request read: one line of JSON, far longer than any real list of paths.
const MAX_REQUEST: u64 = 1 << 20;

/// How long either side waits for the other before giving up.
const TIMEOUT: Duration = Duration::from_secs(5);

/// What this launch should do.
pub enum Claim {
    /// The running GridCraft took the files: exit without a window.
    HandedOff,
    /// This is the first GridCraft: open a window and accept later launches' files.
    Primary(Server),
    /// Open a window of its own and accept nothing.
    Alone,
}

/// The first GridCraft's end of the socket. A background thread accepts launches until the
/// process exits and queues their files on an intake; the UI takes the intake through
/// [`Server::connect`]. The intake exists before the window does, so files that a launch hands
/// over at once are kept until the UI takes them.
pub struct Server {
    /// Feeds `intake`; the socket thread keeps a clone.
    sender: IntakeSender,
    /// The window's context, set by [`Server::connect`]; a batch that arrives earlier wakes nothing.
    ctx: Arc<OnceLock<egui::Context>>,
    /// Handed out once by [`Server::connect`].
    intake: Mutex<Option<FileIntake>>,
}

impl Server {
    fn new() -> Self {
        let ctx: Arc<OnceLock<egui::Context>> = Arc::default();
        let woken = Arc::clone(&ctx);
        let wake = Wake::new(move || {
            if let Some(ctx) = woken.get() {
                ctx.request_repaint();
            }
        });
        let (intake, sender) = FileIntake::new(wake);
        Self { sender, ctx, intake: Mutex::new(Some(intake)) }
    }

    /// The intake the UI drains every frame. Files that arrived before the window existed are in
    /// the first batch, and later batches wake `ctx`. The first call hands out the server's own
    /// intake; a second call gets an empty one that nothing feeds, since the files go to the first.
    pub fn connect(&self, ctx: &egui::Context) -> FileIntake {
        // A second `connect` keeps the context of the first, which is the one the window runs on.
        let _ = self.ctx.set(ctx.clone());
        let taken = self.intake.lock().unwrap_or_else(PoisonError::into_inner).take();
        taken.unwrap_or_else(|| FileIntake::new(Wake::none()).0)
    }
}

/// Queue files from another launch on `sender`, which wakes the UI. Several launches arriving
/// apart are several batches, in the order they arrived.
fn deliver(sender: &IntakeSender, paths: Vec<String>) {
    // `open` makes each path absolute and sorts the batch.
    sender.open(paths.into_iter().map(std::path::PathBuf::from).collect());
}

/// The request a launch sends: `{"open":[…]}` and a newline.
pub fn request(paths: &[String]) -> String {
    let mut line = serde_json::json!({ "open": paths }).to_string();
    line.push('\n');
    line
}

/// The paths a request names, or `None` when it isn't a request: anything but one JSON object
/// whose `open` is a non-empty list of non-empty strings.
pub fn parse_request(line: &str) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).ok()?;
    let open = value.get("open")?.as_array()?;
    let paths = open.iter().map(|p| p.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect::<Option<Vec<String>>>()?;
    (!paths.is_empty()).then_some(paths)
}

/// File arguments made absolute against this launch's working folder, which the running app
/// doesn't share. A path that can't be made absolute is sent as it is.
pub fn absolute(paths: &[String]) -> Vec<String> {
    paths.iter().map(|p| std::path::absolute(p).map_or_else(|_| p.clone(), |a| a.to_string_lossy().into_owned())).collect()
}

/// Decide what this launch does. `files` are absolute ([`absolute`]); `may_hand_off` is false
/// when the launch asked for anything besides opening files, so it gets its own window.
pub fn claim(files: &[String], may_hand_off: bool, profile_root: Option<&std::path::Path>) -> Claim {
    match socket_path(profile_root) {
        Some(path) => claim_at(&path, files, may_hand_off),
        None => Claim::Alone,
    }
}

/// [`claim`] for a file opened live from ShareCraft (`--sharecraft`): it has a window of its own,
/// on a socket of its own named after the ShareCraft address, and a second open of the same file
/// is handed to that window, which comes forward without opening a copy or a second live seat.
/// Ordinary launches never reach a live window, and a live launch never hands its file to an
/// ordinary one.
pub fn claim_live(address: &str, files: &[String], profile_root: Option<&std::path::Path>) -> Claim {
    match socket_path(profile_root) {
        Some(path) => claim_at(&live_socket(&path, address), files, true),
        None => Claim::Alone,
    }
}

/// The live window's socket for `address`, beside the ordinary one: the ordinary name with the
/// address's FNV-1a hash added (the address is a URL, never a file name).
fn live_socket(path: &std::path::Path, address: &str) -> std::path::PathBuf {
    let hash = address.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3));
    let stem = path.file_stem().map_or_else(|| "instance".into(), |s| s.to_string_lossy().into_owned());
    path.with_file_name(format!("{stem}-live-{hash:016x}.sock"))
}

/// The files a handed-off launch opens here: none in a live window (its socket is its own
/// file's, so the launch was a second open of that file, and the window only comes forward).
pub fn handed_off_opens(live: bool, paths: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    if live { Vec::new() } else { paths }
}

/// The socket in `%LOCALAPPDATA%\GridCraft` (beside the settings' sibling folders), or inside the
/// nightly profile's `single-instance` folder when running isolated; none when `%LOCALAPPDATA%`
/// is unset.
#[cfg(windows)]
fn socket_path(profile_root: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let name = socket_name(session_id(), std::env::var("SESSIONNAME").ok().as_deref());
    if let Some(root) = profile_root {
        return Some(root.join("single-instance").join(name));
    }
    // %LOCALAPPDATA% is private to the user's sign-in, so other accounts can't receive this
    // user's file paths or send it files to open.
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|d| std::path::PathBuf::from(d).join("GridCraft").join(name))
}

/// The socket in `$XDG_RUNTIME_DIR/gridcraft`, or inside the nightly profile's `single-instance`
/// folder when running isolated; none when `$XDG_RUNTIME_DIR` is unset.
#[cfg(all(unix, not(target_os = "macos")))]
fn socket_path(profile_root: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let name = display_socket_name(var("WAYLAND_DISPLAY").or_else(|| var("DISPLAY")).as_deref());
    if let Some(root) = profile_root {
        return Some(root.join("single-instance").join(name));
    }
    // The XDG base directory spec makes it the user's own (mode 0700), so the folder inside it is
    // out of other accounts' reach whatever the umask.
    var("XDG_RUNTIME_DIR").map(|d| std::path::PathBuf::from(d).join("gridcraft").join(name))
}

/// The socket's file name for a display (`WAYLAND_DISPLAY`, else `DISPLAY`): a launch opens its
/// files on the display it was started on, never in a window on another seat. Letters, digits,
/// `-`, `_` and `.` are kept, and of those the last 32.
#[cfg(all(unix, not(target_os = "macos")))]
fn display_socket_name(display: Option<&str>) -> String {
    let kept: Vec<char> = display.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect();
    let display: String = kept.get(kept.len().saturating_sub(32)..).unwrap_or_default().iter().collect();
    if display.is_empty() { "instance.sock".to_string() } else { format!("instance-{display}.sock") }
}

/// The Windows session this process runs in, from its access token: the console, each Remote
/// Desktop sign-in and session 0 (services) each have their own. `None` if Windows won't say.
#[cfg(windows)]
fn session_id() -> Option<u32> {
    use winsafe::{HACCESSTOKEN, TokenInfo, co::TOKEN_INFORMATION_CLASS};
    match HACCESSTOKEN::GetCurrentProcessToken().GetTokenInformation(TOKEN_INFORMATION_CLASS::SessionId) {
        Ok(TokenInfo::SessionId(id)) => Some(*id),
        _ => None,
    }
}

/// The socket's file name for a Windows session: the token's session id (`session`), so a launch
/// from Task Scheduler or a remote shell still finds the window of the session it runs in and
/// never one in another session. Only if the id can't be read does `SESSIONNAME` name it, letters,
/// digits and `-` kept.
#[cfg(windows)]
fn socket_name(session: Option<u32>, session_name: Option<&str>) -> String {
    if let Some(id) = session {
        return format!("instance-s{id}.sock");
    }
    let name: String = session_name.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(32).collect();
    if name.is_empty() { "instance.sock".to_string() } else { format!("instance-{name}.sock") }
}

/// Held while a launch finds out whether it is the first, so launches that start together (several
/// files selected in Explorer and opened at once) take turns: the first one is listening before
/// the next one looks. The lock is on a file beside the socket, which is never deleted; the system
/// releases it when the process ends, however it ends. Best effort: without the lock the launch
/// goes on as before.
fn election(socket: &std::path::Path) -> Option<std::fs::File> {
    if let Some(dir) = socket.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(socket.with_extension("lock")).ok()?;
    // Polled every 10 ms for as long as a request may take (counted, not timed: no clock here).
    let mut polls_left = TIMEOUT.as_millis() / 10;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if polls_left > 0 => {
                polls_left -= 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                log::info!("single instance: no election lock ({e})");
                return None;
            }
        }
    }
}

/// [`claim`] with the socket at `path`.
fn claim_at(path: &std::path::Path, files: &[String], may_hand_off: bool) -> Claim {
    // Released when this function returns: by then this launch listens, or has handed over.
    let _election = election(path);
    // Two launches can start together: the one that loses the race to bind hands over to the
    // one that won. A third round is for a socket that vanishes in between.
    for _ in 0..3 {
        match UnixStream::connect(path) {
            Ok(stream) => {
                if !may_hand_off {
                    return Claim::Alone;
                }
                return match hand_off(&stream, files) {
                    Ok(()) => Claim::HandedOff,
                    Err(e) => {
                        log::warn!("couldn't hand the files to the running GridCraft ({e}); opening a new window");
                        Claim::Alone
                    }
                };
            }
            // Nobody is listening: no socket yet, or one left by a GridCraft that didn't exit
            // cleanly (connecting to it is refused). Clear it and become the first. Removed
            // without asking `path.exists()` first: on Windows that follows the socket's reparse
            // point, which can fail, and a leftover socket would then block every later start.
            Err(_) => match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                // Another launch has bound the socket and is about to listen: try it again.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(e) => {
                    log::info!("single instance off: can't clear {} ({e})", path.display());
                    return Claim::Alone;
                }
            },
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match UnixListener::bind(path) {
            Ok(listener) => return serve(listener),
            // Another launch bound it first: hand over to that one on the next round.
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            // Older Windows, a path too long for a socket address, a file system without socket
            // support: this launch works as before.
            Err(e) => {
                log::info!("single instance off: can't listen at {} ({e})", path.display());
                return Claim::Alone;
            }
        }
    }
    Claim::Alone
}

/// Send `files` over `stream` and wait for the running app's `ok`.
fn hand_off(stream: &UnixStream, files: &[String]) -> std::io::Result<()> {
    use std::io::{BufRead, Read, Write};
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut writer = stream;
    writer.write_all(request(files).as_bytes())?;
    let mut reply = String::new();
    std::io::BufReader::new(stream.take(16)).read_line(&mut reply)?;
    if reply == "ok\n" { Ok(()) } else { Err(std::io::Error::other("the running GridCraft didn't confirm")) }
}

/// Accept launches on a background thread for as long as the process runs.
fn serve(listener: UnixListener) -> Claim {
    let server = Server::new();
    let sender = server.sender.clone();
    let started = std::thread::Builder::new().name("single-instance".into()).spawn(move || {
        for stream in listener.incoming() {
            let result = stream.and_then(|s| receive(&s, &sender));
            if let Err(e) = result {
                log::warn!("single instance: a launch's request failed ({e})");
                // Don't spin if accepting keeps failing.
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
    match started {
        Ok(_) => Claim::Primary(server),
        Err(e) => {
            log::warn!("single instance off: no listener thread ({e})");
            Claim::Alone
        }
    }
}

/// Read one launch's request, queue its files and confirm.
fn receive(stream: &UnixStream, sender: &IntakeSender) -> std::io::Result<()> {
    use std::io::{BufRead, Read, Write};
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut line = String::new();
    std::io::BufReader::new(stream.take(MAX_REQUEST)).read_line(&mut line)?;
    // A launch that wanted its own window only checked that this one is running.
    if line.is_empty() {
        return Ok(());
    }
    let paths = parse_request(&line).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "not an open request"))?;
    deliver(sender, paths);
    let mut writer = stream;
    writer.write_all(b"ok\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_platform::open::Intake;

    #[test]
    fn a_request_names_the_paths_and_round_trips() {
        let paths = vec![r"C:\Users\me\Documents\Budget.xlsx".to_string(), r"D:\Data\Sales „Q1“ 1.csv".to_string(), "-odd.name".to_string()];
        let line = request(&paths);
        assert!(line.ends_with('\n') && !line.trim_end().contains('\n'), "one line");
        assert_eq!(parse_request(&line), Some(paths));
    }

    #[test]
    fn anything_but_a_list_of_paths_is_refused() {
        for line in ["", "ok\n", "{}", r#"{"open":[]}"#, r#"{"open":[""]}"#, r#"{"open":["a.xlsx",3]}"#, r#"{"open":"a.xlsx"}"#, "[\"a.xlsx\"]"] {
            assert_eq!(parse_request(line), None, "{line:?}");
        }
    }

    #[test]
    fn relative_paths_are_made_absolute_against_this_launch() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(absolute(&["Budget.xlsx".to_string()]), vec![cwd.join("Budget.xlsx").to_string_lossy().into_owned()]);
        // A name that reads like an option is still a file name once it is absolute.
        assert_eq!(absolute(&["-odd.name".to_string()]), vec![cwd.join("-odd.name").to_string_lossy().into_owned()]);
        let already = cwd.join("x.xlsx").to_string_lossy().into_owned();
        assert_eq!(absolute(std::slice::from_ref(&already)), vec![already]);
    }

    #[cfg(windows)]
    #[test]
    fn each_windows_session_gets_its_own_socket_name() {
        assert_eq!(socket_name(Some(1), None), socket_name(Some(1), Some("Console")));
        assert_ne!(socket_name(Some(2), None), socket_name(Some(1), Some("Console")));
        assert_eq!(socket_name(None, Some("RDP-Tcp#3")), "instance-RDP-Tcp3.sock");
        assert_eq!(socket_name(None, Some(r"..\x/y:z")), "instance-xyz.sock", "never a path");
        assert_eq!(socket_name(None, None), "instance.sock");
    }

    #[cfg(windows)]
    #[test]
    fn this_process_has_a_session_id_and_its_socket_is_in_gridcraft_local_data() {
        let id = session_id();
        assert!(id.is_some(), "the access token names the session");
        let path = socket_path(None);
        assert!(path.is_none_or(|p| p.parent().is_some_and(|d| d.ends_with("GridCraft"))
            && p.file_name().is_some_and(|f| f.to_string_lossy().ends_with(&socket_name(id, None)))));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn each_display_gets_its_own_socket_name() {
        assert_eq!(display_socket_name(Some("wayland-0")), "instance-wayland-0.sock");
        assert_ne!(display_socket_name(Some("wayland-0")), display_socket_name(Some("wayland-1")));
        assert_eq!(display_socket_name(Some("../../x/y")), "instance-....xy.sock", "never a path");
        assert_eq!(display_socket_name(None), "instance.sock");
    }

    fn socket(test: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gridcraft-instance-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("instance.sock")
    }

    #[test]
    fn a_files_only_launch_hands_its_files_to_the_first() {
        let path = socket("hand-off");
        let Claim::Primary(first) = claim_at(&path, &[], true) else { panic!("the first launch listens") };
        let intake = first.connect(&egui::Context::default());
        // Absolute on every platform, so the intake keeps the path as it was sent.
        let file = |name: &str| std::env::temp_dir().join(name);
        let text = |name: &str| file(name).to_string_lossy().into_owned();
        // The reply `ok` is sent after the batch is queued, so it is there once the launch returns.
        assert!(matches!(claim_at(&path, &[text("a.xlsx"), text("-odd.name")], true), Claim::HandedOff));
        assert_eq!(intake.take(), vec![Intake::Open(vec![file("-odd.name"), file("a.xlsx")])], "the same list, in the intake's order");
        // A launch with options (or no files) keeps its own window and doesn't take over the socket.
        assert!(matches!(claim_at(&path, &[text("b.xlsx")], false), Claim::Alone));
        assert!(intake.take().is_empty());
    }

    #[test]
    fn second_open_of_a_live_file_focuses_existing_window() {
        let ordinary = socket("live");
        let address = "https://share.example.com/lib-1/item-2";
        let file = std::env::temp_dir().join("live.xlsx").to_string_lossy().into_owned();
        let live = live_socket(&ordinary, address);
        assert_ne!(live, ordinary, "a live window is never an ordinary launch's");
        assert_ne!(live, live_socket(&ordinary, "https://share.example.com/lib-1/item-3"), "each live file has its own window");
        let Claim::Primary(first) = claim_at(&live, std::slice::from_ref(&file), true) else { panic!("the first live launch listens") };
        let intake = first.connect(&egui::Context::default());
        // DriveCraft launches the same file again: it goes to the live window.
        assert!(matches!(claim_at(&live, std::slice::from_ref(&file), true), Claim::HandedOff));
        let handed: Vec<_> = intake.take();
        assert_eq!(handed.len(), 1, "the second open reached the live window");
        for request in handed {
            if let Intake::Open(paths) = request {
                assert!(handed_off_opens(true, paths.clone()).is_empty(), "the live window comes forward without opening a copy");
                assert_eq!(handed_off_opens(false, paths.clone()), paths, "an ordinary window opens what it is handed");
            }
        }
    }

    #[test]
    fn launches_started_together_share_one_window() {
        // Several files selected in Explorer and opened at once: one process per file.
        let path = socket("together");
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let launches: Vec<_> = (0..8)
            .map(|i| {
                let (path, barrier) = (path.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    claim_at(&path, &[std::env::temp_dir().join(format!("{i}.xlsx")).to_string_lossy().into_owned()], true)
                })
            })
            .collect();
        // The first launch's listener lives until every other launch has handed over.
        let claims: Vec<Claim> = launches.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(claims.iter().filter(|c| matches!(c, Claim::Primary(_))).count(), 1, "one window");
        assert_eq!(claims.iter().filter(|c| matches!(c, Claim::HandedOff)).count(), 7, "the rest hand over");
    }

    #[test]
    fn a_socket_left_by_a_crashed_instance_is_replaced() {
        let path = socket("stale");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Bind and drop: the file stays, nobody listens.
        drop(UnixListener::bind(&path));
        // `symlink_metadata`, not `exists`, which follows the socket's reparse point and can fail.
        assert!(std::fs::symlink_metadata(&path).is_ok(), "the socket file stays behind");
        assert!(matches!(claim_at(&path, &[std::env::temp_dir().join("a.xlsx").to_string_lossy().into_owned()], true), Claim::Primary(_)));
    }

    #[test]
    fn a_listener_that_never_answers_is_given_up_on_within_the_timeout() {
        let path = socket("silent");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        // Accepts and says nothing, as a hung GridCraft would.
        let holder = std::thread::spawn(move || {
            let held = listener.accept().map(|(s, _)| s);
            std::thread::sleep(TIMEOUT + Duration::from_secs(2));
            drop(held);
        });
        let claim = claim_at(&path, &[std::env::temp_dir().join("a.xlsx").to_string_lossy().into_owned()], true);
        // Returns after the read timeout instead of waiting for the silent listener for ever.
        assert!(matches!(claim, Claim::Alone), "falls back to a window of its own");
        drop(holder);
    }

    #[test]
    fn nightly_profile_root_isolates_the_single_instance_socket() {
        let root = std::env::temp_dir().join(format!("gridcraft-si-nightly-{}", std::process::id()));
        let path = socket_path(Some(&root)).unwrap();
        assert_eq!(path.parent(), Some(root.join("single-instance").as_path()));
    }
}
