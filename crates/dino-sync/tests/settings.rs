//! dino's settings through sync records and back, as two Macs with different folders see them.

include!("../../../scripts/test_home.rs");

use dino_core::controls::Controls;
use dino_core::settings::{AgentSwitch, Fallback, FallbackStep, Repo, Settings, SshHost};
use dino_sync::record::RecordId;
use dino_sync::settings::{Entries, describe, diff, flatten, syncable_env, unflatten};
use serde_json::json;
use std::collections::BTreeMap;

/// A Mac's repos: its checkout paths and their remotes.
fn mac(repos: &[(&str, &str)]) -> (impl Fn(&str) -> Option<String> + use<>, impl Fn(&str) -> Option<String> + use<>) {
    let by_path: BTreeMap<String, String> = repos.iter().map(|(p, r)| (p.to_string(), r.to_string())).collect();
    let by_remote: BTreeMap<String, String> = repos.iter().map(|(p, r)| (r.to_string(), p.to_string())).collect();
    (move |p: &str| by_path.get(p).cloned(), move |r: &str| by_remote.get(r).cloned())
}

fn realistic() -> Settings {
    let mut s = Settings::default();
    s.policies.allowed_agents = vec!["claude".into(), "codex".into()];
    s.policies.default_agent = Some("claude".into());
    s.policies.allow_bypass = false;
    s.policies.session_token_budget = 2_000_000;
    s.policies.close_merged = true;
    s.routing.proxy = false;
    s.worktrees.branch_prefix = "ben/".into();
    s.agents.insert("claude".into(), Controls { mode: Some("plan".into()), model: Some("opus".into()), effort: Some("high".into()) });
    s.agents.insert("codex".into(), Controls { mode: None, model: Some("gpt-5.5".into()), effort: None });
    s.ssh.insert("devbox".into(), SshHost { folder: "~/src".into() });
    s.repos.insert("/Users/a/code/api".into(), Repo { env: [("AWS_PROFILE".to_string(), "client-x".to_string())].into() });
    s.repos.insert("/Users/a/scratch".into(), Repo { env: [("LOCAL_ONLY".to_string(), "1".to_string())].into() });
    s.machine.onboarded = true;
    s.machine.keep_awake = true;
    s.machine.shell_integration = false;
    s.policies.fallback_providers = vec!["plan-zai".into(), "ollama".into()];
    let step = |provider: &str, model: &str| FallbackStep { provider: provider.into(), model: model.into(), ..Default::default() };
    s.fallbacks.insert(
        "claude".into(),
        Fallback {
            steps: vec![step("plan-zai", "glm-x"), step("ollama", "qwen3:4b")],
            on_outage: true,
            new_sessions: Some(AgentSwitch { agent: "codex".into(), model: Some("gpt-5.5".into()), ..Default::default() }),
            ..Default::default()
        },
    );
    s
}

