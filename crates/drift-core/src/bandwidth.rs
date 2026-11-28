//! Bandwidth priority: splits the overall speed limit between running torrents by weight (High 4, Normal 2, Low 1).
//! A torrent that can't use its share (few peers, nearly done) keeps what it uses plus headroom, and the rest goes
//! to the others (weighted max-min fairness). Pure: the manager feeds it speeds each tick and applies the caps.

use std::collections::HashMap;

use crate::model::{Priority, TorrentId};

/// One running torrent, in one direction (download or upload).
pub struct Flow {
    pub id: TorrentId,
    pub priority: Priority,
    /// Measured bytes per second.
    pub speed: u64,
    /// The user's own cap for this torrent, which priority never goes over.
    pub ceiling: Option<u32>,
}

/// The engine asks its limiter for 16 KiB at a time and fails a peer if the cap is below that; stay well clear.
const FLOOR: u64 = 32 * 1024;
/// What an unsaturated torrent may grow by in one round on top of its speed.
const HEADROOM: u64 = 64 * 1024;
/// Caps that move less than this (in %) are left as they were, so the limiter isn't replaced every second.
const HYSTERESIS_PCT: u64 = 10;
/// Rounds a torrent whose cap was just raised counts as wanting more: its measured speed lags behind the new cap.
const SETTLE_ROUNDS: u8 = 3;

/// One torrent's cap from the last round, carried to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Share {
    /// Bytes per second.
    pub cap: u32,
    /// Rounds left in which it counts as wanting more (see `SETTLE_ROUNDS`).
    settling: u8,
}

fn weight(p: Priority) -> u64 {
    match p {
        Priority::Low => 1,
        Priority::Normal => 2,
        Priority::High => 4,
    }
}

