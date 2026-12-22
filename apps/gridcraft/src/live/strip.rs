//! The live strip: one line at the bottom of the window saying how the file is edited.

/// The window shows the local copy, read-only, until it joins or gives up.
pub const JOINING: &str = "Joining live editing…";
pub const LIVE: &str = "Live in ShareCraft";
pub const LIVE_VIEW_ONLY: &str = "Live in ShareCraft — view only";
pub const NOT_LIVE: &str = "Not live: this file is edited one person at a time.";
pub const RETRYING: &str = "Not connected — trying again.";
pub const RETRY: &str = "Retry";
pub const WRONG_VERSION: &str = "This GridCraft can't join live editing on this server. Install the newer ThineCraft desktop.";
pub const SAVED: &str = "Saved to ShareCraft";

/// How the file is edited now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveState {
    Joining,
    Live { view_only: bool },
    NotLive,
    Retrying,
    WrongVersion,
}

impl LiveState {
    pub fn text(self) -> &'static str {
        match self {
            Self::Joining => JOINING,
            Self::Live { view_only: false } => LIVE,
            Self::Live { view_only: true } => LIVE_VIEW_ONLY,
            Self::NotLive => NOT_LIVE,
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