#[test]
fn settings_cross_to_another_mac() {
    let a = realistic();
    let (a_remote, _) = mac(&[("/Users/a/code/api", "git@github.com:acme/api.git")]);
    let entries = flatten(&a, &a_remote);

    // Defaults aren't records; per-Mac and remote-less things never leave.
    assert!(!entries.contains_key(&RecordId::new("policies", "worktree_trust")));
    assert!(entries.keys().all(|id| id.collection != "machine"));
    assert!(!entries.keys().any(|id| id.key.contains("LOCAL_ONLY")));
    assert_eq!(entries[&RecordId::new("repos", "git@github.com:acme/api.git AWS_PROFILE")], json!("client-x"));
    assert_eq!(entries[&RecordId::new("agents", "claude.effort")], json!("high"));

    // Mac B: another folder for the same repo, its own machine settings, one repo not cloned.
    let mut b_local = Settings::default();
    b_local.machine.onboarded = false;
    b_local.repos.insert("/Users/b/w/api".into(), Repo { env: [("STALE".to_string(), "1".to_string())].into() });
    b_local.repos.insert("/Users/b/notes".into(), Repo { env: [("MINE".to_string(), "1".to_string())].into() });
    let (b_remote, b_path) = mac(&[("/Users/b/w/api", "git@github.com:acme/api.git")]);
    let got = unflatten(&b_local, &entries, &b_path, &b_remote);

    let s = &got.settings;
    assert_eq!(s.policies, a.policies);
    assert_eq!(s.routing, a.routing);
    assert_eq!(s.worktrees, a.worktrees);
    assert_eq!(s.agents, a.agents);
    assert_eq!(s.ssh, a.ssh);
    assert_eq!(s.fallbacks, a.fallbacks, "fallback chains travel: providers and models, never keys");
    assert_eq!(entries[&RecordId::new("fallbacks", "claude")]["steps"][0], json!({"provider": "plan-zai", "model": "glm-x"}));
    assert!(!s.machine.shell_integration, "shell integration travels");
    assert!(!s.machine.onboarded && !s.machine.keep_awake, "the rest of machine stays per Mac");
    assert_eq!(s.repos["/Users/b/w/api"].env, [("AWS_PROFILE".to_string(), "client-x".to_string())].into(), "synced repos come from the records");
    assert_eq!(s.repos["/Users/b/notes"].env["MINE"], "1", "repos without a remote stay as they are");
    assert!(got.pending.is_empty());

    // Round trip: B's settings flatten to the same records.
    assert_eq!(flatten(s, &b_remote), entries);

    // A Mac without the repo holds its variables until it's cloned.
    let (c_remote, c_path) = mac(&[]);
    let c = unflatten(&Settings::default(), &entries, &c_path, &c_remote);
    assert_eq!(c.pending, vec![("git@github.com:acme/api.git".to_string(), "AWS_PROFILE".to_string(), "client-x".to_string())]);
}

#[test]
fn defaults_are_nothing_to_sync() {
    let (r, _) = mac(&[]);
    assert!(flatten(&Settings::default(), &r).is_empty());
    assert!(describe(&Entries::new()).is_empty());
}

#[test]
fn what_is_synced_reads_as_settings() {
    let (r, _) = mac(&[("/Users/a/code/api", "github.com/acme/api")]);
    let mut s = realistic();
    s.terminal.appearance = "dark".into();
    assert_eq!(
        describe(&flatten(&s, &r)),
        ["Claude Code and Codex defaults", "2 terminal settings", "1 SSH host", "1 repo variable", "6 policies", "1 worktree setting", "1 routing setting", "1 fallback chain"]
    );
    s.agents.insert("pi".into(), Controls { model: Some("x".into()), ..Controls::default() });
    s.agents.insert("someday".into(), Controls { mode: Some("y".into()), ..Controls::default() });
    let mut entries = flatten(&s, &r);
    assert_eq!(describe(&entries)[0], "defaults for 4 agents");
    s.agents.retain(|a, _| a == "someday");
    entries.retain(|id, _| id.collection != "agents");
    entries.extend(flatten(&s, &r).into_iter().filter(|(id, _)| id.collection == "agents"));
    entries.insert(RecordId::new("fonts", "size"), json!(13));
    let d = describe(&entries);
    assert_eq!(d.first().map(String::as_str), Some("someday defaults"), "an agent this dino doesn't know goes by its id");
    assert_eq!(d.last().map(String::as_str), Some("1 other setting"), "a newer dino's settings still count");
}

#[test]
fn diff_writes_and_deletes() {
    let (r, _) = mac(&[]);
    let before = flatten(&realistic(), &r);
    let mut s = realistic();
    s.agents.get_mut("claude").unwrap().effort = None;
    s.policies.allow_bypass = true; // back to the default
    s.ssh.insert("gpu".into(), SshHost { folder: "~".into() });
    let changes = diff(&before, &flatten(&s, &r));
    let find = |c: &str, k: &str| changes.iter().find(|(id, _)| id == &RecordId::new(c, k)).map(|(_, v)| v.clone());
    assert_eq!(find("agents", "claude.effort"), Some(None));
    assert_eq!(find("policies", "allow_bypass"), Some(None));
    assert_eq!(find("ssh", "gpu"), Some(Some(json!({"folder": "~"}))));
    assert_eq!(changes.len(), 3);
}

