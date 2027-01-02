//! What every provider's list of accounts shares: each account as it stands (which one answers
//! now, which are spent and until when, their windows), and the names the user gives them. Where
//! each provider keeps its accounts and how it signs in to them is its own (`claude_accounts`).

use std::path::{Path, PathBuf};

use dino_core::ipc::{AccountInfo, PaceInfo, WindowInfo};
use dino_proxy::fallback::{Kind, Limited};
use dino_proxy::pace::{Left, out_at};
use dino_proxy::{Proxy, Quota, Window};
use serde_json::Value;

/// One account as calls last found it: its number in the list, spent until when (if it is), its
/// windows, and what it's called and who it is, where known.
pub(crate) struct Row {
    pub number: u32,
    pub spent: Option<Limited>,
    pub quota: Option<Quota>,
    pub name: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,
    /// Its sign-in stopped working: it answers nothing until signed in to again.
    pub signed_out: bool,
    /// What it answered instead of an answer, other than a limit or a refused sign-in: left alone
    /// until `spent` says (it isn't spent itself).
    pub trouble: Option<String>,
}

/// A window as clients see it.
pub(crate) fn window((name, w): (String, Window)) -> WindowInfo {
    let now = crate::now_secs();
    WindowInfo { name, utilization: w.utilization, resets_at: w.resets_at, as_of: w.seen_at.filter(|t| t + 3600 <= now) }
}

/// Where the accounts' windows as last reported are kept for the next dinod (see `Stats::readings`).
fn readings_file(home: &Path) -> PathBuf {
    home.join("account-usage.json")
}

/// The proxy starts with what the dinod before last heard of each account. `codex`: whose Codex's
/// own login is now. Nothing says it's another's but this, so the one before's is left out.
/// What was saved, for `save_readings` to go on from.
pub(crate) fn restore_readings(home: &Path, proxy: &Proxy, codex: impl Fn() -> Option<String>) -> Saved {
    let Some(mut v) = std::fs::read(readings_file(home)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).filter(Value::is_object) else { return Saved::default() };
    let saved = Saved { readings: v.clone(), at: None };
    if v.get("own_codex").and_then(Value::as_str) != codex().as_deref()
        && let Some(quotas) = v.get_mut("quotas").and_then(Value::as_object_mut)
    {
        quotas.remove("chatgpt");
    }
    proxy.stats.restore(v);
    saved
}

/// What `save_readings` last wrote, and when.
#[derive(Default)]
pub(crate) struct Saved {
    readings: Value,
    at: Option<std::time::Instant>,
}

/// Keep them, when they changed: once a minute at most, as every call changes them.
pub(crate) fn save_readings(home: &Path, proxy: &Proxy, saved: &mut Saved, codex: impl Fn() -> Option<String>) {
    if saved.at.is_some_and(|t| t.elapsed().as_secs() < 60) || proxy.stats.quotas.lock().unwrap().is_empty() && saved.readings.is_null() {
        return;
    }
    let mut now = proxy.stats.readings();
    // Whose login it was when Codex's own windows were last said.
    let same = !saved.readings.is_null() && now["quotas"]["chatgpt"] == saved.readings["quotas"]["chatgpt"];
    now["own_codex"] = if same { saved.readings["own_codex"].clone() } else { codex().into() };
    if now != saved.readings && crate::write_private(&readings_file(home), now.to_string().as_bytes()).is_ok() {
        *saved = Saved { readings: now, at: Some(std::time::Instant::now()) };
    }
}

/// Each account as it stands, in list order: the first that isn't spent answers, tried from
/// `first` (else the top of the list) on, then from the top.
pub(crate) fn rows(accounts: Vec<Row>, first: Option<u32>) -> Vec<AccountInfo> {
    let first = first.filter(|c| accounts.iter().any(|a| a.number == *c)).or(accounts.first().map(|a| a.number)).unwrap_or(1);
    let at = accounts.iter().position(|a| a.number == first).unwrap_or(0);
    // One at the limit of one model alone still answers its others (see `Limited::model`).
    let answering = accounts[at..].iter().chain(&accounts[..at]).find(|a| a.spent.as_ref().is_none_or(|l| l.model.is_some()) && !a.signed_out).map(|a| a.number);
    let now = crate::now_secs();
    // Used up when last heard from, though it refused no call since: at its limit as well.
    let full = |a: &Row| dino_proxy::accounts::spent(None, a.quota.as_ref(), now).filter(|_| a.spent.as_ref().is_none_or(|l| l.model.is_some()));
    accounts
        .into_iter()
        .map(|a| (full(&a), a))
        .map(|(full, a)| AccountInfo {
            name: a.name,
            email: a.email,
            plan: a.plan,
            number: a.number,
            answering: Some(a.number) == answering,
            chosen: a.number == first,
            spent: full.is_some() || a.spent.as_ref().is_some_and(|l| l.model.is_none()) && a.trouble.is_none(),
            model_limit: a.spent.as_ref().and_then(|l| l.model.clone()).filter(|_| full.is_none()),
            turned_off: a.spent.as_ref().is_some_and(|l| l.kind == Kind::TurnedOff),
            resets_at: full.map_or_else(|| a.spent.as_ref().and_then(|l| l.resets_at), |f| f.resets_at),
            retry_at: a.spent.as_ref().map(|l| l.retry_at),
            signed_out: a.signed_out,
            trouble: a.trouble,
            windows: a.quota.map(|q| q.windows.into_iter().map(window).collect()).unwrap_or_default(),
        })
        .collect()
}

