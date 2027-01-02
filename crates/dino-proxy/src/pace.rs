//! How fast the user's accounts are used up: what each call's answer says of its account's week,
//! added up over every account of a provider, and how long what's left of them lasts at that pace
//! with each account's reset counted in. In accounts' weeks: 1 is one account's whole week.
use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::{Window, accounts};

/// The pace is what was used in the last three hours: it follows what runs now. (Over two weeks of
/// real use, the last day or three said no better what the next two days took.)
const OVER: u64 = 3 * 3600;
/// Less than this measured says nothing yet: an account's use is reported in whole percents.
const AT_LEAST: u64 = 20 * 60;
/// An answer that began before its account's reset can come this long after one that began after it.
const LATE: u64 = 600;
/// What an account rose by while it answered nothing here for longer than this was used elsewhere,
/// or hours ago, and is no pace of now.
const GAP: u64 = 30 * 60;
const SLOT: u64 = 600;
const WEEK: u64 = 7 * 86_400;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Used {
    /// Measured since then (unix seconds).
    since: u64,
    /// What each account last said, by its key.
    seen: HashMap<String, Seen>,
    /// What was used, by provider and ten minutes.
    slots: BTreeMap<String, BTreeMap<u64, f64>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Seen {
    resets_at: u64,
    most: f64,
    at: u64,
}

impl Used {
    /// Account `key` just said its `windows`.
    pub(crate) fn add(&mut self, key: &str, windows: &[(String, Window)], now: u64) {
        let provider = key.split('#').next().unwrap_or(key);
        // Only what's rationed by the week, over accounts of one kind: no coding plan's window.
        let week = windows.iter().filter(|(name, _)| accounts::of_account(name) && crate::window_hours(name) == 7 * 24).map(|(_, w)| w).next();
        let Some((w, resets_at)) = week.and_then(|w| Some((w, w.resets_at?))).filter(|_| ["anthropic", "chatgpt"].contains(&provider)) else { return };
        if self.since == 0 || self.since > now {
            self.since = now;
        }
        let used = f64::from(w.utilization);
        let new = Seen { resets_at, most: used, at: now };
        let Some(was) = self.seen.get_mut(key) else {
            self.seen.insert(key.into(), new);
            return;
        };
        let same = resets_at.abs_diff(was.resets_at) < 3600;
        if !same && resets_at < was.resets_at && now.saturating_sub(was.at) < LATE {
            return;
        }
        // Answers cross: one a percent behind the last isn't a percent used again. Well behind, its
        // limit was reset early. Another week before the last was over: reset early too, or the
        // agent signed in as someone else, and what that account used before isn't this pace.
        let rose = match same {
            true => (used - was.most).max(0.0),
            false if was.resets_at <= now => used,
            false => 0.0,
        };
        let recent = now.saturating_sub(was.at) <= GAP;
        *was = Seen { most: if same && used > was.most - 0.05 { was.most.max(used) } else { used }, ..new };
        if recent && rose > 0.0 {
            let slots = self.slots.entry(provider.into()).or_default();
            *slots.entry(now / SLOT).or_default() += rose;
            slots.retain(|slot, _| slot + OVER / SLOT >= now / SLOT);
        }
    }

    /// Another account answers under `key` from now on: what it used before isn't this pace.
    pub(crate) fn forget(&mut self, key: &str) {
        self.seen.remove(key);
    }

    /// Accounts' weeks used a day, as of the last three hours; `None` while too little is measured.
    pub fn per_day(&self, provider: &str, now: u64) -> Option<f64> {
        // Whole ten minutes, so it changes only as often.
        let slot = now / SLOT;
        let from = self.since.div_ceil(SLOT).max(slot.saturating_sub(OVER / SLOT));
        let measured = slot.saturating_sub(from) * SLOT;
        if self.since == 0 || measured < AT_LEAST {
            return None;
        }
        let used: f64 = self.slots.get(provider)?.range(from..slot).map(|(_, u)| u).sum();
        Some(used / measured as f64 * 86_400.0)
    }
}

/// An account's week: how much of it is left, and when it's whole again (`None`: it hasn't begun).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Left {
    pub left: f64,
    pub resets_at: Option<u64>,
}

