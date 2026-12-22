//! Pure comparisons between consecutive snapshots.

use std::collections::HashMap;

use crate::model::{TorrentId, TorrentState, TorrentStats};

/// A new seed can finish between polls. Only count it if the engine actually received data.
/// Restoring or checking an existing seed is silent.
pub fn completions<'a, 'b>(prev: impl IntoIterator<Item = &'b TorrentStats>, curr: impl IntoIterator<Item = &'a TorrentStats>) -> Vec<&'a TorrentStats> {
    let before: HashMap<&TorrentId, TorrentState> = prev.into_iter().map(|t| (&t.id, t.state)).collect();
    curr.into_iter()
        .filter(|t| t.state == TorrentState::Seeding && match before.get(&t.id) {
            Some(TorrentState::Downloading) => true,
            Some(TorrentState::Seeding) => false,
            _ => t.received_data,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str, state: TorrentState) -> TorrentStats {
        TorrentStats {
            id: TorrentId(id.into()),
            name: id.into(),
            state,
            error: None,
            error_detail: None,
            total_bytes: 1,
            progress_bytes: 1,
            received_data: false,
            uploaded_bytes: 0,
            down_bps: 0,
            up_bps: 0,
            peers_live: 0,
            eta_secs: None,
            tracker: None,
        }
    }

    #[test]
    fn only_downloading_to_seeding_counts() {
        let prev = [t("a", TorrentState::Downloading), t("b", TorrentState::Checking), t("c", TorrentState::Paused), t("d", TorrentState::Seeding)];
        let curr = [t("a", TorrentState::Seeding), t("b", TorrentState::Seeding), t("c", TorrentState::Seeding), t("d", TorrentState::Seeding), t("e", TorrentState::Seeding)];
        let done: Vec<&str> = completions(&prev, &curr).iter().map(|t| t.id.0.as_str()).collect();
        assert_eq!(done, ["a"]);
    }

    #[test]
    fn empty_previous_snapshot_reports_nothing() {
        assert!(completions(&[], &[t("a", TorrentState::Seeding)]).is_empty());
    }
}