/// How fast `provider`'s accounts are being used up and how long they last (`accounts`: as listed;
/// `None` with only the agent's own sign-in). `None` while nothing of them is used.
pub(crate) fn pace(d: &crate::Daemon, provider: &str, accounts: Option<&[AccountInfo]>) -> Option<PaceInfo> {
    let now = crate::now_secs();
    let per_day = d.proxy.stats.used.lock().unwrap().per_day(provider, now).filter(|p| *p >= 0.05)?;
    let own = || {
        let row = Row { number: 1, spent: d.proxy.own_limited(provider), quota: d.proxy.stats.quota(provider), name: None, email: None, plan: None, signed_out: false, trouble: None };
        rows(vec![row], None)
    };
    // Nothing known of any: how long they last isn't either.
    Some(pace_of(provider, per_day, accounts.map_or_else(own, <[_]>::to_vec), now)).filter(|p| p.known > 0)
}

fn pace_of(provider: &str, per_day: f64, mut accounts: Vec<AccountInfo>, now: u64) -> PaceInfo {
    // As they're tried: from the one chosen on, then from the top.
    let first = accounts.iter().position(|a| a.chosen).unwrap_or(0);
    accounts.rotate_left(first);
    accounts.retain(|a| !a.turned_off && !a.signed_out);
    let all = accounts.len();
    let known: Vec<Left> = accounts
        .iter()
        .filter_map(|a| match a.windows.iter().find(|w| w.hours() == Some(7 * 24)) {
            // Its week is over and none has begun here since.
            Some(w) if w.resets_at.is_some_and(|r| r <= now) => Some(Left { left: 1.0, resets_at: None }),
            Some(w) => Some(Left { left: (1.0 - f64::from(w.utilization)).max(0.0), resets_at: w.resets_at }),
            None => a.spent.then_some(Left { left: 0.0, resets_at: a.resets_at.or(a.retry_at) }),
        })
        .collect();
    let tenth = |x: f64| ((x * 10.0).round() / 10.0) as f32;
    PaceInfo {
        provider: provider.into(),
        per_day: tenth(per_day),
        left: tenth(known.iter().map(|a| a.left).sum()),
        known: known.len() as u32,
        unknown: (all - known.len()) as u32,
        // To ten minutes: the state is sent again when it changes.
        out_at: out_at(&known, per_day, now).map(|t| t / 600 * 600),
    }
}

