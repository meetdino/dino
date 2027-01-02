//! Codex's other ChatGPT accounts in dinod. Account 1 is the login Codex has itself (`codex login`,
//! in its own home); each other is a Codex home of dinod's, `codex-accounts/<id>/` in dino's
//! config folder, where Codex itself signs in and keeps the tokens fresh: dinod runs Codex's own
//! `codex app-server` there and asks it (`account/login/start`, `account/read`), and never calls
//! OpenAI itself. The proxy signs Codex's calls with one of them when Codex's own login is at its
//! limit, or when the user chose it to go first (see `dino_proxy::accounts`).
//!
//! The folders never move: the order the user sees, the names they gave, and so "account 3", are in
//! `codex-accounts.json` beside them, by each folder's id. The one chosen to go first is
//! `machine.codex_account`, by its number, as `claude_account` is for Claude.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dino_core::ipc::{AccountInfo, AccountLoginInfo, AccountsInfo};
use dino_core::settings::Settings;
use dino_proxy::accounts::{Spare, codex_key, codex_sign};
use serde_json::{Value, json};

use crate::Daemon;
use crate::accounts::{self, Row, tidy};

/// How long the user has to sign in.
const SIGN_IN_WITHIN: Duration = Duration::from_secs(10 * 60);
/// How long Codex's server has to answer anything else.
const ANSWER_WITHIN: Duration = Duration::from_secs(60);

fn root() -> PathBuf {
    dino_core::config_dir().join("codex-accounts")
}

fn list_file() -> PathBuf {
    dino_core::config_dir().join("codex-accounts.json")
}

/// The order and names, as kept: each account by its folder's id, Codex's own login by "own".
#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
struct Kept {
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    names: HashMap<String, String>,
}

// The accounts' one owner: which accounts there are, in what order and under what names. Every
// change to the account folders and to codex-accounts.json is made here, under one lock, and
// nothing else makes or deletes an account folder. Codex never runs in an account's folder: it
// signs in, and renews a login, in a dot folder of its own (`workspace`), which isn't an account,
// and what it brings back is moved in here (`add`, `renewed`). No child process and no network
// call is made under the lock.

static OWNER: Mutex<()> = Mutex::new(());

fn owner() -> std::sync::MutexGuard<'static, ()> {
    OWNER.lock().unwrap_or_else(|e| e.into_inner())
}

