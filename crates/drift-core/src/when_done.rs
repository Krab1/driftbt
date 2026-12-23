//! "When downloads finish": close Drift or shut the PC down once nothing is left to download. Pure: the app feeds it
//! each snapshot and carries out the action itself. Not saved: it is a choice for this session only, so a restart never
//! shuts the PC down by surprise.

use serde::{Deserialize, Serialize};

use crate::model::{TorrentState, TorrentView};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhenDone {
    #[default]
    Nothing,
    /// Close Drift.
    Quit,
    /// Shut the PC down.
    Shutdown,
}

/// Watches the list and says, once, when the downloads are done.
#[derive(Debug, Default)]
pub struct Watcher {
    action: WhenDone,
    /// Something was downloading since the action was chosen.
    seen_work: bool,
    /// Rounds in a row with nothing left to do.
    quiet_rounds: u8,
}

/// "Done" must hold this many rounds in a row (3–15 s): a torrent briefly missing from the list while it is added
/// again (a move) or a short engine error must not end the session.
const QUIET_ROUNDS: u8 = 3;

/// Still to download: running, waiting for a slot, fetching its details or being checked, and not complete. A torrent
/// paused by the user or stopped by an error is not waited for.
fn unfinished(t: &TorrentView) -> bool {
    let s = &t.stats;
    // A check counts verified bytes, so a full count there is not a finished download.
    let incomplete = s.state == TorrentState::Checking || s.total_bytes == 0 || s.progress_bytes < s.total_bytes;
    incomplete && matches!(s.state, TorrentState::Downloading | TorrentState::Queued | TorrentState::Checking)
}

/// Anything still to download in this list.
pub fn any_unfinished(list: &[TorrentView]) -> bool {
    list.iter().any(unfinished)
}

impl Watcher {
    pub fn action(&self) -> WhenDone {
        self.action
    }

    /// Chooses what happens; it waits for downloads that run from now on.
    pub fn set(&mut self, action: WhenDone) {
        self.action = action;
        self.seen_work = false;
        self.quiet_rounds = 0;
    }

    /// A countdown was called off because something started downloading again: wait for that to finish.
    pub fn resume(&mut self, action: WhenDone) {
        self.set(action);
        self.seen_work = true;
    }

    /// Called only for a new completion event, never for the same seed on subsequent polls.
    pub fn completed(&mut self) {
        if self.action != WhenDone::Nothing {
            self.seen_work = true;
            self.quiet_rounds = 0;
        }
    }