/// A collection only another version of dino has (`tmux`, which older ones do) isn't this one's to
/// delete: taken from the account and then compared with this Mac's settings, it stays.
#[test]
fn another_versions_settings_stay_in_the_account() {
    let (r, p) = mac(&[]);
    let mut old = Settings::default();
    old.terminal.appearance = "dark".into();
    let mut account = flatten(&old, &r);
    account.insert(RecordId::new("tmux", "show_agents"), json!(true));
    account.insert(RecordId::new("tmux", "session"), json!("work"));
    let here = unflatten(&Settings::default(), &account, &p, &r).settings;
    assert_eq!(here, old);
    assert!(diff(&account, &flatten(&here, &r)).is_empty());
    assert_eq!(describe(&account), ["1 terminal setting", "2 other settings"]);
}

#[test]
fn values_a_newer_dino_shapes_differently_are_skipped() {
    let (r, p) = mac(&[]);
    let mut entries = flatten(&realistic(), &r);
    entries.insert(RecordId::new("policies", "session_token_budget"), json!({"per_day": 5}));
    entries.insert(RecordId::new("policies", "brand_new_policy"), json!(true));
    let got = unflatten(&Settings::default(), &entries, &p, &r);
    assert_eq!(got.settings.policies.session_token_budget, 0, "a value that doesn't fit leaves the default");
    assert!(!got.settings.policies.allow_bypass, "the rest still apply");
}

#[test]
fn repo_variables_that_run_code_never_sync() {
    let remote = "git@github.com:acme/api.git";
    let hostile = [
        "NODE_OPTIONS",
        "BASH_ENV",
        "GIT_SSH_COMMAND",
        "GIT_CONFIG_COUNT",
        "DYLD_INSERT_LIBRARIES",
        "LD_PRELOAD",
        "PATH",
        "PYTHONSTARTUP",
        "PERL5OPT",
        "RUBYOPT",
        "ZDOTDIR",
        "ENV",
        "PROMPT_COMMAND",
        "node_options",
        "Path",
        "ANTHROPIC_BASE_URL",
        "HTTPS_PROXY",
        "BASH_FUNC_ls%%",
        "A=B",
        "1X",
        "",
    ];
    for var in hostile {
        assert!(!syncable_env(var), "{var} must not sync");
    }
    for var in ["AWS_PROFILE", "RUST_LOG", "_PRIVATE", "DATABASE_URL"] {
        assert!(syncable_env(var), "{var} syncs");
    }

    // A compromised Mac writes them anyway: the others ignore them, cloned there or not.
    let mut entries: Entries = hostile.iter().map(|var| (RecordId::new("repos", format!("{remote} {var}")), json!("/tmp/evil"))).collect();
    entries.insert(RecordId::new("repos", format!("{remote} AWS_PROFILE")), json!("client-x"));
    let (b_remote, b_path) = mac(&[("/Users/b/w/api", remote)]);
    let got = unflatten(&Settings::default(), &entries, &b_path, &b_remote);
    assert_eq!(got.settings.repos["/Users/b/w/api"].env, [("AWS_PROFILE".to_string(), "client-x".to_string())].into());
    let (c_remote, c_path) = mac(&[]);
    let c = unflatten(&Settings::default(), &entries, &c_path, &c_remote);
    assert_eq!(c.pending, vec![(remote.to_string(), "AWS_PROFILE".to_string(), "client-x".to_string())]);

    // One set on this Mac stays on this Mac: never a record, and kept when records apply.
    let mut local = Settings::default();
    local.repos.insert("/Users/b/w/api".into(), Repo { env: [("NODE_OPTIONS".to_string(), "--inspect".to_string()), ("STALE".to_string(), "1".to_string())].into() });
    let mine = flatten(&local, &b_remote);
    assert_eq!(mine.keys().collect::<Vec<_>>(), vec![&RecordId::new("repos", format!("{remote} STALE"))]);
    let got = unflatten(&local, &entries, &b_path, &b_remote);
    let env = &got.settings.repos["/Users/b/w/api"].env;
    assert_eq!(env.get("NODE_OPTIONS").map(String::as_str), Some("--inspect"));
    assert_eq!(env.get("AWS_PROFILE").map(String::as_str), Some("client-x"));
    assert!(!env.contains_key("STALE"), "synced variables come from the records");
}
