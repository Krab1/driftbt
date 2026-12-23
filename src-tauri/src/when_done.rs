//! "When downloads finish: close Drift / shut down the PC" (status bar). The decision is `drift_core::when_done`; this
//! module carries it out: a countdown the user can cancel, then the action.

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use drift_core::errors::ApiError;
use drift_core::model::TorrentView;
use drift_core::when_done::{any_unfinished, Watcher, WhenDone};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

/// Time to cancel before the action runs. The window is brought up so it can be seen.
const COUNTDOWN: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct WhenDoneState {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    watcher: Watcher,
    pending: Option<Pending>,
    /// Bumped on every change, so a countdown that was cancelled or replaced does nothing when it ends.
    generation: u64,
}

#[derive(Clone, Copy)]
struct Pending {
    action: WhenDone,
    /// Unix milliseconds when it runs.
    at_ms: u64,
}

/// What the status bar shows: the choice, and the countdown once the downloads are done.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub action: WhenDone,
    pub pending: Option<PendingStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingStatus {
    pub action: WhenDone,
    pub at_ms: u64,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Inner {
    fn status(&self) -> Status {
        Status { action: self.watcher.action(), pending: self.pending.map(|p| PendingStatus { action: p.action, at_ms: p.at_ms }) }
    }
}

/// Fed every snapshot by the ticker. Starts the countdown when the last download finishes, and calls it off if
/// something starts downloading (or other work comes up) before it ends. `busy`: `Manager::holds_off_finish`.
pub fn observe(app: &AppHandle, list: &[TorrentView], busy: bool, completed: bool) {
    let state = app.state::<WhenDoneState>();
    let (status, generation, action) = {
        let mut g = state.inner.lock().unwrap();
        if let Some(p) = g.pending {
            if busy || any_unfinished(list) {
                g.pending = None;
                g.generation += 1;
                g.watcher.resume(p.action);
                let status = g.status();
                drop(g);
                let _ = app.emit("when_done", &status);
            }
            return;
        }
        if completed {
            g.watcher.completed();
        }
        let Some(action) = g.watcher.observe(list, busy) else { return };
        g.generation += 1;
        g.pending = Some(Pending { action, at_ms: now_ms() + COUNTDOWN.as_millis() as u64 });
        (g.status(), g.generation, action)
    };
    crate::show_main(app);
    let _ = app.emit("when_done", &status);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(COUNTDOWN).await;
        let state = app.state::<WhenDoneState>();
        let still = {
            let mut g = state.inner.lock().unwrap();
            let still = g.generation == generation && g.pending.is_some();
            if still {
                g.pending = None;
            }
            still
        };
        if still {
            run(&app, action);
        }
    });
}

/// Closes Drift, after asking Windows to shut down when that is the action. Drift closes the normal way, so the
/// torrents are saved, and Windows shuts down a few seconds later. Apps with unsaved work can still hold it up: the
/// shutdown is not forced.
fn run(app: &AppHandle, action: WhenDone) {
    if action == WhenDone::Shutdown {
        if let Err(e) = start_shutdown() {
            // The countdown is over either way: the dialog must close, not sit at 0 s.
            let status = app.state::<WhenDoneState>().inner.lock().unwrap().status();
            let _ = app.emit("when_done", &status);
            let _ = app.emit("when_done_failed", e.to_string());
            return;
        }
    }
    if action != WhenDone::Nothing {
        app.exit(0);
    }
}

#[cfg(windows)]
fn start_shutdown() -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // /d p:0:0 = planned "other" shutdown; 10 s gives Drift time to close first.
    let status = std::process::Command::new("shutdown").args(["/s", "/t", "10", "/d", "p:0:0"]).creation_flags(CREATE_NO_WINDOW).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("shutdown exited with {status}")))
    }
}

#[cfg(not(windows))]
fn start_shutdown() -> std::io::Result<()> {
    Err(std::io::Error::other("shutting down is only supported on Windows"))
}

#[tauri::command]
pub fn when_done_status(state: State<'_, WhenDoneState>) -> Status {
    state.inner.lock().unwrap().status()
}

/// Chooses what happens when the downloads finish. Also cancels a countdown that is running.
#[tauri::command]
pub fn set_when_done(app: AppHandle, state: State<'_, WhenDoneState>, action: WhenDone) -> Status {
    let status = {
        let mut g = state.inner.lock().unwrap();
        g.watcher.set(action);
        g.pending = None;
        g.generation += 1;
        g.status()
    };
    let _ = app.emit("when_done", &status);
    status
}

/// Skips the rest of the countdown.
#[tauri::command]
pub fn when_done_now(app: AppHandle, state: State<'_, WhenDoneState>) -> Result<(), ApiError> {
    let pending = {
        let mut g = state.inner.lock().unwrap();
        g.generation += 1;
        g.pending.take()
    };
    let Some(p) = pending else { return Err(ApiError::new("invalid_input", "Nothing is waiting to run.")) };
    run(&app, p.action);
    Ok(())
}
