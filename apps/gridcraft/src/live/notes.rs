//! The live seat's crash notes on disk, in `live-notes/` under the app's data folder: the browser
//! keeps them in the frame's session storage, which a desktop window does not have. A note names
//! the position the editor was applying, so a GridCraft killed or put to sleep mid-entry starts
//! the next session knowing where it stopped. One small file per key; the key's characters are
//! letters, digits, `-`, `_` and `:` (the seat's prefix and a document id), and anything else
//! is refused rather than turned into a path.

use std::path::PathBuf;

use gridcraft_live_seat::CrashNotes;

/// The longest note read back.
const MAX_NOTE_BYTES: u64 = 4096;

pub struct FileNotes {
    dir: PathBuf,
}

impl FileNotes {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The notes folder under the app's data folder.
    pub fn in_data_folder(data: PathBuf) -> Self {
        Self::new(data.join("live-notes"))
    }

    fn path(&self, key: &str) -> Option<PathBuf> {
        let ok = !key.is_empty() && key.len() <= 200 && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'));
        ok.then(|| self.dir.join(format!("{}.note", key.replace(':', "."))))
    }
}

impl CrashNotes for FileNotes {
    fn read(&self, key: &str) -> Option<String> {
        use std::io::Read as _;
        let file = std::fs::File::open(self.path(key)?).ok()?;
        let mut text = String::new();
        file.take(MAX_NOTE_BYTES).read_to_string(&mut text).ok()?;
        Some(text)
    }

    fn write(&self, key: &str, value: &str) {
        let Some(path) = self.path(key) else {
            log::warn!("live: a crash note with an unusable key was not stored");
            return;
        };
        let written = std::fs::create_dir_all(&self.dir).and_then(|()| {
            // Written beside and moved into place, so a crash mid-write leaves the old note.
            let temporary = path.with_extension("tmp");
            std::fs::write(&temporary, value.as_bytes())?;
            std::fs::rename(&temporary, &path)
        });
        if written.is_err() {
            log::warn!("live: the crash note could not be stored");
        }
    }

    fn remove(&self, key: &str) {
        let Some(path) = self.path(key) else { return };
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => log::warn!("live: the crash note could not be cleared"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_outlives_its_writer_and_is_cleared() {
        let dir = std::env::temp_dir().join(format!("gridcraft-live-notes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = "gridcraft-live-applying:doc-1";
        FileNotes::in_data_folder(dir.clone()).write(key, "17");
        // A new process reads it back.
        let again = FileNotes::in_data_folder(dir.clone());
        assert_eq!(again.read(key).as_deref(), Some("17"));
        again.remove(key);
        assert_eq!(again.read(key), None);
        again.write("../escape", "1");
        assert!(!dir.join("escape.note").exists() && !dir.join("live-notes").join("..").join("escape.note").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