    /// Fed every snapshot. `busy`: other work that must finish first (see `Manager::holds_off_finish`). Returns the
    /// action once the downloads are done (for `QUIET_ROUNDS` rounds in a row), and is then reset to Nothing, so it
    /// fires once. Choosing an action while nothing downloads waits for the next download to start and finish.
    pub fn observe(&mut self, list: &[TorrentView], busy: bool) -> Option<WhenDone> {
        if self.action == WhenDone::Nothing {
            return None;
        }
        let downloading = any_unfinished(list);
        self.seen_work |= downloading;
        if downloading || busy || !self.seen_work {
            self.quiet_rounds = 0;
            return None;
        }
        self.quiet_rounds += 1;
        if self.quiet_rounds < QUIET_ROUNDS {
            return None;
        }
        let fired = self.action;
        self.set(WhenDone::Nothing);
        Some(fired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{TorrentId, TorrentStats};

    fn t(state: TorrentState, progress: u64) -> TorrentView {
        TorrentView {
            stats: TorrentStats {
                id: TorrentId("a".into()),
                name: "a".into(),
                state,
                error: None,
                error_detail: None,
                total_bytes: 100,
                progress_bytes: progress,
                received_data: false,
                uploaded_bytes: 0,
                down_bps: 0,
                up_bps: 0,
                peers_live: 0,
                eta_secs: None,
                tracker: None,
            },
            category: None,
            tags: vec![],
            queue_pos: None,
            note: None,
            added_at: None,
            finished_at: None,
            limit_down_kib: 0,
            limit_up_kib: 0,
            priority: Default::default(),
            goal: None,
        }
    }

    /// Feeds the same list until it fires or `QUIET_ROUNDS` + 1 rounds pass.
    fn settle(w: &mut Watcher, list: &[TorrentView], busy: bool) -> Option<WhenDone> {
        (0..=QUIET_ROUNDS).find_map(|_| w.observe(list, busy))
    }

    #[test]
    fn fires_once_after_the_last_download_has_been_done_a_few_rounds() {
        let mut w = Watcher::default();
        w.set(WhenDone::Shutdown);
        assert_eq!(w.observe(&[t(TorrentState::Downloading, 10), t(TorrentState::Queued, 0)], false), None);
        assert_eq!(w.observe(&[t(TorrentState::Seeding, 100), t(TorrentState::Downloading, 50)], false), None, "one still going");
        let done = [t(TorrentState::Seeding, 100), t(TorrentState::Seeding, 100)];
        for _ in 1..QUIET_ROUNDS {
            assert_eq!(w.observe(&done, false), None, "not on the first quiet rounds");
        }
        assert_eq!(w.observe(&done, false), Some(WhenDone::Shutdown));
        assert_eq!(w.action(), WhenDone::Nothing, "it disarms itself");
        assert_eq!(settle(&mut w, &done, false), None);
    }

    #[test]
    fn a_torrent_missing_for_a_moment_does_not_end_it() {
        let mut w = Watcher::default();
        w.set(WhenDone::Quit);
        w.observe(&[t(TorrentState::Downloading, 10)], false);
        // Re-added for a speed limit change: gone from one list, back in the next.
        assert_eq!(w.observe(&[], false), None);
        assert_eq!(w.observe(&[t(TorrentState::Downloading, 11)], false), None);
        assert_eq!(settle(&mut w, &[t(TorrentState::Seeding, 100)], false), Some(WhenDone::Quit));
    }

    #[test]
    fn other_work_holds_it_off() {
        // The VPN guard pauses everything, or a finished torrent is still being moved.
        let mut w = Watcher::default();
        w.set(WhenDone::Shutdown);
        w.observe(&[t(TorrentState::Downloading, 10)], false);
        assert_eq!(settle(&mut w, &[t(TorrentState::Paused, 10)], true), None);
        assert_eq!(w.action(), WhenDone::Shutdown, "still chosen");
        assert_eq!(settle(&mut w, &[t(TorrentState::Seeding, 100)], false), Some(WhenDone::Shutdown));
    }

    #[test]
    fn a_transfer_between_polls_counts_once_but_a_restored_seed_does_not() {
        let mut w = Watcher::default();
        w.set(WhenDone::Quit);
        w.observe(&[], false);
        let mut done = [t(TorrentState::Seeding, 100)];
        assert_eq!(settle(&mut w, &done, false), None);
        done[0].stats.received_data = true;
        let events = crate::events::completions(std::iter::empty(), done.iter().map(|v| &v.stats));
        assert_eq!(events.len(), 1);
        w.completed();
        for _ in 1..QUIET_ROUNDS {
            assert_eq!(w.observe(&done, false), None);
        }
        assert_eq!(w.observe(&done, false), Some(WhenDone::Quit));
        assert_eq!(settle(&mut w, &done, false), None);
        w.set(WhenDone::Shutdown);
        assert_eq!(settle(&mut w, &done, false), None, "old peer data cannot arm a new action");
        w.completed();
        w.set(WhenDone::Nothing);
        assert_eq!(settle(&mut w, &done, false), None);
    }

    #[test]
    fn waits_for_a_download_when_chosen_with_nothing_running() {
        let mut w = Watcher::default();
        w.set(WhenDone::Quit);
        assert_eq!(settle(&mut w, &[t(TorrentState::Seeding, 100)], false), None, "nothing downloaded yet: no surprise quit");
        w.observe(&[t(TorrentState::Downloading, 0)], false);
        assert_eq!(settle(&mut w, &[t(TorrentState::Seeding, 100)], false), Some(WhenDone::Quit));
    }

    #[test]
    fn paused_and_failed_torrents_are_not_waited_for_and_nothing_does_nothing() {
        let mut w = Watcher::default();
        w.set(WhenDone::Quit);
        w.observe(&[t(TorrentState::Downloading, 10), t(TorrentState::Paused, 5)], false);
        assert_eq!(settle(&mut w, &[t(TorrentState::Error, 10), t(TorrentState::Paused, 5)], false), Some(WhenDone::Quit));

        let mut idle = Watcher::default();
        assert_eq!(idle.observe(&[t(TorrentState::Downloading, 10)], false), None);
        assert_eq!(settle(&mut idle, &[], false), None);
    }

    #[test]
    fn a_check_that_has_counted_every_byte_is_still_unfinished() {
        assert!(any_unfinished(&[t(TorrentState::Checking, 100)]));
    }

    #[test]
    fn a_magnet_still_fetching_its_details_counts_as_downloading() {
        let mut w = Watcher::default();
        w.set(WhenDone::Shutdown);
        let mut fetching = t(TorrentState::Checking, 0);
        fetching.stats.total_bytes = 0;
        w.observe(&[t(TorrentState::Downloading, 10)], false);
        assert_eq!(settle(&mut w, &[t(TorrentState::Seeding, 100), fetching], false), None);
    }

    #[test]
    fn choosing_again_starts_over_and_resume_waits_for_the_new_work() {
        let mut w = Watcher::default();
        w.set(WhenDone::Quit);
        w.observe(&[t(TorrentState::Downloading, 10)], false);
        w.set(WhenDone::Shutdown);
        assert_eq!(settle(&mut w, &[t(TorrentState::Seeding, 100)], false), None, "the earlier download doesn't count for the new choice");

        // A countdown called off by a new download: fires again once that one is done.
        let mut r = Watcher::default();
        r.resume(WhenDone::Shutdown);
        assert_eq!(settle(&mut r, &[t(TorrentState::Seeding, 100)], false), Some(WhenDone::Shutdown));
    }
}
