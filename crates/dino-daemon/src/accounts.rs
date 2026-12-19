//! What every provider's list of accounts shares: each account as it stands (which one answers
//! now, which are spent and until when, their windows), and the names the user gives them. Where
//! each provider keeps its accounts and how it signs in to them is its own (`claude_accounts`).

use dino_core::ipc::{AccountInfo, WindowInfo};
use dino_proxy::Quota;
use dino_proxy::fallback::{Kind, Limited};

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

/// Each account as it stands, in list order: the first that isn't spent answers, tried from
/// `first` (else the top of the list) on, then from the top.
pub(crate) fn rows(accounts: Vec<Row>, first: Option<u32>) -> Vec<AccountInfo> {
    let first = first.filter(|c| accounts.iter().any(|a| a.number == *c)).or(accounts.first().map(|a| a.number)).unwrap_or(1);
    let at = accounts.iter().position(|a| a.number == first).unwrap_or(0);
    // One at the limit of one model alone still answers its others (see `Limited::model`).
    let answering = accounts[at..].iter().chain(&accounts[..at]).find(|a| a.spent.as_ref().is_none_or(|l| l.model.is_some()) && !a.signed_out).map(|a| a.number);
    accounts
        .into_iter()
        .map(|a| AccountInfo {
            name: a.name,
            email: a.email,
            plan: a.plan,
            number: a.number,
            answering: Some(a.number) == answering,
            chosen: a.number == first,
            spent: a.spent.as_ref().is_some_and(|l| l.model.is_none()) && a.trouble.is_none(),
            model_limit: a.spent.as_ref().and_then(|l| l.model.clone()),
            turned_off: a.spent.as_ref().is_some_and(|l| l.kind == Kind::TurnedOff),
            resets_at: a.spent.as_ref().and_then(|l| l.resets_at),
            retry_at: a.spent.as_ref().map(|l| l.retry_at),
            signed_out: a.signed_out,
            trouble: a.trouble,
            windows: a.quota.map(|q| q.windows.into_iter().map(|(name, w)| WindowInfo { name, utilization: w.utilization, resets_at: w.resets_at }).collect()).unwrap_or_default(),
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
