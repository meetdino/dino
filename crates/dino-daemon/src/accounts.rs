//! What every provider's list of accounts shares: each account as it stands (which one answers
//! now, which are spent and until when, their windows), and the names the user gives them. Where
//! each provider keeps its accounts and how it signs in to them is its own (`claude_accounts`).

use dino_core::ipc::{AccountInfo, WindowInfo};
use dino_proxy::fallback::{Kind, Limited};
use dino_proxy::{Quota, Window};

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
