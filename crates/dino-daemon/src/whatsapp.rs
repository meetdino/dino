//! dinod keeps `dino whatsapp run` running while a WhatsApp account is linked and it isn't turned
//! off (`dino whatsapp off`): started with dinod, started again a little later each time it ends
//! by itself, and stopped with dinod, so nobody has to start it by hand and leave a shell open for
//! it. That's for as long as dinod runs: through its crashes, updates and restarts. dinod's launch
//! agent doesn't start it at login, so after the Mac restarts the bot is back once dino is opened
//! or any dino command runs (and with FileVault, only after someone logs in at the Mac).
//!
//! The bot is dinod's child, in a process group of its own with the whatspipe it runs. Becoming
//! another dino in place (`handover`), dinod stays its parent: the next dinod is told its id and
//! waits for it in turn, rather than start a second. One whose dinod crashed sees its parent gone,
//! starts dinod again unless it was stopped on purpose, and ends (`dino_core::whatsapp::OWNER`), so
//! the next dinod's is the only one. One left running by a dinod of another build is started again
//! on this one's, once the receiver isn't working on a message: an update reaches the bot too.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use dino_core::whatsapp as wa;

/// The bot's process id, 0 for none: what a signal stopping dinod stops too.
pub(crate) static PID: AtomicI32 = AtomicI32::new(0);

static KEPT: Mutex<Kept> =
    Mutex::new(Kept { pid: None, since: None, stopping: false, ended: None, backoff: FIRST, next: None, held: None, frozen: false, build: None, stale: false, quiet_since: None });

/// The bot runs, and has for long enough to have seen what's queued; or none is to.
pub(crate) fn listens() -> bool {
    let k = KEPT.lock().unwrap();
    !wa::wanted(&wa::dir()) || k.pid.is_some() && k.since.and_then(|t| t.elapsed().ok()).is_some_and(|t| t > Duration::from_secs(5))
}

/// Whether WhatsApp's receiver is working on something (see `keep`).
static BUSY: std::sync::OnceLock<Box<dyn Fn() -> bool + Send + Sync>> = std::sync::OnceLock::new();

/// How long after it ends by itself it's started again: twice as long each time it ends within
/// `STEADY`, up to `LAST`.
const FIRST: Duration = Duration::from_secs(1);
const LAST: Duration = Duration::from_secs(60);
const STEADY: Duration = Duration::from_secs(60);
/// How long the receiver is to have stayed off work before a bot of another build is started again:
/// longer than the bot takes to send an answer once the turn is over.
const QUIET: Duration = Duration::from_secs(5);
/// The bot's log is kept under this, the part before it in `bot.log.1`.
const LOG_CAP: u64 = 1 << 20;

struct Kept {
    pid: Option<u32>,
    /// When it started, kept across a handover.
    since: Option<SystemTime>,
    /// Asked to stop: its end isn't a reason to start it again.
    stopping: bool,
    /// How its last run ended, if that's why it isn't running.
    ended: Option<String>,
    backoff: Duration,
    /// Not started again before this.
    next: Option<Instant>,
    /// It said no account is linked, when the device store was as this says: not started again
    /// until that changes (linked again) or it's turned on.
    held: Option<Option<SystemTime>>,
    /// dinod is ending or becoming another dino: nothing more started.
    frozen: bool,
    /// Which build of dino it runs (`build`), kept across a handover.
    build: Option<String>,
    /// That's not this dinod's: it's started again on this one's once the receiver isn't working.
    stale: bool,
    /// Since when the receiver hasn't been working, while it's `stale`.
    quiet_since: Option<Instant>,
}

/// The bot handed on from the dinod before in this process: its id, when it started (ms since the
/// epoch), and which build of dino it runs (`build`; none from a dinod that didn't say).
pub(crate) type Handed = (u32, Option<u64>, Option<String>);