fn kept_now() -> Kept {
    std::fs::read(list_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn keep_now(k: &Kept) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = list_file();
    let tmp = path.with_extension("tmp");
    std::fs::create_dir_all(dino_core::config_dir())?;
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?.write_all(&serde_json::to_vec_pretty(k)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

fn ids_now() -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(root())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().to_str().map(String::from))
        .filter(|n| !n.starts_with('.'))
        .collect();
    found.sort();
    let mut out: Vec<String> = kept_now().order.into_iter().filter(|id| found.contains(id)).collect();
    out.extend(found.into_iter().filter(|id| !out.contains(id)).collect::<Vec<_>>());
    out
}

fn kept() -> Kept {
    let _o = owner();
    kept_now()
}

/// Each account's folder id, in the order they're tried after Codex's own: as kept, then any
/// folder not listed yet. A dot folder (a sign-in or a renewal under way, one being removed) isn't
/// an account.
fn ids() -> Vec<String> {
    let _o = owner();
    ids_now()
}

/// Account `n`'s folder id (2 on).
fn id_of(n: u32) -> Option<String> {
    ids().into_iter().nth((n as usize).checked_sub(2)?)
}

/// Change the order and names (`change` is shown them and the accounts there are), and the chosen
/// account with them, as one.
fn change<T>(change: impl FnOnce(&mut Kept, &[String]) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let _o = owner();
    let mut k = kept_now();
    let ids = ids_now();
    let r = change(&mut k, &ids)?;
    keep_now(&k)?;
    Ok(r)
}

/// A dot folder of its own for Codex to work in, only its user's (0700): a sign-in, or a login
/// being renewed.
fn workspace(what: &str) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    static N: AtomicU64 = AtomicU64::new(1);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(root())?;
    let dir = root().join(format!(".{what}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

/// What a sign-in made: account `n`, its folder `id`; `again` when it was one here already, its
/// login replaced.
struct Added {
    n: u32,
    id: String,
    again: bool,
}

/// The login Codex signed in to in `staged`, made an account: a new one at the end of the list, or,
/// for one that's here already (its sign-in had stopped working, say), that one's login replaced,
/// its name and place kept. Codex's own login isn't added.
fn add(staged: &Path, login: &Login) -> Result<Added, Failed> {
    let _o = owner();
    if own().is_some_and(|o| same(&o, login)) {
        return Err(Failed { said: format!("That's {}, the one Codex is signed in with. Switch to another ChatGPT account in your browser, then try again.", label_now(1)), duplicate: Some(1) });
    }
    let ids = ids_now();
    for (i, other) in ids.iter().enumerate() {
        if read_login(&root().join(other)).is_some_and(|o| same(&o, login)) {
            std::fs::rename(staged.join("auth.json"), root().join(other).join("auth.json")).map_err(anyhow::Error::from)?;
            return Ok(Added { n: i as u32 + 2, id: other.clone(), again: true });
        }
    }
    let id = random_id();
    std::fs::rename(staged, root().join(&id)).map_err(anyhow::Error::from)?;
    let mut k = kept_now();
    k.order = ids;
    k.order.push(id.clone());
    keep_now(&k)?;
    Ok(Added { n: k.order.len() as u32 + 1, id, again: false })
}

/// The login of account `id` renewed in `staged`: moved in, while the account is still here and its
/// login is still the one the renewal started from (`before`). Whether it was.
fn renewed(id: &str, before: &[u8], staged: &Path) -> bool {
    let _o = owner();
    let file = root().join(id).join("auth.json");
    std::fs::read(&file).is_ok_and(|now| now == before) && std::fs::rename(staged.join("auth.json"), &file).is_ok()
}

/// Forget account `id`: out of the list first (its folder becomes a dot folder, no account), its
/// place, its name and the choice of it with it; then its folder, Codex's sign-in in it and all.
fn remove(id: &str) -> anyhow::Result<()> {
    static N: AtomicU64 = AtomicU64::new(1);
    let gone = root().join(format!(".removed-{id}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    {
        let _o = owner();
        let ids = ids_now();
        let n = ids.iter().position(|o| o == id).ok_or_else(|| anyhow::anyhow!("that account isn't here"))? as u32 + 2;
        std::fs::rename(root().join(id), &gone)?;
        let mut k = kept_now();
        k.order = ids.into_iter().filter(|o| o != id).collect();
        k.names.remove(id);
        keep_now(&k)?;
        // The chosen one gone: Codex's own login again; one after it moves up a number.
        match chosen() {
            Some(c) if c == n => choose(None)?,
            Some(c) if c > n => choose(Some(c - 1))?,
            _ => {}
        }
    }
    std::fs::remove_dir_all(gone)?;
    Ok(())
}

/// At dinod's start: what a dinod that stopped meanwhile left (a sign-in, a renewal, a removal
/// under way: dot folders, never accounts) goes.
fn sweep() {
    let _o = owner();
    for e in std::fs::read_dir(root()).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with('.') && e.path().is_dir() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// A Codex login, as its `auth.json` has it. This is dino's reading of a file Codex doesn't
/// document: its top level (`auth_mode`, `tokens`) is known; inside `tokens`, `access_token`,
/// `account_id` and `id_token`, and the email and ChatGPT account in the tokens' claims, are as
/// Codex 0.177 is understood to write them, not confirmed with a real login. Never more than this
/// leaves the file.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Login {
    pub access: String,
    /// The ChatGPT account (workspace) it's for, which Codex sends with its token.
    pub account_id: Option<String>,
    pub email: Option<String>,
    /// When the access token stops working (unix seconds), if it says.
    pub expires_at: Option<u64>,
}

/// The login in Codex home `home`: `None` when there's none, or it's an API key.
pub(crate) fn read_login(home: &Path) -> Option<Login> {
    let v: Value = serde_json::from_slice(&std::fs::read(home.join("auth.json")).ok()?).ok()?;
    if v["auth_mode"].as_str().is_some_and(|m| m != "chatgpt") {
        return None;
    }
    let t = &v["tokens"];
    let access = t["access_token"].as_str().filter(|a| !a.is_empty())?.to_string();
    let id = t["id_token"].as_str().and_then(claims).unwrap_or(Value::Null);
    let at = claims(&access).unwrap_or(Value::Null);
    let auth = |c: &Value| c["https://api.openai.com/auth"]["chatgpt_account_id"].as_str().map(String::from);
    let account_id = t["account_id"].as_str().filter(|a| !a.is_empty()).map(String::from).or_else(|| auth(&id)).or_else(|| auth(&at));
    let email = id["email"].as_str().or(at["https://api.openai.com/profile"]["email"].as_str()).map(String::from);
    Some(Login { access, account_id, email, expires_at: at["exp"].as_u64() })
}

/// A JWT's claims, unchecked: only to read whose it is and until when.
fn claims(jwt: &str) -> Option<Value> {
    use base64::Engine;
    let payload = jwt.split('.').nth(1)?;
    serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?).ok()
}

/// The same login: the same person, in the same ChatGPT account (a team's members share its
/// account, each with limits of their own).
fn same(a: &Login, b: &Login) -> bool {
    match (&a.account_id, &b.account_id) {
        (Some(x), Some(y)) => x == y && a.email == b.email,
        _ => a.email.is_some() && a.email == b.email,
    }
}

/// Codex's own login (account 1), as its home has it.
fn own() -> Option<Login> {
    read_login(&dino_core::models::codex_home())
}

/// Tells Codex's own login from another, without saying whose it is.
pub(crate) fn own_id() -> Option<String> {
    let login = own()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&(login.account_id, login.email), &mut h);
    Some(format!("{:016x}", std::hash::Hasher::finish(&h)))
}

/// What account `n` is called: the name given, else its email; `None` for "Account <n>".
fn name(n: u32, id: Option<&str>, login: Option<&Login>) -> Option<String> {
    name_in(&kept(), n, id, login)
}

fn name_in(k: &Kept, n: u32, id: Option<&str>, login: Option<&Login>) -> Option<String> {
    let given = if n == 1 { k.names.get("own") } else { id.and_then(|id| k.names.get(id)) };
    given.cloned().or_else(|| login.and_then(|l| l.email.clone()))
}

/// For the proxy: each account dinod holds that's signed in, in order, as a call takes it.
pub(crate) fn proxy_accounts() -> Vec<Spare> {
    ids()
        .into_iter()
        .enumerate()
        .filter_map(|(i, id)| {
            let n = i as u32 + 2;
            let login = read_login(&root().join(&id))?;
            let name = name(n, Some(&id), Some(&login)).unwrap_or_else(|| format!("ChatGPT account {n}"));
            Some(Spare { n, key: codex_key(&id), name, sign: codex_sign(&login.access, login.account_id.as_deref()) })
        })
        .collect()
}

/// The account chosen to go first, by its key, for the proxy: `None` for Codex's own login.
pub(crate) fn chosen_key() -> Option<String> {
    chosen().and_then(id_of).map(|id| codex_key(&id))
}

/// The proxy, told what the accounts are now.
pub(crate) fn changed(d: &Daemon) {
    d.proxy.set_codex_accounts(proxy_accounts(), chosen_key());
}

// The chosen account.

fn chosen() -> Option<u32> {
    Settings::load().machine.codex_account.filter(|n| *n != 1)
}

fn choose(n: Option<u32>) -> anyhow::Result<()> {
    let mut s = Settings::load();
    let n = n.filter(|n| *n != 1);
    if s.machine.codex_account != n {
        s.machine.codex_account = n;
        s.save()?;
    }
    Ok(())
}

/// `s`, a client's whole settings document, with the chosen account as settings.toml has it: only
/// `use` changes it, never a client that doesn't know it or holds a stale copy.
pub(crate) fn with_chosen(mut s: Settings) -> Settings {
    s.machine.codex_account = Settings::load().machine.codex_account;
    s
}

// What the user asks.

pub(crate) fn serve(d: &Arc<Daemon>, action: &str, value: Option<String>, account: Option<u32>, order: Vec<u32>) -> anyhow::Result<AccountsInfo> {
    match action {
        "status" => {}
        "login" | "add" => {
            let codex = dino_core::which("codex").ok_or_else(|| anyhow::anyhow!("Codex isn't installed: install it first (Settings → Agents)"))?;
            let d2 = d.clone();
            login(&codex, move |id| {
                // Signed in to again: what its old sign-in was refused no longer holds.
                d2.proxy.signed_in(&codex_key(id));
                changed(&d2);
            })?;
        }
        "login_cancel" => cancel(),
        // Try switching without a real limit: account `account` treated as spent for `value`
        // minutes (see `Proxy::spend`). Only in a dinod started for that.
        "spend" => {
            anyhow::ensure!(std::env::var("DINO_TEST_LIMITS").is_ok_and(|v| v == "1"), "only a dinod started with DINO_TEST_LIMITS=1 treats an account as spent on request");
            let n = account.ok_or_else(|| anyhow::anyhow!("which account?"))?;
            let minutes: u64 = value.as_deref().unwrap_or("5").parse().map_err(|_| anyhow::anyhow!("for how many minutes?"))?;
            let key = if n == 1 { None } else { Some(codex_key(&id_of(n).ok_or_else(|| anyhow::anyhow!("there's no Account {n}"))?)) };
            d.proxy.spend(key.as_deref(), crate::now_secs() + minutes * 60);
        }
        "rename" => {
            let n = account.ok_or_else(|| anyhow::anyhow!("which account?"))?;
            let id = if n == 1 { None } else { Some(id_of(n).ok_or_else(|| anyhow::anyhow!("there's no Account {n} to rename"))?) };
            let email = if n == 1 { own() } else { id.as_deref().and_then(|id| read_login(&root().join(id))) }.and_then(|l| l.email);
            let name = tidy(value.as_deref().unwrap_or_default(), email.as_deref())?;
            let key = id.unwrap_or_else(|| "own".into());
            change(|k, ids| {
                anyhow::ensure!(key == "own" || ids.contains(&key), "there's no Account {n} to rename");
                match name {
                    Some(name) => k.names.insert(key, name),
                    None => k.names.remove(&key),
                };
                Ok(())
            })?;
            changed(d);
        }
        "remove" => {
            let n = account.ok_or_else(|| anyhow::anyhow!("which account?"))?;
            let id = id_of(n).ok_or_else(|| anyhow::anyhow!("there's no Account {n}"))?;
            remove(&id)?;
            changed(d);
        }
        "order" => {
            change(|k, have| {
                let numbers: Vec<u32> = (2..have.len() as u32 + 2).collect();
                let mut asked = order.clone();
                asked.sort();
                anyhow::ensure!(asked == numbers, "your accounts changed in the meantime; try again");
                k.order = order.iter().map(|n| have[*n as usize - 2].clone()).collect();
                // The chosen one stays chosen, under the number it moved to.
                if let Some(c) = chosen()
                    && let Some(at) = order.iter().position(|n| *n == c)
                {
                    choose(Some(at as u32 + 2))?;
                }
                Ok(())
            })?;
            changed(d);
        }
        "use" => {
            let n = account.unwrap_or(1);
            let _o = owner();
            if n != 1 {
                anyhow::ensure!(ids_now().len() + 1 >= n as usize, "there's no Account {n}");
                anyhow::ensure!(Settings::load().routing.proxy, "Codex's calls go through dino only with Route agent traffic through dino on (Settings → Providers): turn it on to choose an account");
            }
            choose(Some(n))?;
            drop(_o);
            changed(d);
        }
        _ => anyhow::bail!("unknown action {action}"),
    }
    Ok(info(d))
}

pub(crate) fn info(d: &Daemon) -> AccountsInfo {
    AccountsInfo { accounts: rows(d), login: shown(), ..Default::default() }
}

/// For the state: every account with its windows, once there's more than one.
pub(crate) fn now(d: &Daemon) -> Option<Vec<AccountInfo>> {
    d.proxy.codex_accounts_now()?;
    Some(rows(d))
}

/// Each account as it stands: Codex's own login first, then the others in order, as calls last
/// found them.
fn rows(d: &Daemon) -> Vec<AccountInfo> {
    let own = own();
    let mut out = vec![Row {
        number: 1,
        spent: d.proxy.own_limited("chatgpt"),
        quota: d.proxy.stats.quota("chatgpt"),
        name: name(1, None, own.as_ref()),
        email: own.and_then(|l| l.email),
        plan: None,
        signed_out: false,
        trouble: None,
    }];
    for (i, id) in ids().into_iter().enumerate() {
        let n = i as u32 + 2;
        let login = read_login(&root().join(&id));
        let key = codex_key(&id);
        let spent = d.proxy.stats.limited(&key);
        // As the proxy has it, which signs with it only while it isn't (see
        // `dino_proxy::accounts::refused`, `Proxy::signed_out`); or there's no login to sign with.
        let signed_out = spent.as_ref().is_some_and(|l| l.kind == dino_proxy::fallback::Kind::SignedOut) || login.is_none();
        let spent = spent.filter(|_| !signed_out);
        // It answered with an error, not an answer: what, until it's tried again.
        let trouble = spent.as_ref().filter(|l| l.kind == dino_proxy::fallback::Kind::Outage).map(|l| l.said.clone());
        out.push(Row { number: n, spent, quota: d.proxy.stats.quota(&key), name: name(n, Some(&id), login.as_ref()), email: login.and_then(|l| l.email), plan: None, signed_out, trouble });
    }
    accounts::rows(out, chosen().or(Some(1)))
}

/// Account `id` as dino says it, wherever it is in the list.
fn label_of(id: &str) -> String {
    let _o = owner();
    ids_now().iter().position(|o| o == id).map_or_else(|| "ChatGPT account".into(), |at| label_now(at as u32 + 2))
}

/// As dino says it: "Work", "you@example.com", "Account 3".
pub(crate) fn label(n: u32) -> String {
    let _o = owner();
    label_now(n)
}

/// `label`, the owner's lock held.
fn label_now(n: u32) -> String {
    let id = if n == 1 { None } else { ids_now().into_iter().nth(n as usize - 2) };
    let login = if n == 1 { own() } else { id.as_deref().and_then(|id| read_login(&root().join(id))) };
    dino_core::ipc::account_label(n, name_in(&kept_now(), n, id.as_deref(), login.as_ref()).as_deref())
}

// Codex's own server, which signs in and keeps a login fresh.

/// `codex app-server` on Codex home `home`: requests out, its answers and notices back, one JSON
/// message a line. Stopped when dropped.
struct Server {
    child: Child,
    input: ChildStdin,
    lines: Receiver<Value>,
    next: u64,
    /// Notices that came while waiting for an answer.
    notices: Vec<Value>,
}

impl Server {
    /// In Codex home `home`, which is there already: never made here.
    fn start(codex: &Path, home: &Path) -> anyhow::Result<Server> {
        anyhow::ensure!(home.is_dir(), "{} isn't there", home.display());
        let mut cmd = Command::new(codex);
        cmd.arg("app-server").env("CODEX_HOME", home).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        // Its own login only: no key from dinod's environment stands in for it.
        for k in ["OPENAI_API_KEY", "CODEX_API_KEY", "OPENAI_BASE_URL"] {
            cmd.env_remove(k);
        }
        let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("couldn't start Codex ({e})"))?;
        let input = child.stdin.take().ok_or_else(|| anyhow::anyhow!("Codex took no input"))?;
        let out = child.stdout.take().ok_or_else(|| anyhow::anyhow!("Codex gave no output"))?;
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("codex-app-server".into()).spawn(move || {
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    return;
                }
            }
        })?;
        let mut s = Server { child, input, lines, next: 1, notices: vec![] };
        s.call("initialize", json!({"clientInfo": {"name": "dino", "version": env!("CARGO_PKG_VERSION")}}), ANSWER_WITHIN)?;
        s.send(&json!({"method": "initialized"}))?;
        Ok(s)
    }

    fn send(&mut self, v: &Value) -> anyhow::Result<()> {
        writeln!(self.input, "{v}")?;
        Ok(self.input.flush()?)
    }

    /// Ask `method`, and wait for its answer.
    fn call(&mut self, method: &str, params: Value, within: Duration) -> anyhow::Result<Value> {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"id": id, "method": method, "params": params}))?;
        let until = Instant::now() + within;
        loop {
            let v = self.lines.recv_timeout(until.saturating_duration_since(Instant::now())).map_err(|_| anyhow::anyhow!("Codex didn't answer {method}"))?;
            if v["id"].as_u64() != Some(id) {
                self.notices.push(v);
                continue;
            }
            if let Some(e) = v.get("error") {
                anyhow::bail!("Codex said: {}", e["message"].as_str().unwrap_or("no reason given"));
            }
            return Ok(v["result"].clone());
        }
    }

    /// The next notice `method`, within `within`: `Ok(None)` when none came in time.
    fn notice(&mut self, method: &str, within: Duration) -> anyhow::Result<Option<Value>> {
        if let Some(at) = self.notices.iter().position(|n| n["method"] == method) {
            return Ok(Some(self.notices.remove(at)["params"].clone()));
        }
        let until = Instant::now() + within;
        loop {
            match self.lines.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(v) if v["method"] == method => return Ok(Some(v["params"].clone())),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => anyhow::bail!("Codex stopped"),
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Signing in.

/// The sign-in shown to whoever asks: under way, or how the last one ended.
static SHOWN: Mutex<Option<AccountLoginInfo>> = Mutex::new(None);
/// The sign-in under way, by its id: a cancelled one stops waiting.
static RUNNING: Mutex<Option<u64>> = Mutex::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

fn shown() -> Option<AccountLoginInfo> {
    SHOWN.lock().unwrap().clone()
}

fn show(id: u64, f: impl FnOnce(&mut AccountLoginInfo)) {
    if let Some(i) = SHOWN.lock().unwrap().as_mut().filter(|i| i.id == id) {
        f(i);
    }
}

/// Under way: Codex's server starting, or the user signing in in the browser.
fn underway(i: &AccountLoginInfo) -> bool {
    matches!(i.stage.as_str(), "starting" | "browser")
}

fn running(id: u64) -> bool {
    *RUNNING.lock().unwrap() == Some(id)
}

fn cancel() {
    if let Some(id) = RUNNING.lock().unwrap().take() {
        show(id, |i| {
            i.stage = "cancelled".into();
            i.url = None;
        });
    }
}

/// Start signing in to another account with Codex `codex`, unless a sign-in is under way (then
/// it's that one). Codex's server, in a new home of dinod's, gives the page to open (shown as the
/// sign-in's `url`, for the app or `dino` to open) and finishes the sign-in itself; the account is
/// added once it's one that isn't here already, or one here already is signed in to again. `added`
/// is called with its folder id when it is.
pub(crate) fn login(codex: &Path, added: impl FnOnce(&str) + Send + 'static) -> anyhow::Result<AccountLoginInfo> {
    let mut run = RUNNING.lock().unwrap();
    if let Some(r) = *run
        && let Some(i) = shown().filter(|i| i.id == r && underway(i))
    {
        return Ok(i);
    }
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    *run = Some(id);
    drop(run);
    let info = AccountLoginInfo { id, stage: "starting".into(), ..Default::default() };
    *SHOWN.lock().unwrap() = Some(info.clone());
    let codex = codex.to_path_buf();
    std::thread::Builder::new().name("codex-login".into()).spawn(move || {
        // Where Codex signs in until it's an account: a dot folder of its own, which isn't one.
        let outcome = workspace("adding").map_err(Failed::from).and_then(|home| {
            let outcome = sign_in(id, &codex, &home);
            let _ = std::fs::remove_dir_all(&home);
            outcome
        });
        let was_running = RUNNING.lock().unwrap().take_if(|r| *r == id).is_some();
        let folder = outcome.as_ref().ok().map(|a| a.id.clone());
        show(id, |i| {
            i.url = None;
            match outcome {
                Ok(a) => {
                    i.stage = "added".into();
                    i.account = Some(a.n);
                    i.again = a.again;
                }
                Err(_) if !was_running => i.stage = "cancelled".into(),
                Err(f) => {
                    i.stage = "failed".into();
                    i.error = Some(f.said);
                    i.duplicate = f.duplicate;
                }
            }
        });
        if let Some(folder) = folder {
            added(&folder);
        }
    })?;
    Ok(info)
}

/// Why a sign-in didn't add an account, and the account it is already, if that's why.
struct Failed {
    said: String,
    duplicate: Option<u32>,
}

impl From<anyhow::Error> for Failed {
    fn from(e: anyhow::Error) -> Self {
        Failed { said: e.to_string(), duplicate: None }
    }
}

fn sign_in(id: u64, codex: &Path, home: &Path) -> Result<Added, Failed> {
    let mut s = Server::start(codex, home)?;
    let r = s.call("account/login/start", json!({"type": "chatgpt"}), ANSWER_WITHIN)?;
    let url = r["authUrl"].as_str().ok_or_else(|| anyhow::anyhow!("Codex gave no sign-in page"))?.to_string();
    let login_id = r["loginId"].as_str().unwrap_or_default().to_string();
    show(id, |i| {
        i.stage = "browser".into();
        i.url = Some(url);
    });
    let until = Instant::now() + SIGN_IN_WITHIN;
    let done = loop {
        if !running(id) {
            let _ = s.call("account/login/cancel", json!({"loginId": login_id}), Duration::from_secs(5));
            return Err(anyhow::anyhow!("cancelled").into());
        }
        if Instant::now() > until {
            return Err(anyhow::anyhow!("the sign-in page wasn't finished within 10 minutes").into());
        }
        if let Some(n) = s.notice("account/login/completed", Duration::from_millis(250))? {
            break n;
        }
    };
    if done["success"].as_bool() != Some(true) {
        return Err(anyhow::anyhow!("Codex didn't sign in: {}", done["error"].as_str().unwrap_or("no reason given")).into());
    }
    drop(s);
    let login = read_login(home).ok_or_else(|| anyhow::anyhow!("Codex signed in, but not with a ChatGPT account dino can use"))?;
    add(home, &login)
}

fn random_id() -> String {
    let mut b = [0u8; 6];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// Keeping each login fresh.

/// When an account's login is due a refresh: Codex last wrote it (its `auth.json`) over a day ago,
/// or its access token runs out within a day. Codex renews its own login on a schedule of its own
/// as it runs; these are the homes no Codex runs in, so dinod asks Codex to now and then.
fn due(home: &Path, now: SystemTime) -> bool {
    const DAY: Duration = Duration::from_secs(24 * 3600);
    let file = home.join("auth.json");
    // No login there (an account gone meanwhile): nothing to renew.
    let Ok(written) = std::fs::metadata(&file).and_then(|m| m.modified()) else { return false };
    let old = now.duration_since(written).unwrap_or_default() > DAY;
    let at = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let ending = read_login(home).and_then(|l| l.expires_at).is_some_and(|e| e < at + DAY.as_secs());
    old || ending
}

/// Have Codex `codex` renew the login in `home` (`account/read` with `refreshToken`), as it does its
/// own; the new tokens are in its `auth.json` when this returns.
fn renew(codex: &Path, home: &Path) -> anyhow::Result<()> {
    let mut s = Server::start(codex, home)?;
    let r = s.call("account/read", json!({"refreshToken": true}), ANSWER_WITHIN)?;
    anyhow::ensure!(!r["account"].is_null(), "Codex isn't signed in there any more");
    Ok(())
}

/// What renewing an account's login came to.
#[derive(Debug, PartialEq)]
enum Renewal {
    /// Codex wrote it a new login, now the account's.
    Renewed,
    /// Codex answered, and left it as it was.
    Unchanged,
    /// Codex isn't signed in there any more: signed out until signed in to again.
    SignedOut,
}

/// Renew account `id`'s login: Codex renews a copy of it in a workspace of its own, and the owner
/// moves the result in only while the account is still here with the login the copy was made
/// from, so an account removed meanwhile stays removed. A new login Codex wrote is moved in
/// whatever Codex answered (it may have refreshed, OpenAI rotating the refresh token, and then
/// failed or answered too late): thrown away, the account would be left with a spent one.
fn renew_account(codex: &Path, id: &str) -> anyhow::Result<Renewal> {
    let before = {
        let _o = owner();
        std::fs::read(root().join(id).join("auth.json"))?
    };
    let home = workspace("renewing")?;
    let outcome = (|| -> anyhow::Result<Renewal> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(home.join("auth.json"))?.write_all(&before)?;
        let answered = renew(codex, &home);
        // Only a whole login: Codex stopped midway through writing it (the timeout) leaves a part.
        let wrote = std::fs::read(home.join("auth.json")).is_ok_and(|now| now != before) && read_login(&home).is_some();
        if wrote && renewed(id, &before, &home) {
            return Ok(Renewal::Renewed);
        }
        match answered {
            Ok(()) => Ok(Renewal::Unchanged),
            Err(e) if e.to_string().contains("isn't signed in") => Ok(Renewal::SignedOut),
            Err(e) => Err(e),
        }
    })();
    let _ = std::fs::remove_dir_all(&home);
    outcome
}

/// After dinod's start: the proxy told the accounts, and every few minutes each login that's due
/// renewed by Codex, at most every half hour each, the proxy told when one was.
pub(crate) fn start(d: &Arc<Daemon>) {
    sweep();
    changed(d);
    let d = Arc::downgrade(d);
    std::thread::Builder::new()
        .name("codex-accounts".into())
        .spawn(move || {
            let mut tried: HashMap<String, Instant> = HashMap::new();
            loop {
                let Some(codex) = dino_core::which("codex") else {
                    std::thread::sleep(Duration::from_secs(300));
                    continue;
                };
                for id in ids() {
                    let key = codex_key(&id);
                    // Signed out by a refused call (an access token that ran out before its
                    // renewal, say): renewed as soon as may be, which may bring it back.
                    let signed_out = d.upgrade().is_some_and(|d| d.proxy.stats.limited(&key).is_some_and(|l| l.kind == dino_proxy::fallback::Kind::SignedOut));
                    if !(signed_out || due(&root().join(&id), SystemTime::now())) || tried.get(&id).is_some_and(|t| t.elapsed() < Duration::from_secs(1800)) {
                        continue;
                    }
                    tried.insert(id.clone(), Instant::now());
                    let outcome = renew_account(&codex, &id);
                    let Some(d) = d.upgrade() else { return };
                    match outcome {
                        Ok(Renewal::Renewed) => {
                            d.proxy.signed_in(&key);
                            changed(&d);
                        }
                        Ok(Renewal::Unchanged) => d.proxy.signed_in(&key),
                        Ok(Renewal::SignedOut) => d.proxy.signed_out(&key, &label_of(&id)),
                        Err(e) => eprintln!("dinod: Codex couldn't renew ChatGPT account {id}'s login: {e}"),
                    }
                }
                std::thread::sleep(Duration::from_secs(300));
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JWT with `claims`, unsigned: what `claims` reads.
    fn jwt(claims: Value) -> String {
        use base64::Engine;
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!("{}.{}.sig", b.encode(br#"{"alg":"none"}"#), b.encode(claims.to_string()))
    }

    /// Codex's `auth.json` for `email` in ChatGPT account `account`.
    fn auth(email: &str, account: &str, access: &str) -> String {
        let id = jwt(json!({"email": email, "https://api.openai.com/auth": {"chatgpt_account_id": account}}));
        let at = jwt(json!({"exp": 4_000_000_000u64, "sub": access}));
        json!({"OPENAI_API_KEY": null, "auth_mode": "chatgpt", "last_refresh": "2026-12-15T00:00:00Z", "tokens": {"id_token": id, "access_token": at, "refresh_token": "rt", "account_id": account}})
            .to_string()
    }

    /// A stand-in for `codex app-server`: answers `initialize`, `account/read` (renewing: the login
    /// is written again) and `account/login/start` (the page, then the login written as
    /// `$DINO_TEST_LOGIN` says and the sign-in done, or `fail` for a sign-in that doesn't finish).
    fn stand_in_codex(dir: &Path) -> PathBuf {
        let bin = dir.join("codex");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) echo "{\"id\":$id,\"result\":{\"codexHome\":\"$CODEX_HOME\"}}" ;;
    *'"account/read"'*)
      [ -f "$DINO_TEST_SLOW" ] && sleep 2
      mode=""; [ -f "$DINO_TEST_RENEW" ] && mode=$(cat "$DINO_TEST_RENEW")
      if [ -n "$mode" ]; then
        sed 's/"refresh_token":"[^"]*"/"refresh_token":"renewed-'"$mode"'"/' "$CODEX_HOME/auth.json" > "$CODEX_HOME/auth.json.new" && mv "$CODEX_HOME/auth.json.new" "$CODEX_HOME/auth.json"
        [ "$mode" = exit ] && exit 0
        if [ "$mode" = partial ]; then head -c 40 "$CODEX_HOME/auth.json" > "$CODEX_HOME/auth.json.new" && mv "$CODEX_HOME/auth.json.new" "$CODEX_HOME/auth.json"; exit 0; fi
        echo "{\"id\":$id,\"error\":{\"message\":\"timed out\"}}"
      elif [ -f "$CODEX_HOME/auth.json" ]; then sed 's/"refresh_token":"[^"]*"/"refresh_token":"renewed"/' "$CODEX_HOME/auth.json" > "$CODEX_HOME/auth.json.new" && mv "$CODEX_HOME/auth.json.new" "$CODEX_HOME/auth.json"; echo "{\"id\":$id,\"result\":{\"account\":{\"type\":\"chatgpt\",\"email\":null,\"planType\":\"plus\"}}}"
      else echo "{\"id\":$id,\"result\":{\"account\":null}}"; fi ;;
    *'"account/login/start"'*)
      echo "{\"id\":$id,\"result\":{\"type\":\"chatgpt\",\"loginId\":\"l1\",\"authUrl\":\"https://auth.example/oauth/authorize?x=1\"}}"
      if [ "$(cat "$DINO_TEST_LOGIN")" = fail ]; then echo '{"method":"account/login/completed","params":{"loginId":"l1","success":false,"error":"denied"}}'
      elif [ "$(cat "$DINO_TEST_LOGIN")" != wait ]; then cp "$DINO_TEST_LOGIN" "$CODEX_HOME/auth.json"; echo '{"method":"account/login/completed","params":{"loginId":"l1","success":true}}'; fi ;;
    *'"account/login/cancel"'*) echo "{\"id\":$id,\"result\":{}}" ;;
  esac
done
"#,
        )
        .unwrap();
        std::os::unix::fs::PermissionsExt::set_mode(&mut std::fs::metadata(&bin).unwrap().permissions(), 0o755);
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        bin
    }

    /// The two accounts' folders after `[personal, work]` were reordered: personal first.
    fn moved_order(folders: &[String]) -> Vec<String> {
        vec![folders[1].clone(), folders[0].clone()]
    }

    /// Sign in with the stand-in, the login it brings as `login` says; how it ended.
    fn signed_in(codex: &Path, login: &Path) -> AccountLoginInfo {
        let info = login_with(codex, login);
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let s = shown().filter(|s| s.id == info.id).unwrap();
            if !underway(&s) || Instant::now() > until {
                return s;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn login_with(codex: &Path, brings: &Path) -> AccountLoginInfo {
        // SAFETY: only these tests read it, one at a time (the accounts lock).
        unsafe { std::env::set_var("DINO_TEST_LOGIN", brings) };
        login(codex, |_| {}).unwrap()
    }

    /// What `auth.json` gives: whose login it is, in which ChatGPT account, until when; an API key
    /// or no login is none. Two logins are the same one only for the same person in the same
    /// account: a team's members share its account.
    #[test]
    fn a_codex_login_is_read_for_whose_it_is() {
        let dir = std::env::temp_dir().join(format!("dino-codex-login-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), auth("me@example.com", "acct-1", "a")).unwrap();
        let l = read_login(&dir).unwrap();
        assert_eq!((l.email.as_deref(), l.account_id.as_deref(), l.expires_at), (Some("me@example.com"), Some("acct-1"), Some(4_000_000_000)));
        assert!(l.access.contains('.'), "the access token as Codex keeps it");
        let teammate = Login { email: Some("you@example.com".into()), ..l.clone() };
        let elsewhere = Login { account_id: Some("acct-2".into()), ..l.clone() };
        assert!(same(&l, &l.clone()) && !same(&l, &teammate) && !same(&l, &elsewhere));
        std::fs::write(dir.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-x","auth_mode":"apikey","tokens":null}"#).unwrap();
        assert_eq!(read_login(&dir), None);
        std::fs::remove_file(dir.join("auth.json")).unwrap();
        assert_eq!(read_login(&dir), None);
        // Due a renewal: written over a day ago, or its token runs out within one.
        std::fs::write(dir.join("auth.json"), auth("me@example.com", "acct-1", "a")).unwrap();
        assert!(!due(&dir, SystemTime::now()));
        assert!(due(&dir, SystemTime::now() + Duration::from_secs(25 * 3600)));
        assert!(due(&dir, UNIX_EPOCH + Duration::from_secs(4_000_000_000 - 3600)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Accounts added by signing in with Codex itself (a stand-in here), listed after Codex's own
    /// login, renewed by Codex, reordered with nothing moved, named, chosen, removed. One that's
    /// here already (Codex's own included) isn't added; a sign-in that fails or is cancelled
    /// leaves nothing behind and takes no number.
    #[test]
    fn codex_accounts_are_added_through_codex_and_kept() {
        let _one = crate::tests::claude_accounts_lock();
        let d = crate::tests::shell_daemon_for_accounts();
        let dir = d.home.join("codex-test");
        std::fs::create_dir_all(&dir).unwrap();
        let codex = stand_in_codex(&dir);
        let login = |name: &str, email: &str, account: &str| {
            let p = dir.join(name);
            std::fs::write(&p, auth(email, account, name)).unwrap();
            p
        };
        let serve = |action: &str, value: Option<&str>, account: Option<u32>, order: Vec<u32>| serve(&d, action, value.map(String::from), account, order);
        let listed = |i: &AccountsInfo| i.accounts.iter().map(|a| (a.number, a.label(), a.chosen)).collect::<Vec<_>>();
        // Codex's own login, in its home (this test process's).
        let own_home = dino_core::models::codex_home();
        let yours = crate::tests::users_home().map(|h| h.join(".codex"));
        assert!(yours.is_none_or(|y| std::fs::canonicalize(&own_home).unwrap_or(own_home.clone()) != y && own_home != y), "never your own Codex login");
        std::fs::create_dir_all(&own_home).unwrap();
        std::fs::write(own_home.join("auth.json"), auth("me@example.com", "acct-me", "own")).unwrap();
        let _ = std::fs::remove_dir_all(root());
        let _ = std::fs::remove_file(list_file());

        // One login: Codex's own, alone; nothing for the proxy.
        assert_eq!(listed(&info(&d)), [(1, "me@example.com".to_string(), true)]);
        assert!(proxy_accounts().is_empty() && now(&d).is_none());

        // Added: listed, and the proxy signs as it.
        let s = signed_in(&codex, &login("work", "work@example.com", "acct-work"));
        assert_eq!((s.stage.as_str(), s.account, s.url.as_deref()), ("added", Some(2), None));
        changed(&d);
        let p = proxy_accounts();
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].n, p[0].name.as_str(), p[0].sign[1].clone()), (2, "work@example.com", ("chatgpt-account-id", "acct-work".to_string())));
        assert!(p[0].sign[0].1.starts_with("Bearer ") && p[0].key.starts_with("chatgpt#account-"));
        assert_eq!(now(&d).unwrap().len(), 2, "in the state, once there's more than one");

        // Codex's own login, or one added already: not again.
        let s = signed_in(&codex, &login("again", "me@example.com", "acct-me"));
        assert_eq!((s.stage.as_str(), s.duplicate), ("failed", Some(1)), "{:?}", s.error);
        // A sign-in that fails, or is cancelled: nothing left, no number taken.
        std::fs::write(dir.join("fail"), "fail").unwrap();
        let s = signed_in(&codex, &dir.join("fail"));
        assert_eq!((s.stage.as_str(), s.error.as_deref()), ("failed", Some("Codex didn't sign in: denied")));
        std::fs::write(dir.join("wait"), "wait").unwrap();
        let i = login_with(&codex, &dir.join("wait"));
        let until = Instant::now() + Duration::from_secs(10);
        while shown().is_some_and(|s| s.stage != "browser") && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(shown().unwrap().url.as_deref(), Some("https://auth.example/oauth/authorize?x=1"), "the page to open");
        serve("login_cancel", None, None, vec![]).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while std::fs::read_dir(root()).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with('.')) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(shown().map(|s| (s.id, s.stage)), Some((i.id, "cancelled".to_string())));
        assert_eq!(ids().len(), 1, "nothing left behind");

        let s = signed_in(&codex, &login("personal", "personal@example.com", "acct-personal"));
        assert_eq!(s.account, Some(3));
        let folders = ids();

        // Reordered: the folders stay where they are; the order and the names follow the accounts.
        serve("rename", Some("Work"), Some(2), vec![]).unwrap();
        serve("use", None, Some(2), vec![]).unwrap();
        assert_eq!(chosen_key(), Some(codex_key(&folders[0])));
        assert!(serve("order", None, None, vec![3]).is_err(), "every account, or nothing moves");
        let i = serve("order", None, None, vec![3, 2]).unwrap();
        assert_eq!(listed(&i), [(1, "me@example.com".to_string(), false), (2, "personal@example.com".to_string(), false), (3, "Work".to_string(), true)], "the chosen one goes with its account");
        let mut moved = ids();
        moved.sort();
        let mut before = folders.clone();
        before.sort();
        assert_eq!(moved, before, "no folder moved");
        assert_eq!(chosen_key(), Some(codex_key(&folders[0])));

        // Work's sign-in refused (its login stopped working): listed as signed out, never answering.
        // Signing in to it again replaces its login where it is: the same account, name and place.
        let key = codex_key(&folders[0]);
        let at = crate::now_secs() + 300;
        d.proxy.stats.limited.lock().unwrap().insert(
            key.clone(),
            dino_proxy::fallback::Limited { name: "Work".into(), kind: dino_proxy::fallback::Kind::SignedOut, said: "refused".into(), resets_at: None, retry_at: at, model: None },
        );
        let out = |i: &AccountsInfo| i.accounts.iter().map(|a| (a.number, a.signed_out, a.answering)).collect::<Vec<_>>();
        assert_eq!(out(&info(&d)), [(1, false, true), (2, false, false), (3, true, false)]);
        let s = signed_in(&codex, &login("work-again", "work@example.com", "acct-work"));
        assert_eq!((s.stage.as_str(), s.account, s.again), ("added", Some(3), true), "{:?}", s.error);
        d.proxy.signed_in(&key);
        let i = info(&d);
        assert_eq!(listed(&i), [(1, "me@example.com".to_string(), false), (2, "personal@example.com".to_string(), false), (3, "Work".to_string(), true)], "its name, place and choice kept");
        assert_eq!(out(&i), [(1, false, false), (2, false, false), (3, false, true)], "signed in again, it answers");
        let brought: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("work-again")).unwrap()).unwrap();
        assert_eq!(read_login(&root().join(&folders[0])).unwrap().access, brought["tokens"]["access_token"].as_str().unwrap(), "the new login, in its own folder");
        assert_eq!(ids(), moved_order(&folders), "no new account");
        // ChatGPT answered it with an error (not its limit, not its sign-in): said so, not
        // answering, not spent, until it's tried again.
        d.proxy.stats.limited.lock().unwrap().insert(
            key.clone(),
            dino_proxy::fallback::Limited {
                name: "Work".into(),
                kind: dino_proxy::fallback::Kind::Outage,
                said: "ChatGPT answered 400: bad header".into(),
                resets_at: None,
                retry_at: at,
                model: None,
            },
        );
        let row = info(&d).accounts.into_iter().find(|a| a.number == 3).unwrap();
        assert_eq!((row.trouble.as_deref(), row.spent, row.answering, row.signed_out, row.retry_at), (Some("ChatGPT answered 400: bad header"), false, false, false, Some(at)));
        d.proxy.stats.limited.lock().unwrap().remove(&key);

        // Renewed by Codex, in a copy of its own: the new login moved in, and only once it's due.
        let home = root().join(&folders[1]);
        let before = std::fs::read_to_string(home.join("auth.json")).unwrap();
        assert!(!before.contains("renewed"));
        assert_eq!(renew_account(&codex, &folders[1]).unwrap(), Renewal::Renewed);
        let after = std::fs::read_to_string(home.join("auth.json")).unwrap();
        assert!(after.contains(r#""refresh_token":"renewed""#) && after != before, "Codex's renewed login, moved in");
        assert!(!due(&home, SystemTime::now()));
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&home).unwrap().permissions()) & 0o777, 0o700, "only its user's");
        // Codex renews (OpenAI rotating the refresh token), then fails to answer, or stops before
        // it does: the new login is the account's all the same, never thrown away.
        for mode in ["error", "exit"] {
            std::fs::write(dir.join("renew-mode"), mode).unwrap();
            // SAFETY: as DINO_TEST_LOGIN.
            unsafe { std::env::set_var("DINO_TEST_RENEW", dir.join("renew-mode")) };
            let r = renew_account(&codex, &folders[1]);
            // Not printed: a renewal's outcome comes from a login.
            assert!(matches!(r, Ok(Renewal::Renewed)), "{mode}: not renewed");
            assert!(std::fs::read_to_string(home.join("auth.json")).unwrap().contains(&format!(r#""refresh_token":"renewed-{mode}""#)), "{mode}");
        }
        // Stopped midway through writing it: the part isn't moved in; the login stays as it was.
        let whole = std::fs::read_to_string(home.join("auth.json")).unwrap();
        std::fs::write(dir.join("renew-mode"), "partial").unwrap();
        assert!(!matches!(renew_account(&codex, &folders[1]), Ok(Renewal::Renewed)));
        assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), whole, "the whole login kept");
        std::fs::remove_file(dir.join("renew-mode")).unwrap();

        // Removed while Codex renews it: it stays removed, nothing left behind, and a renewal of an
        // account that's gone does nothing.
        std::fs::write(dir.join("slow"), "").unwrap();
        // SAFETY: as DINO_TEST_LOGIN.
        unsafe { std::env::set_var("DINO_TEST_SLOW", dir.join("slow")) };
        let (codex2, id2) = (codex.clone(), folders[1].clone());
        let renewing = std::thread::spawn(move || renew_account(&codex2, &id2));
        std::thread::sleep(Duration::from_millis(700));
        let i = serve("remove", None, Some(2), vec![]).unwrap();
        assert!(!matches!(renewing.join().unwrap(), Ok(Renewal::Renewed)), "not renewed: it's gone");
        std::fs::remove_file(dir.join("slow")).unwrap();
        assert_eq!(listed(&i), [(1, "me@example.com".to_string(), false), (2, "Work".to_string(), true)]);
        let left: Vec<String> = std::fs::read_dir(root()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, [folders[0].clone()], "no folder came back, and no workspace is left");
        assert!(!due(&root().join(&folders[1]), SystemTime::now()) && renew_account(&codex, &folders[1]).is_err());
        assert!(!root().join(&folders[1]).exists());
        // What a dinod that stopped mid-sign-in left goes as the next starts.
        let left_over = workspace("adding").unwrap();
        std::fs::write(left_over.join("auth.json"), auth("x@example.com", "acct-x", "x")).unwrap();
        sweep();
        assert!(!left_over.exists() && ids() == [folders[0].clone()]);

        // The one in use removed: Codex's own login goes first again; its folder and name go.
        let i = serve("remove", None, Some(2), vec![]).unwrap();
        assert_eq!(listed(&i), [(1, "me@example.com".to_string(), true)]);
        assert!(!root().join(&folders[0]).exists() && !std::fs::read_to_string(list_file()).unwrap().contains("Work"));
        assert_eq!(chosen_key(), None);
        assert!(ids().is_empty() && proxy_accounts().is_empty());
        let _ = std::fs::remove_file(own_home.join("auth.json"));
    }
}
