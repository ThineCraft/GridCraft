//! The live strip: one line at the bottom of the window saying how the file is edited.

use super::pipe::PassError;
use super::socket::End;

/// The window shows the local copy, read-only, until it joins or gives up.
pub const JOINING: &str = "Joining live editing…";
pub const LIVE: &str = "Live in ShareCraft";
pub const LIVE_VIEW_ONLY: &str = "Live in ShareCraft — view only";
pub const NOT_LIVE: &str = "Not live: this file is edited one person at a time.";
pub const RETRYING: &str = "Not connected — trying again.";
pub const RETRY: &str = "Retry";
pub const WRONG_VERSION: &str = "This GridCraft can't join live editing on this server. Install the newer ThineCraft desktop.";
pub const SAVED: &str = "Saved to ShareCraft";
pub const NOT_SIGNED_IN: &str = "Not live: DriveCraft is not signed in to ShareCraft.";
pub const UNREACHABLE: &str = "Not live: ShareCraft could not be reached.";
pub const SYNC_OFF: &str = "Not live: desktop sync is off for this site.";
pub const UNKNOWN_FILE: &str = "Not live: DriveCraft does not sync this file.";
pub const KEPT_FAILING: &str = "Not live: the connection to ShareCraft kept failing.";
pub const WENT_WRONG: &str = "Not live: something went wrong.";

/// Why the file is not live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The file is edited one person at a time.
    NotLive,
    NotSignedIn,
    Unreachable,
    SyncOff,
    UnknownFile,
    KeptFailing,
    Other,
}

impl Why {
    fn text(self) -> &'static str {
        match self {
            Self::NotLive => NOT_LIVE,
            Self::NotSignedIn => NOT_SIGNED_IN,
            Self::Unreachable => UNREACHABLE,
            Self::SyncOff => SYNC_OFF,
            Self::UnknownFile => UNKNOWN_FILE,
            Self::KeptFailing => KEPT_FAILING,
            Self::Other => WENT_WRONG,
        }
    }
}

/// How the file is edited now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveState {
    Joining,
    Live { view_only: bool },
    NotLive(Why),
    Retrying,
    WrongVersion,
}

impl LiveState {
    /// The state once the room's thread stopped trying.
    pub fn ended(end: End) -> Self {
        Self::NotLive(match end {
            End::WrongVersion => return Self::WrongVersion,
            End::NoPass(PassError::NotLive) => Why::NotLive,
            End::NoPass(PassError::NotSignedIn) => Why::NotSignedIn,
            End::NoPass(PassError::Offline) => Why::Unreachable,
            End::NoPass(PassError::UnknownFile) => Why::UnknownFile,
            End::SyncOff => Why::SyncOff,
            End::Repeated => Why::KeptFailing,
            End::NoPass(PassError::Other | PassError::WrongOrigin | PassError::Pipe) | End::NoPipe(_) | End::CannotOpen | End::Removed => Why::Other,
        })
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Joining => JOINING,
            Self::Live { view_only: false } => LIVE,
            Self::Live { view_only: true } => LIVE_VIEW_ONLY,
            Self::NotLive(why) => why.text(),
            Self::Retrying => RETRYING,
            Self::WrongVersion => WRONG_VERSION,
        }
    }
}

/// What the strip shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StripView {
    pub text: &'static str,
    /// "Saved to ShareCraft" beside it.
    pub saved: bool,
    /// The Retry button.
    pub retry: bool,
}

/// Draws the strip at the bottom of `ui`; true when Retry was pressed.
pub fn show(ui: &mut egui::Ui, view: &StripView) -> bool {
    let mut retry = false;
    egui::Panel::bottom("live_strip").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(view.text);
            if view.saved {
                ui.separator();
                ui.label(SAVED);
            }
            if view.retry && ui.button(RETRY).clicked() {
                retry = true;
            }
        });
    });
    retry
}
