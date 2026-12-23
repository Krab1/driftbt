//! Turns raw engine/OS error text into one plain sentence the UI can show (UI_SPEC copy rules:
//! say what happened and what to do; never surface raw error strings).

/// `None` input stays `None`. Unknown errors get a generic sentence; the raw text is the caller's to log.
pub fn plain_error(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let l = raw.to_lowercase();
    // Match whole codes: "(os error 3)" must not match "(os error 32)".
    let code = |n: u32| l.contains(&format!("(os error {n})"));
    let msg = if code(112) || l.contains("no space left") || l.contains("not enough space") || l.contains("disk full") {
        "The download drive is full. Free up space, then resume."
    } else if code(5) || l.contains("access is denied") || l.contains("permission denied") {
        "Drift can't write to the download folder. Choose another folder or check its permissions."
    } else if code(32) || l.contains("being used by another process") {
        "Another program is using the file. Close it, then resume."
    } else if code(3) || code(2) || l.contains("cannot find the path") || l.contains("no such file") {
        "The download folder can't be found. Reconnect the drive or choose another folder."
    } else if code(206) || l.contains("path too long") || l.contains("filename too long") {
        "A file path in this torrent is too long for Windows. Choose a shorter download folder."
    } else if raw.contains(crate::engine::ASTRAY) {
        "This torrent was saved outside your download folder, so Drift holds it. Use Move files to choose a folder for it, or remove it."
    } else {
        "Something went wrong with this torrent. Try resuming it."
    };
    Some(msg.to_string())
}

/// What every front end (desktop IPC, HTTP) shows when a call fails: already plain language.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ApiError {
    pub code: &'static str,
    pub message: String,
    /// The technical text behind the message, for a "More details" button. Never needed to use the app.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ApiError {
    pub fn new(code: &'static str, message: &str) -> Self {
        Self { code, message: message.to_string(), detail: None }
    }

    /// The folder is one of `off_limits`.
    pub fn off_limits() -> Self {
        Self::new("invalid_input", "Drift doesn't save into its own folders or the Windows startup folder. Choose another one.")
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

impl From<crate::engine::EngineError> for ApiError {
    fn from(e: crate::engine::EngineError) -> Self {
        use crate::engine::EngineError as E;
        match e {
            E::NotFound => Self::new("not_found", "That torrent no longer exists."),
            E::SelectionChanged => Self::new("selection_changed", "The file selection changed. Review the files and try again."),
            E::FilesLeft(paths) => Self::new("files_left", "Torrent removed. Some files were kept. Check the details before deleting them manually.").with_detail(paths),
            E::InvalidInput(why) => Self::new("invalid_input", "That isn't a valid magnet link or torrent file.").with_detail(why),
            E::Blocked => Self::new("blocked", "The VPN guard is holding torrents because your VPN isn't connected."),
            E::Timeout => Self::new("timeout", "Couldn't fetch the torrent info. Check the link, or try again in a moment."),
            E::Backend(raw) => {
                eprintln!("engine error: {raw}");
                // What the engine says of a torrent whose own file list or format it refuses: trying again can't help.
                const UNREADABLE: [&str; 9] = [
                    "duplicate filenames in torrent",
                    "no files in torrent",
                    "empty filename in torrent",
                    "torrent has a file with no name",
                    "torrent can't be both",
                    "expected multi-file torrent",
                    "path traversal detected",
                    "suspicious separator in filename",
                    "torrent with 0 length",
                ];
                if UNREADABLE.iter().any(|u| raw.contains(u)) {
                    return Self::new("unreadable", "Drift can't use this torrent: its file list is damaged or in a format that isn't supported.").with_detail(raw);
                }
                if raw.contains("this torrent is being moved") {
                    return Self::new("engine", "Drift is still moving this torrent. Try again when that is done.").with_detail(raw);
                }
                if raw.contains(crate::engine::OWN_FOLDER) {
                    return Self::off_limits().with_detail(raw);
                }
                if raw.contains(crate::engine::OLD_COPY) {
                    return Self::new("engine", "Another program is using an old copy of this torrent's files, or its drive is away. Close the program or connect the drive, then try again. You can also remove the torrent without its files.").with_detail(raw);
                }
                if raw.contains(crate::engine::ASTRAY) {
                    return Self::new("engine", &plain_error(Some(&raw)).unwrap_or_default()).with_detail(raw);
                }
                if raw.contains(crate::engine::TAKEN) || raw.contains("allow_overwrite = false") {
                    return Self::new("engine", "Another file is already where this torrent would save one, and it isn't clearly this torrent's. Nothing was changed. Choose another folder, or move that file away.").with_detail(raw);
                }
                // Without a proxy there is always local discovery to ask, so this only comes up with one.
                if raw.contains("no known way to resolve peers") {
                    return Self::new("engine", "With a proxy set, this magnet has no tracker Drift can use.").with_detail(raw);
                }
                // The engine won't change a torrent's files while it is still checking what is on disk; it works a moment later.
                let message = if raw.contains("initializing torrent") { "Can't update while torrent initializing, try again later." } else { "The torrent engine hit a problem. Try again." };
                Self::new("engine", message).with_detail(raw)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::plain_error;

    #[test]
    fn maps_known_windows_and_unix_errors() {
        let disk = Some("write failed: There is not enough space on the disk. (os error 112)");
        assert!(plain_error(disk).unwrap().contains("drive is full"));
        assert!(plain_error(Some("Access is denied. (os error 5)")).unwrap().contains("can't write"));
        assert!(plain_error(Some("No such file or directory (os error 2)")).unwrap().contains("can't be found"));
        assert!(plain_error(Some("The process cannot access the file because it is being used by another process. (os error 32)")).unwrap().contains("Another program"));
    }

    #[test]
    fn changing_files_while_the_torrent_is_checking_says_so() {
        let e: super::ApiError = crate::engine::EngineError::Backend("can't update initializing torrent".into()).into();
        assert_eq!(e.message, "Can't update while torrent initializing, try again later.");
        let other: super::ApiError = crate::engine::EngineError::Backend("boom".into()).into();
        assert!(!other.message.contains("initializing"));
    }

    #[test]
    fn a_torrent_the_engine_refuses_is_not_a_try_again() {
        let say = |raw: &str| super::ApiError::from(crate::engine::EngineError::Backend(raw.into()));
        for raw in ["duplicate filenames in torrent", "path traversal detected, \"..\" in filename"] {
            assert_eq!((say(raw).code, say(raw).detail.as_deref()), ("unreadable", Some(raw)));
        }
        assert_eq!(say("error renaming persistence file").code, "engine");
        assert_eq!(say("error creating a new file (because allow_overwrite = false) \"D:\\v2 torrents\\a\"").code, "engine");
        assert!(say("can't update initializing torrent").message.contains("initializing"));
    }

    #[test]
    fn similar_error_codes_do_not_collide() {
        // 3 vs 32, 5 vs 53: each must land on its own message.
        let locked = plain_error(Some("x (os error 32)")).unwrap();
        let missing = plain_error(Some("x (os error 3)")).unwrap();
        assert_ne!(locked, missing);
        assert!(!plain_error(Some("x (os error 53)")).unwrap().contains("can't write"));
    }

    #[test]
    fn unknown_text_is_hidden_and_none_stays_none() {
        let m = plain_error(Some("stack overflow in frobnicator at 0xdeadbeef")).unwrap();
        assert!(!m.contains("frobnicator"));
        assert_eq!(plain_error(None), None);
    }
}