/// The name typed, as kept: on one line, trimmed, at most 60 characters. `None` (no name of its
/// own) for nothing, or for what it'd be called anyway: "Account 3", which would go wrong once
/// the list is reordered, or its email, which follows its sign-in.
pub(crate) fn tidy(typed: &str, email: Option<&str>) -> anyhow::Result<Option<String>> {
    let one_line: String = typed.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let name = one_line.split_whitespace().collect::<Vec<_>>().join(" ");
    anyhow::ensure!(name.chars().count() <= 60, "keep the name to 60 characters");
    let numbered = name.strip_prefix("Account ").or_else(|| name.strip_prefix("account ")).is_some_and(|n| n.parse::<u32>().is_ok());
    let email = email.is_some_and(|e| e.eq_ignore_ascii_case(&name));
    Ok((!name.is_empty() && !numbered && !email).then_some(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// After a restart (the Mac's, a crash), what each account last said of its use is still known,
    /// as old as it is, without asking any of them; and a file dino can't read is nothing known.
    #[test]
    fn what_accounts_last_said_outlives_dinod() {
        let home = std::env::temp_dir().join(format!("dino-account-usage-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let now = crate::now_secs();
        let week = |used, seen_at| Quota { windows: vec![("7d".into(), Window { utilization: used, resets_at: Some(now + 86_400), status: None, seen_at })] };
        let before = Proxy::start(Default::default()).unwrap();
        before.stats.quotas.lock().unwrap().extend([("anthropic".to_string(), week(0.5, Some(now))), ("anthropic#account-1".to_string(), week(0.25, Some(now - 7200)))]);
        before.stats.orgs.lock().unwrap().insert("anthropic".into(), "org-1".into());
        before.stats.quotas.lock().unwrap().insert("chatgpt".into(), week(0.46, Some(now)));
        let me = || Some("me".to_string());
        let mut saved = Saved::default();
        let written = || std::fs::read_to_string(readings_file(&home)).unwrap();
        save_readings(&home, &before, &mut saved, me);
        let first = written();
        before.stats.quotas.lock().unwrap().insert("anthropic#account-2".into(), week(0.75, Some(now)));
        save_readings(&home, &before, &mut saved, me);
        assert_eq!(written(), first, "not every few seconds");
        // A minute on, Codex signed in as someone else who hasn't called yet.
        saved.at = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(61));
        save_readings(&home, &before, &mut saved, || Some("another".into()));
        assert_ne!(written(), first);

        let after = Proxy::start(Default::default()).unwrap();
        // Handed over by the dinod before, so newer than the file.
        after.stats.quotas.lock().unwrap().insert("anthropic#account-2".into(), week(0.8, Some(now)));
        restore_readings(&home, &after, me);
        let seen = |key: &str| after.stats.quota(key).map(|q| q.windows.into_iter().map(window).map(|w| (w.utilization, w.as_of)).collect::<Vec<_>>());
        assert_eq!(seen("anthropic"), Some(vec![(0.5, None)]));
        assert_eq!(seen("anthropic#account-1"), Some(vec![(0.25, Some(now - 7200))]));
        assert_eq!(seen("anthropic#account-2"), Some(vec![(0.8, None)]));
        assert_eq!(seen("chatgpt"), Some(vec![(0.46, None)]));
        assert_eq!(after.stats.org("anthropic").as_deref(), Some("org-1"));

        let other = Proxy::start(Default::default()).unwrap();
        restore_readings(&home, &other, || Some("another".into()));
        assert!(other.stats.quota("chatgpt").is_none(), "used by someone else");
        assert!(other.stats.quota("anthropic").is_some());

        // Its used-up windows handed over with the login changed meanwhile: still said as its own.
        let other = Proxy::start(Default::default()).unwrap();
        let handed = before.stats.quota("chatgpt").unwrap();
        other.stats.quotas.lock().unwrap().insert("chatgpt".into(), handed);
        let mut saved = restore_readings(&home, &other, || Some("another".into()));
        other.stats.quotas.lock().unwrap().insert("anthropic".into(), week(0.55, Some(now)));
        save_readings(&home, &other, &mut saved, || Some("another".into()));
        assert!(written().contains("\"own_codex\":\"me\"") && written().contains("0.55"), "{}", written());

        for broken in ["{\"quotas\": [1", "[]", "5", "{\"quotas\": [1], \"used\": 3}"] {
            std::fs::write(readings_file(&home), broken).unwrap();
            let other = Proxy::start(Default::default()).unwrap();
            restore_readings(&home, &other, me);
            assert!(other.stats.quotas.lock().unwrap().is_empty());
        }
        // No dinod writes such names, which would end this one at the next answer, or uses.
        let window = |used: &str, resets: &str| format!(r#"{{"utilization": {used}, "resets_at": {resets}, "status": null, "seen_at": null}}"#);
        let file = format!(r#"{{"quotas": {{"anthropic": {{"windows": [["7d", {}], ["7é", {}], ["5h", {}]]}}}}}}"#, window("0.5", "99999999999"), window("0.5", "99999999999"), window("1.0", "null"));
        std::fs::write(readings_file(&home), file).unwrap();
        let other = Proxy::start(Default::default()).unwrap();
        restore_readings(&home, &other, me);
        assert_eq!(other.stats.quota("anthropic").unwrap().windows.iter().map(|w| w.0.as_str()).collect::<Vec<_>>(), ["7d"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The accounts are counted as they're used: the one in use first, one whose week is over as
    /// whole, one dino can't use not at all, and one nothing is known of said as that.
    #[test]
    fn how_long_the_accounts_last() {
        let now = crate::now_secs();
        let day = 86_400;
        let row = |number, used: Option<(f32, u64)>, signed_out| Row {
            number,
            spent: None,
            quota: used.map(|(utilization, resets_at)| Quota { windows: vec![("7d".into(), Window { utilization, resets_at: Some(resets_at), status: None, seen_at: None })] }),
            name: None,
            email: None,
            plan: None,
            signed_out,
            trouble: None,
        };
        let list = vec![
            row(1, Some((1.0, now + 6 * day)), false),
            row(2, Some((0.5, now + 6 * day)), false),
            row(3, Some((0.9, now - day)), false),
            row(4, None, false),
            row(5, Some((0.0, now + day)), true),
        ];
        let p = pace_of("anthropic", 0.5, rows(list, Some(2)), now);
        assert_eq!((p.left, p.known, p.unknown, p.per_day), (1.5, 3, 1, 0.5));
        assert_eq!(p.out_at, Some((now + 3 * day) / 600 * 600));
    }

    /// The one chosen goes first again once it's back, whichever answers meanwhile; and a week that's
    /// over is over though its five hours aren't.
    #[test]
    fn the_accounts_last_in_the_order_they_are_tried() {
        let now = crate::now_secs();
        let window = |name: &str, utilization, resets_at| (name.to_string(), Window { utilization, resets_at: Some(resets_at), status: None, seen_at: None });
        let row = |number, windows| Row { number, spent: None, quota: Some(Quota { windows }), name: None, email: None, plan: None, signed_out: false, trouble: None };
        let day = 86_400;
        let spent = |at| dino_proxy::fallback::Limited { name: String::new(), kind: Kind::Quota, said: String::new(), resets_at: Some(at), retry_at: at, model: None };
        let first = Row { spent: Some(spent(now + day / 2)), ..row(1, vec![window("7d", 1.0, now + day / 2)]) };
        let list = rows(vec![first, row(2, vec![window("7d", 0.1, now + 2 * day)])], Some(1));
        assert!(list[1].answering && list[0].chosen);
        // 2 for half a day, 1 for two days, 2 (whole again) for two.
        assert_eq!(pace_of("anthropic", 0.5, list, now).out_at, Some((now + 9 * day / 2) / 600 * 600));
        let list = rows(vec![row(1, vec![window("5h", 0.9, now + 600), window("7d", 0.9, now - 600)])], None);
        assert_eq!(pace_of("anthropic", 0.5, list, now).left, 1.0);
    }

    /// An account whose week was used up when last heard from is at its limit until it resets, though
    /// no call was refused since, the answering one too (its 5h window, say); not once that reset
    /// has passed, nor by one model's window. A reading over an hour old says when it was.
    #[test]
    fn an_account_used_up_when_last_heard_from_is_at_its_limit_until_its_reset() {
        let now = crate::now_secs();
        let window = |used: f32, resets: u64, seen: u64| serde_json::json!({ "utilization": used, "resets_at": resets, "status": null, "seen_at": seen });
        let row = |number, windows: serde_json::Value| {
            let quota = serde_json::from_value(serde_json::json!({ "windows": windows })).unwrap();
            Row { number, spent: None, quota: Some(quota), name: None, email: None, plan: None, signed_out: false, trouble: None }
        };
        let list = rows(
            vec![
                row(1, serde_json::json!([["5h", window(1.0, now + 60, now - 10)], ["7d", window(0.4, now + 900, now - 10)]])),
                row(2, serde_json::json!([["7d", window(1.0, now + 900, now - 7200)]])),
                row(3, serde_json::json!([["7d", window(1.0, now - 2 * 86400, now - 3 * 86400)]])),
                row(4, serde_json::json!([["7d", window(0.3, now + 900, now)], ["7d_oi", window(1.0, now + 900, now)]])),
            ],
            None,
        );
        let said: Vec<_> = list.iter().map(|a| (a.answering, a.spent, a.resets_at)).collect();
        assert_eq!(said, [(true, true, Some(now + 60)), (false, true, Some(now + 900)), (false, false, None), (false, false, None)]);
        assert_eq!((list[0].windows[0].as_of, list[1].windows[0].as_of), (None, Some(now - 7200)));
        // Its week, while it runs; one that reset since says so.
        assert_eq!(list[2].week(now).map(|(w, holds)| (w.resets_at, holds)), Some((Some(now - 2 * 86400), false)));
        assert_eq!(list[3].week(now).map(|(w, holds)| (w.utilization, holds)), Some((0.3, true)));
    }
}