/// Per-torrent caps (bytes/s) for this round. Empty when there is no overall limit to share, or when every torrent
/// has the same priority (the overall limit alone already shares it evenly). `prev` is the last round's result.
pub fn plan(cap: Option<u32>, flows: &[Flow], prev: &HashMap<TorrentId, Share>) -> HashMap<TorrentId, Share> {
    let Some(cap) = cap.map(u64::from) else { return HashMap::new() };
    if flows.windows(2).all(|w| w[0].priority == w[1].priority) {
        return HashMap::new();
    }

    // What each torrent can use. One at (or near) its last cap is held back by it ("pinned") and wants more: unbounded.
    // So is a new one, and one whose cap was just raised because it was pinned (its speed hasn't caught up yet).
    let pinned: Vec<bool> = flows.iter().map(|f| prev.get(&f.id).is_none_or(|p| f.speed * 10 >= u64::from(p.cap) * 9)).collect();
    let demand: Vec<u64> = flows
        .iter()
        .zip(&pinned)
        .map(|(f, &pinned)| {
            let saturated = pinned || prev.get(&f.id).is_some_and(|p| p.settling > 0);
            let want = if saturated { u64::MAX } else { f.speed + f.speed / 4 + HEADROOM };
            f.ceiling.map_or(want, |c| want.min(u64::from(c)))
        })
        .collect();

    // Water-filling: whoever wants less than its weighted share gets what it wants; the rest share what is left.
    let mut caps = vec![0u64; flows.len()];
    let mut open: Vec<usize> = (0..flows.len()).collect();
    let mut left = cap;
    loop {
        let total: u64 = open.iter().map(|&i| weight(flows[i].priority)).sum();
        if total == 0 {
            break;
        }
        let share = |i: usize| left.saturating_mul(weight(flows[i].priority)) / total;
        let (done, rest): (Vec<usize>, Vec<usize>) = open.iter().partition(|&&i| demand[i] <= share(i));
        if done.is_empty() {
            for &i in &rest {
                caps[i] = share(i);
            }
            break;
        }
        for &i in &done {
            caps[i] = demand[i];
            left = left.saturating_sub(demand[i]);
        }
        open = rest;
    }

    flows
        .iter()
        .zip(caps)
        .zip(pinned)
        .map(|((f, c), pinned)| {
            let c = c.max(FLOOR).min(u64::from(u32::MAX)) as u32;
            let last = prev.get(&f.id);
            let c = match last {
                Some(p) if u64::from(c.abs_diff(p.cap)) * 100 < u64::from(p.cap) * HYSTERESIS_PCT => p.cap,
                _ => c,
            };
            // Last, so neither the floor nor a kept value ever goes over the user's own limit.
            let c = f.ceiling.map_or(c, |own| c.min(own));
            // Only a raise it was waiting for starts the settling rounds. A cap that grows with the speed of a torrent
            // that wasn't held back must not: it would then claim its whole share and cut the others back.
            let settling = match last {
                Some(p) if c > p.cap && pinned => SETTLE_ROUNDS,
                Some(p) => p.settling.saturating_sub(1),
                None => SETTLE_ROUNDS,
            };
            (f.id.clone(), Share { cap: c, settling })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: u32 = 1024;

    fn flow(n: u8, priority: Priority, speed: u64) -> Flow {
        Flow { id: TorrentId(n.to_string()), priority, speed, ceiling: None }
    }

    fn get(m: &HashMap<TorrentId, Share>, n: u8) -> u32 {
        m[&TorrentId(n.to_string())].cap
    }

    /// A cap from earlier rounds that is no longer settling.
    fn settled(cap: u32) -> Share {
        Share { cap, settling: 0 }
    }

    #[test]
    fn nothing_to_share_without_an_overall_limit_or_with_equal_priorities() {
        let flows = [flow(1, Priority::High, 0), flow(2, Priority::Low, 0)];
        assert!(plan(None, &flows, &HashMap::new()).is_empty());
        let same = [flow(1, Priority::Normal, 0), flow(2, Priority::Normal, 0)];
        assert!(plan(Some(1000 * KIB), &same, &HashMap::new()).is_empty());
        assert!(plan(Some(1000 * KIB), &[], &HashMap::new()).is_empty());
    }

    #[test]
    fn busy_torrents_split_the_limit_by_weight() {
        let flows = [flow(1, Priority::High, 0), flow(2, Priority::Low, 0)];
        let caps = plan(Some(1000 * KIB), &flows, &HashMap::new());
        assert_eq!(get(&caps, 1), 800 * KIB);
        assert_eq!(get(&caps, 2), 200 * KIB);
    }

    #[test]
    fn a_torrent_that_cannot_use_its_share_hands_the_rest_on() {
        // The High one had 800 KiB/s but only does 100: it keeps 100 + headroom, the Low one gets the rest.
        let prev = HashMap::from([(TorrentId("1".into()), settled(800 * KIB)), (TorrentId("2".into()), settled(200 * KIB))]);
        let flows = [flow(1, Priority::High, 100 * 1024), flow(2, Priority::Low, 200 * 1024)];
        let caps = plan(Some(1000 * KIB), &flows, &prev);
        let high = 100 * KIB + 25 * KIB + 64 * KIB;
        assert_eq!(get(&caps, 1), high);
        assert_eq!(get(&caps, 2), 1000 * KIB - high);
    }

    #[test]
    fn the_users_own_cap_is_never_exceeded_and_the_rest_goes_to_others() {
        let mut high = flow(1, Priority::High, 0);
        high.ceiling = Some(100 * KIB);
        let caps = plan(Some(1000 * KIB), &[high, flow(2, Priority::Low, 0)], &HashMap::new());
        assert_eq!(get(&caps, 1), 100 * KIB);
        assert_eq!(get(&caps, 2), 900 * KIB);
    }

    #[test]
    fn small_changes_keep_the_old_cap_and_no_cap_goes_below_the_floor() {
        let prev = HashMap::from([(TorrentId("1".into()), settled(790 * KIB))]);
        let flows = [flow(1, Priority::High, 790 * 1024), flow(2, Priority::Low, 0), flow(3, Priority::Low, 0), flow(4, Priority::Low, 0)];
        // 1000 KiB/s over weights 4,1,1,1: the High one's share is 571 KiB/s, well off 790 -> it moves.
        let caps = plan(Some(1000 * KIB), &flows, &prev);
        assert_eq!(get(&caps, 1), 1000 * KIB * 4 / 7);
        // Same, but its share is within 10% of what it had: kept.
        let prev = HashMap::from([(TorrentId("1".into()), settled(600 * KIB))]);
        assert_eq!(get(&plan(Some(1000 * KIB), &flows, &prev), 1), 600 * KIB);
        // A tiny overall limit still leaves every torrent enough for one request.
        let tiny = plan(Some(10 * KIB), &flows, &HashMap::new());
        assert!(tiny.values().all(|s| s.cap == 32 * KIB));
    }

    #[test]
    fn neither_the_floor_nor_a_kept_cap_goes_over_the_users_own_limit() {
        let mut low = flow(1, Priority::Low, 0);
        low.ceiling = Some(10 * KIB);
        assert_eq!(get(&plan(Some(1000 * KIB), &[low, flow(2, Priority::High, 0)], &HashMap::new()), 1), 10 * KIB);
        // Its own limit was lowered from 100 to 95 KiB/s: within 10% of the old cap, but the old cap is not kept.
        let mut high = flow(1, Priority::High, 100 * 1024);
        high.ceiling = Some(95 * KIB);
        let prev = HashMap::from([(TorrentId("1".into()), settled(100 * KIB))]);
        assert_eq!(get(&plan(Some(1000 * KIB), &[high, flow(2, Priority::Low, 0)], &prev), 1), 95 * KIB);
    }

    #[test]
    fn a_raised_cap_is_not_cut_back_while_the_speed_catches_up() {
        // The High one stopped needing its share, so the Low one's cap is raised to the rest.
        let prev = HashMap::from([(TorrentId("1".into()), settled(800 * KIB)), (TorrentId("2".into()), settled(200 * KIB))]);
        let mut flows = [flow(1, Priority::High, 0), flow(2, Priority::Low, 200 * 1024)];
        let raised = plan(Some(1000 * KIB), &flows, &prev);
        let low = get(&raised, 2);
        assert!(low > 800 * KIB, "the Low one gets what the High one left, got {low}");
        // Next round its measured speed still lags well below the new cap: it keeps it rather than dropping to speed + headroom.
        flows[1].speed = 250 * 1024;
        assert_eq!(get(&plan(Some(1000 * KIB), &flows, &raised), 2), low);
    }

    #[test]
    fn a_torrent_that_is_not_held_back_does_not_take_its_whole_share_when_it_speeds_up() {
        // Overall limit above what the line gives (measured on real torrents): High does 34 MiB/s under a 38 MiB/s
        // cap, Low is pinned at its 62. High speeding up raises its cap with its speed, nothing more.
        const MIB: u32 = 1024 * KIB;
        let prev = HashMap::from([(TorrentId("1".into()), settled(38 * MIB)), (TorrentId("2".into()), settled(62 * MIB))]);
        let flows = [flow(1, Priority::High, 34 * u64::from(MIB)), flow(2, Priority::Low, 60 * u64::from(MIB))];
        let first = plan(Some(100 * MIB), &flows, &prev);
        assert!(get(&first, 1) > 38 * MIB, "High's cap follows its speed up");
        // Same speeds next round: High still isn't held back, so Low keeps the rest instead of dropping to its 20%.
        let second = plan(Some(100 * MIB), &flows, &first);
        assert!(get(&second, 2) > 50 * MIB, "Low keeps what High doesn't use, got {}", get(&second, 2) / MIB);
    }
}