/// When `accounts`, used one after the other in this order at `per_day`, are all used up, each
/// whole again at its reset. `None`: not within the week, by when each has been whole once more.
pub fn out_at(accounts: &[Left], per_day: f64, now: u64) -> Option<u64> {
    if accounts.is_empty() || per_day <= 0.0 {
        return None;
    }
    let mut a = accounts.to_vec();
    let mut t = now as f64;
    while t < (now + WEEK) as f64 {
        for x in &mut a {
            if x.resets_at.is_some_and(|r| r as f64 <= t) {
                *x = Left { left: 1.0, resets_at: None };
            }
        }
        // (A rest no number shows is none.)
        let Some(i) = a.iter().position(|x| x.left > 1e-9) else { return Some(t as u64) };
        // Its week begins with its first call.
        a[i].resets_at.get_or_insert(t as u64 + WEEK);
        let lasts = t + a[i].left / per_day * 86_400.0;
        let until = a.iter().filter_map(|x| x.resets_at).map(|r| r as f64).filter(|r| *r > t).fold(lasts, f64::min);
        a[i].left = if until >= lasts { 0.0 } else { a[i].left - (until - t) * per_day / 86_400.0 };
        t = until;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 86_400;

    fn week(used: f32, resets_at: u64) -> Vec<(String, Window)> {
        let w = |utilization| Window { utilization, resets_at: Some(resets_at), status: None, seen_at: None };
        vec![("5h".into(), w(0.9)), ("7d".into(), w(used)), ("7d_oi".into(), w(0.7))]
    }

    #[test]
    fn the_pace_is_what_every_account_used_in_the_last_hours() {
        let mut u = Used::default();
        let (a, b, resets) = ("anthropic", "anthropic#account-b", NOW + DAY);
        u.add(a, &week(0.50, resets), NOW);
        let ends = NOW + 7 * 3600 + 30;
        u.add(b, &week(0.20, ends), NOW);
        assert_eq!(u.per_day("anthropic", NOW + 60), None, "too early to say");
        // Crossing answers, and another provider's.
        for (i, used) in [0.51, 0.52, 0.51, 0.52, 0.53].into_iter().enumerate() {
            u.add(a, &week(used, resets), NOW + 600 + i as u64);
        }
        u.add(b, &week(0.22, ends), NOW + 1200);
        u.add("chatgpt", &week(0.9, resets), NOW + 1200);
        u.add("plan/a", &week(0.9, resets), NOW + 1200);
        let pace = |u: &Used, at| u.per_day("anthropic", at).map(|p| (p * 100.0).round() / 100.0);
        assert_eq!(pace(&u, NOW + 3600), Some(1.2), "5% in an hour");
        assert_eq!(pace(&u, NOW + 3 * 3600), Some(0.4));
        assert_eq!(pace(&u, NOW + 7 * 3600), Some(0.0), "nothing since");
        // Used elsewhere while another account answered here: not this pace.
        u.add(b, &week(0.60, ends), NOW + 7 * 3600);
        assert_eq!(pace(&u, NOW + 7 * 3600), Some(0.0));
        // Its new week, and an answer from before it coming late.
        u.add(b, &week(0.01, ends + 7 * DAY), NOW + 7 * 3600 + 60);
        u.add(b, &week(0.60, ends), NOW + 7 * 3600 + 61);
        u.add(b, &week(0.02, ends + 7 * DAY), NOW + 7 * 3600 + 62);
        let then = NOW + 7 * 3600 + 600;
        assert_eq!(pace(&u, then), Some(0.16));
        // And as the next dinod reads it.
        let kept: Used = serde_json::from_str(&serde_json::to_string(&u).unwrap()).unwrap();
        assert_eq!(pace(&kept, then), Some(0.16));
    }

    /// Claude Code (or Codex) signed in as someone else, whose week ends sooner or later: what that
    /// account used before isn't burned now, and what it uses from then on is.
    #[test]
    fn another_sign_in_is_no_burst() {
        // Told of it (`Stats::forget_own`), even as the week before ends.
        let mut u = Used::default();
        u.add("anthropic", &week(0.10, NOW + 60), NOW);
        u.forget("anthropic");
        u.add("anthropic", &week(0.60, NOW + 6 * DAY), NOW + 120);
        u.add("anthropic", &week(0.61, NOW + 6 * DAY), NOW + 180);
        assert!((u.per_day("anthropic", NOW + 3600).unwrap() - 0.24).abs() < 0.001);
        for resets in [NOW + DAY, NOW + 6 * DAY] {
            let mut u = Used::default();
            u.add("anthropic", &week(0.10, NOW + 3 * DAY), NOW);
            for minute in 1..=180 {
                u.add("anthropic", &week(0.60 + minute as f32 / 1000.0, resets), NOW + minute * 60);
            }
            let pace = u.per_day("anthropic", NOW + 3 * 3600).unwrap();
            assert!((1.3..1.5).contains(&pace), "{pace}: 1.44 a day, less the first minutes");
        }
    }

    /// The state is sent to every client when it changes: not for the clock alone.
    #[test]
    fn the_pace_changes_every_ten_minutes_at_most() {
        let mut u = Used::default();
        for minute in 0..30 {
            u.add("anthropic", &week(0.10 + minute as f32 / 100.0, NOW + DAY), NOW + 77 + minute * 60);
        }
        let mut seen: Vec<_> = (0..3600).map(|s| u.per_day("anthropic", NOW + 1800 + s)).collect();
        seen.dedup();
        assert!(seen.len() <= 7, "{}", seen.len());
    }

    #[test]
    fn what_is_left_lasts_with_each_reset_counted_in() {
        let left = |left, days: Option<u64>| Left { left, resets_at: days.map(|d| NOW + d * DAY) };
        let out = |a: &[Left], per_day| out_at(a, per_day, NOW).map(|t| ((t - NOW) as f64 / DAY as f64 * 10.0).round() / 10.0);
        assert_eq!(out(&[left(0.5, Some(6)), left(1.0, None)], 0.5), Some(3.0));
        // The first is whole again before the second is used up.
        assert_eq!(out(&[left(0.5, Some(2)), left(1.0, None)], 0.5), Some(5.0));
        // All used up now, though one is back in an hour.
        assert_eq!(out(&[left(0.0, Some(1))], 0.5), Some(0.0));
        // A week's worth of accounts a week lasts.
        assert_eq!(out(&[left(1.0, None), left(1.0, None)], 2.0 / 7.0), None);
        assert_eq!(out(&[left(1.0, None)], 0.0), None);
        assert_eq!(out(&[], 1.0), None);
    }
}