/// From dinod's start: the bot the dinod before it in this process ran, waited for as this one's
/// (and started again on this build, if it's another's, once `busy` says the receiver isn't
/// working), and a look every second at whether it should run.
pub(crate) fn keep(handed: Option<Handed>, busy: impl Fn() -> bool + Send + Sync + 'static) {
    let _ = BUSY.set(Box::new(busy));
    if let Some((pid, since, build)) = handed {
        let mut k = KEPT.lock().unwrap();
        k.stale = build.is_none() || build != exe().as_deref().and_then(self::build);
        k.build = build;
        k.pid = Some(pid);
        k.since = Some(since.map_or_else(SystemTime::now, |ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms)));
        PID.store(pid as i32, Ordering::SeqCst);
        drop(k);
        wait(pid);
    }
    std::thread::spawn(|| {
        loop {
            look();
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// Start it if it should run and doesn't, stop it if it runs and shouldn't.
pub(crate) fn look() {
    let dir = wa::dir();
    let want = wa::wanted(&dir);
    let mut k = KEPT.lock().unwrap();
    if k.frozen {
        return;
    }
    cap_log(&dir);
    if let Some(pid) = k.pid {
        if !want && !k.stopping {
            k.stopping = true;
            stop(pid);
        } else if let Some(pid) = renew(&mut k, Instant::now(), || BUSY.get().is_some_and(|busy| busy())) {
            let _ = std::fs::OpenOptions::new()
                .append(true)
                .open(wa::log(&dir))
                .and_then(|mut log| std::io::Write::write_all(&mut log, format!("{} dinod starting dino whatsapp run again on its own build\n", crate::stamp()).as_bytes()));
            stop(pid);
        }
        return;
    }
    if !want {
        return;
    }
    if let Some(stamp) = k.held {
        if wa::store_changed(&dir) == stamp {
            return;
        }
        k.held = None;
    }
    if k.next.is_some_and(|t| Instant::now() < t) {
        return;
    }
    start(&dir, &mut k);
}

/// A bot of another build, once the receiver has stayed off work (`busy`) for `QUIET`: stopped
/// (the process to stop), to be started again at the next look. Sooner, the bot may still be
/// sending the answer to the turn just over.
fn renew(k: &mut Kept, now: Instant, busy: impl FnOnce() -> bool) -> Option<u32> {
    let pid = k.pid.filter(|_| k.stale && !k.stopping && !k.frozen)?;
    if busy() {
        k.quiet_since = None;
        return None;
    }
    if now.duration_since(*k.quiet_since.get_or_insert(now)) < QUIET {
        return None;
    }
    (k.stale, k.stopping, k.next, k.quiet_since) = (false, true, None, None);
    Some(pid)
}

/// dinod's own dino.
fn exe() -> Option<std::path::PathBuf> {
    crate::EXE.get().cloned().flatten().map(std::path::PathBuf::from).or_else(|| std::env::current_exe().ok())
}

/// Which build the dino at `exe` is: the file there now (an update replaces it, or puts another
/// elsewhere).
fn build(exe: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(exe).ok()?;
    Some(format!("{} {} {} {} {}", exe.display(), m.dev(), m.ino(), m.size(), m.mtime_nsec() + m.mtime() * 1_000_000_000))
}

fn start(dir: &Path, k: &mut Kept) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    let exe = exe();
    let built = exe.as_deref().and_then(build);
    let log = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(wa::log(dir));
    let started = match (exe, log) {
        (Some(exe), Ok(mut log)) => {
            let _ = std::io::Write::write_all(&mut log, format!("{} dinod starting dino whatsapp run\n", crate::stamp()).as_bytes());
            let err = log.try_clone();
            err.and_then(|err| {
                std::process::Command::new(exe)
                    .args(["whatsapp", "run"])
                    .env(wa::OWNER, std::process::id().to_string())
                    .stdin(std::process::Stdio::null())
                    .stdout(log)
                    .stderr(err)
                    // Its whatspipe with it: stopped together.
                    .process_group(0)
                    .spawn()
            })
        }
        (None, _) => Err(std::io::Error::other("dinod doesn't know where its dino is")),
        (_, Err(e)) => Err(e),
    };
    match started {
        Ok(child) => {
            let pid = child.id();
            k.pid = Some(pid);
            k.since = Some(SystemTime::now());
            (k.build, k.stale) = (built, false);
            k.ended = None;
            PID.store(pid as i32, Ordering::SeqCst);
            wait(pid);
        }
        Err(e) => {
            k.ended = Some(format!("it couldn't be started: {e}"));
            again(k);
        }
    }
}

/// Once it ends: why, and when it's started again, if it is.
fn wait(pid: u32) {
    std::thread::spawn(move || {
        let mut status = 0;
        // SAFETY: a child of this process that only this waits for.
        let code = loop {
            let r = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
            if r == pid as libc::pid_t {
                break if libc::WIFEXITED(status) { Some(libc::WEXITSTATUS(status)) } else { None };
            }
            if r < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break Some(-1);
            }
        };
        // What it ran that's still there (its whatspipe, when it was killed and couldn't end it):
        // stopped too, before another starts on the same account.
        end_group(pid);
        let mut k = KEPT.lock().unwrap();
        if k.pid != Some(pid) {
            return;
        }
        k.pid = None;
        PID.store(0, Ordering::SeqCst);
        if std::mem::take(&mut k.stopping) {
            return;
        }
        let ran = k.since.and_then(|t| t.elapsed().ok()).unwrap_or_default();
        match code {
            Some(wa::NOT_LINKED | wa::UNLINKED) => {
                k.ended =
                    Some(if code == Some(wa::UNLINKED) { "WhatsApp unlinked it; `dino whatsapp link` links it again" } else { "no WhatsApp account is linked; `dino whatsapp link` links one" }.into());
                k.held = Some(wa::store_changed(&wa::dir()));
                k.backoff = FIRST;
                return;
            }
            Some(wa::ANOTHER) => k.ended = Some("another `dino whatsapp run` is running; dino takes over once it stops".into()),
            Some(c) => k.ended = Some(format!("it exited (code {c}); see the log")),
            None => k.ended = Some(format!("it was stopped by signal {}", if libc::WIFSIGNALED(status) { libc::WTERMSIG(status) } else { 0 })),
        }
        if ran > STEADY {
            k.backoff = FIRST;
        }
        again(&mut k);
    });
}

fn again(k: &mut Kept) {
    k.next = Some(Instant::now() + k.backoff);
    k.backoff = (k.backoff * 2).min(LAST);
}

/// The bot ended: what's left of its process group, SIGTERM, then SIGKILL if it's there a couple of
/// seconds later. Waited for here, so nothing of it runs on when the next one starts.
fn end_group(pid: u32) {
    let group = -(pid as libc::pid_t);
    // SAFETY: signals to the process group the bot led; signal 0 only asks.
    let there = || unsafe { libc::kill(group, 0) } == 0;
    if !there() {
        return;
    }
    unsafe { libc::kill(group, libc::SIGTERM) };
    let until = Instant::now() + Duration::from_secs(2);
    while there() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    if there() {
        unsafe { libc::kill(group, libc::SIGKILL) };
    }
}

/// SIGTERM to it and its whatspipe, SIGKILL if they're still there a few seconds later.
fn stop(pid: u32) {
    // SAFETY: signals to the process group the bot leads.
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) };
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        if KEPT.lock().unwrap().pid == Some(pid) {
            // SAFETY: as above; it's still this process's child, so the id is still its.
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
        }
    });
}

/// dinod stops: so does the bot, waited for a few seconds.
pub(crate) fn stop_for_good() {
    let pid = {
        let mut k = KEPT.lock().unwrap();
        k.frozen = true;
        k.stopping = true;
        k.pid
    };
    let Some(pid) = pid else { return };
    stop(pid);
    let until = Instant::now() + Duration::from_secs(4);
    while KEPT.lock().unwrap().pid == Some(pid) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// dinod is about to become another dino: the bot that one is to wait for, and when it started (ms
/// since the epoch); nothing started meanwhile.
pub(crate) fn hand_over() -> Option<Handed> {
    let mut k = KEPT.lock().unwrap();
    k.frozen = true;
    let since = k.since.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64);
    k.pid.map(|pid| (pid, since, k.build.clone()))
}

/// It didn't: this dinod goes on keeping it.
pub(crate) fn kept_on() {
    KEPT.lock().unwrap().frozen = false;
}

/// `dino whatsapp on`/`off` (`on`), else only how it is: on or off, running or why not.
pub(crate) fn status(on: Option<bool>) -> anyhow::Result<String> {
    let dir = wa::dir();
    if let Some(on) = on {
        std::fs::create_dir_all(&dir)?;
        let mark = wa::off_mark(&dir);
        if on {
            match std::fs::remove_file(&mark) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            let mut k = KEPT.lock().unwrap();
            // Tried again now, whatever it said last.
            (k.held, k.next, k.backoff) = (None, None, FIRST);
        } else {
            std::fs::write(&mark, b"")?;
        }
    }
    // As things are now (a `link` or `unlink` asks this as it starts and ends): one that shouldn't
    // run is stopped before this answers.
    look();
    if !wa::wanted(&dir) {
        let until = Instant::now() + Duration::from_secs(5);
        while KEPT.lock().unwrap().pid.is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let k = KEPT.lock().unwrap();
    let log = wa::log(&dir);
    Ok(if !wa::linked(&dir) {
        "WhatsApp isn't linked: `dino whatsapp link` links it, and dino keeps it running from then on.".into()
    } else if wa::off_mark(&dir).exists() {
        match k.pid {
            Some(pid) => format!("Off, stopping (process {pid})."),
            None => "Off: dino doesn't run it. `dino whatsapp on` keeps it running.".into(),
        }
    } else if let Some(pid) = k.pid {
        let mins = k.since.and_then(|t| t.elapsed().ok()).map_or(0, |t| t.as_secs() / 60);
        format!("On: running (process {pid}, for {mins} min), kept running by dino. Its log: {}", log.display())
    } else {
        let why = k.ended.clone().unwrap_or_else(|| "it's starting".into());
        let when = match k.next {
            Some(t) if k.held.is_none() && t > Instant::now() => format!(" Starting it again in {} s.", (t - Instant::now()).as_secs().max(1)),
            _ => String::new(),
        };
        format!("On, not running: {why}.{when} Its log: {}", log.display())
    })
}

/// The log kept under `LOG_CAP`: what's before goes to `bot.log.1`. The bot writes on at the end
/// (it appends), so it's cut where it is rather than moved.
fn cap_log(dir: &Path) {
    let log = wa::log(dir);
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > LOG_CAP) {
        let _ = std::fs::copy(&log, log.with_extension("log.1"));
        let _ = std::fs::OpenOptions::new().write(true).open(&log).and_then(|f| f.set_len(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One of another build is stopped to be started again, but not while the receiver works, nor
    /// one of this build, nor while it's stopping or dinod is handing it on.
    #[test]
    fn a_bot_of_another_build_is_started_again_once_the_receiver_isnt_working() {
        let t0 = Instant::now();
        let kept = |stale| Kept { pid: Some(7), since: None, stopping: false, ended: None, backoff: FIRST, next: Some(t0), held: None, frozen: false, build: None, stale, quiet_since: None };
        let mut k = kept(true);
        assert_eq!(renew(&mut k, t0, || true), None);
        assert!(k.stale && !k.stopping);
        // Off work, but not for long yet: the bot may be sending its answer.
        assert_eq!(renew(&mut k, t0, || false), None);
        assert_eq!(renew(&mut k, t0 + QUIET / 2, || false), None);
        // Back on it: counted again from when it's off.
        assert_eq!(renew(&mut k, t0 + QUIET / 2, || true), None);
        assert_eq!(renew(&mut k, t0 + QUIET, || false), None);
        assert_eq!(renew(&mut k, t0 + QUIET * 3 / 2, || false), None);
        assert_eq!(renew(&mut k, t0 + QUIET * 2, || false), Some(7));
        assert!(!k.stale && k.stopping && k.next.is_none());
        assert_eq!(renew(&mut k, t0 + QUIET * 3, || false), None);
        let mut ours = kept(false);
        assert_eq!((renew(&mut ours, t0, || false), renew(&mut ours, t0 + QUIET, || false)), (None, None));
        let mut handing = kept(true);
        handing.frozen = true;
        assert_eq!((renew(&mut handing, t0, || false), renew(&mut handing, t0 + QUIET, || false)), (None, None));
    }

    /// The build changes with the file: replaced by an update, or another elsewhere.
    #[test]
    fn a_new_build_reads_as_another() {
        let dir = std::env::temp_dir().join(format!("dino-wa-build-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("dino");
        std::fs::write(&exe, "one").unwrap();
        let one = build(&exe).unwrap();
        assert_eq!(build(&exe), Some(one.clone()));
        std::fs::write(dir.join("next"), "two").unwrap();
        std::fs::rename(dir.join("next"), &exe).unwrap();
        assert_ne!(build(&exe), Some(one.clone()));
        std::fs::copy(&exe, dir.join("elsewhere")).unwrap();
        assert_ne!(build(&dir.join("elsewhere")), build(&exe));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_log_is_kept_under_its_cap() {
        let dir = std::env::temp_dir().join(format!("dino-wa-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = wa::log(&dir);
        std::fs::write(&log, "small\n").unwrap();
        cap_log(&dir);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "small\n");
        // The bot appends, as it does through the descriptor it was given.
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        std::io::Write::write_all(&mut f, &vec![b'x'; LOG_CAP as usize]).unwrap();
        cap_log(&dir);
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(log.with_extension("log.1")).unwrap().len(), LOG_CAP + 6);
        std::io::Write::write_all(&mut f, b"after\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "after\n", "written at its new end");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
