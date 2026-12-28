//! `dino restart`, as an update runs it once the new dino is in place: dinod becomes that dino in
//! place and its sessions go on in their terminals, the same programs; whenever that doesn't come
//! through, dinod starts as after `dino stop` and they resume. And what outlives a session.

include!("../../../scripts/test_home.rs");

use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use dino_core::ipc::{self, Request, Response};

/// A folder of its own, and whatever dinod got started in it stopped.
struct Dir(PathBuf, Option<&'static str>);

impl Dir {
    /// `test`: how the dino that takes over fails (see `handover::begin`), in a debug build.
    fn new(name: &str, test: Option<&'static str>) -> Self {
        let dir = Dir(PathBuf::from("/tmp").join(format!("dino-restart-{name}-{}", std::process::id())), test);
        for d in ["home/Library", "dino"] {
            std::fs::create_dir_all(dir.0.join(d)).unwrap();
        }
        // Nothing started here registers with launchd, or sets up the Mac's agents.
        std::fs::write(dir.0.join("home/Library/LaunchAgents"), "").unwrap();
        std::fs::write(dir.0.join("dino/settings.toml"), "[machine]\ncomputer_use = false\n").unwrap();
        dir
    }

    fn socket(&self) -> PathBuf {
        self.0.join("dino").join(ipc::SOCKET_NAME)
    }

    fn dino(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_dino"), args).output().unwrap()
    }

    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .env("HOME", self.0.join("home"))
            .env("ZDOTDIR", self.0.join("home"))
            .env("HISTFILE", "/dev/null")
            .env("DINO_HOME", self.0.join("dino"))
            .env("PATH", "/usr/bin:/bin")
            // One with a line editor, to type at: macOS's sh is bash, Linux's is often dash, which has none.
            .env("SHELL", if cfg!(target_os = "macos") { "/bin/sh" } else { "/bin/bash" })
            .env("TERM", "xterm-256color")
            // Neither the internet nor this Mac's Ollama: whether dinod's connections to those are
            // up yet was one open file more or less.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("OLLAMA_HOST", "127.0.0.1:9")
            .current_dir(self.0.join("home"))
            .stdin(Stdio::null());
        if let Some(test) = self.1 {
            cmd.env("DINO_HANDOVER_TEST", test);
        }
        cmd
    }

    fn ask(&self, r: &Request) -> Response {
        let mut s = UnixStream::connect(self.socket()).unwrap();
        ipc::write_json(&mut s, r).unwrap();
        let (_, body) = ipc::read_frame(&mut s).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn shell(&self) -> String {
        let new = self.dino(&["new", "shell"]);
        assert!(new.status.success(), "{}", String::from_utf8_lossy(&new.stderr));
        String::from_utf8_lossy(&new.stdout).trim().to_string()
    }

    /// `keys` typed in session `id`'s shell, once it's at its prompt.
    fn type_in(&self, id: &str, keys: &str) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            match self.ask(&Request::SendKeys { id: id.into(), text: keys.into() }) {
                Response::Ok => return,
                r => assert!(Instant::now() < until, "{r:?}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The shell in session `id` and the dinod it runs under, by pid, as the shell says them.
    fn pids(&self, id: &str, name: &str) -> (u32, u32) {
        let file = self.0.join(name);
        self.type_in(id, &format!("echo $$ $PPID > {}.part; mv {0}.part {0}\r", file.display()));
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(said) = std::fs::read_to_string(&file) {
                let mut pids = said.split_whitespace().map(|p| p.parse().unwrap());
                return (pids.next().unwrap(), pids.next().unwrap());
            }
            assert!(Instant::now() < until, "session {id}'s shell didn't run what was typed");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The folder session `id`'s shell said it is in.
    fn shell_cwd(&self, id: &str) -> Option<String> {
        let Response::State { sessions, .. } = self.ask(&Request::State) else { panic!("no state") };
        sessions.into_iter().find(|s| s.id == id)?.shell_cwd
    }

    fn running(&self) -> Vec<String> {
        let Response::State { sessions, .. } = self.ask(&Request::State) else { panic!("no state") };
        sessions.into_iter().filter(|s| !s.exited).map(|s| s.id).collect()
    }

    fn restart(&self) -> String {
        let out = self.dino(&["restart"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

/// How many descriptors process `pid` has open, of any kind.
fn open_files(pid: u32) -> usize {
    #[cfg(target_os = "macos")]
    {
        let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 4096];
        let bytes = (fds.len() * size_of::<libc::proc_fdinfo>()) as libc::c_int;
        // SAFETY: the list goes into `fds`, `bytes` long.
        let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
        got.max(0) as usize / size_of::<libc::proc_fdinfo>()
    }
    #[cfg(not(target_os = "macos"))]
    std::fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, Iterator::count)
}

impl Drop for Dir {
    fn drop(&mut self) {
        let sock = self.socket();
        if let Ok(mut s) = UnixStream::connect(&sock) {
            let _ = ipc::write_json(&mut s, &Request::Shutdown);
            let _ = ipc::read_frame(&mut s);
            for _ in 0..100 {
                if UnixStream::connect(&sock).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn sessions_go_on_in_their_terminals_when_dinod_becomes_another_dino() {
    let dir = Dir::new("keeps", None);
    let (open, closed) = (dir.shell(), dir.shell());
    // Its shell says something that only its screen keeps.
    dir.type_in(&open, "echo before-$((6 * 7))\r");
    // And where it is, as a shell with dino's integration does at each prompt.
    let says = r"cd /usr && printf '\033]7;file://localhost/usr\007'";
    dir.type_in(&open, &format!("{says}\r"));
    let (open_before, closed_before) = (dir.pids(&open, "open-1"), dir.pids(&closed, "closed-1"));
    assert_eq!(open_before.1, closed_before.1, "one dinod");
    assert_eq!(dir.shell_cwd(&open).as_deref(), Some("/usr"));
    // A program that isn't a dino that takes over is refused, and dinod goes on.
    assert!(matches!(dir.ask(&Request::Handover { exe: Some("/usr/bin/true".into()) }), Response::Error { .. }));
    // Closed, with time to undo it.
    assert!(matches!(dir.ask(&Request::Close { id: closed.clone(), undo_ms: 60_000 }), Response::Ok));

    let said = dir.restart();
    assert!(said.contains("kept running"), "{said}");
    assert_eq!(dir.pids(&open, "open-2"), open_before, "the same shell, under the same process");
    let Response::Text { text } = dir.ask(&Request::ReadSession { id: open.clone(), lines: None }) else { panic!("no screen") };
    assert!(text.contains("before-42"), "its screen from before: {text}");
    assert_eq!(dir.shell_cwd(&open).as_deref(), Some("/usr"), "the folder its shell is in");
    // The closed one is still closed, and comes back as it was.
    assert_eq!(dir.running(), std::slice::from_ref(&open));
    assert!(matches!(dir.ask(&Request::Reopen { id: closed.clone() }), Response::Ok));
    assert_eq!(dir.running(), [open.clone(), closed.clone()]);
    assert_eq!(dir.pids(&closed, "closed-2"), closed_before);

    // And again, from the dino that took over.
    assert!(dir.restart().contains("kept running"));
    assert_eq!(dir.pids(&open, "open-3"), open_before);
    assert_eq!(dir.pids(&closed, "closed-3"), closed_before);
}

/// An agent typed into a shell is mid-turn: it still is to the dino that takes over, which hasn't
/// seen its terminal written to yet and has none of its calls out (they ended with the dinod
/// before, and the agent makes them again). That alone read as a turn interrupted.
#[test]
fn a_turn_under_way_is_still_one_after_dinod_becomes_another_dino() {
    use std::io::{Read, Write};
    let dir = Dir::new("turn", None);
    let id = dir.shell();
    let activity = || {
        let Response::State { sessions, .. } = dir.ask(&Request::State) else { panic!("no state") };
        sessions.into_iter().find(|s| s.id == id).and_then(|s| s.activity)
    };
    // What it draws while it works, a line every two seconds; and its hook says a turn began.
    let draws = "while :; do printf .; sleep 2; done";
    dir.type_in(&id, &format!("{draws}\r"));
    let hooks = std::fs::read_to_string(dir.0.join(format!("dino/run/{id}/claude-hooks.json"))).unwrap();
    let url = hooks.split('"').find(|part| part.starts_with("http://127.0.0.1:")).expect("its hook's address");
    let (at, path) = url.trim_start_matches("http://").split_once('/').unwrap();
    let body = r#"{"hook_event_name":"UserPromptSubmit","prompt":"count"}"#;
    let mut hook = std::net::TcpStream::connect(at).unwrap();
    write!(hook, "POST /{path} HTTP/1.1\r\nHost: {at}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut answer = String::new();
    let _ = hook.read_to_string(&mut answer);
    assert!(answer.starts_with("HTTP/1.1 200"), "{}", answer.lines().next().unwrap_or_default());
    // It shows as working, which on a busy machine isn't yet so when the hook has its answer.
    let until = Instant::now() + Duration::from_secs(15);
    while activity().as_deref() != Some("working") {
        assert!(Instant::now() < until, "the turn never showed as one: {:?}", activity());
        std::thread::sleep(Duration::from_millis(50));
    }

    assert!(dir.restart().contains("kept running"));
    for _ in 0..30 {
        assert_eq!(activity().as_deref(), Some("working"));
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A tmux server on a socket of the test's own, ended with what runs in it.
struct Tmux<'a>(&'a Dir, PathBuf);

impl Tmux<'_> {
    /// Its folder for sockets is the test's too.
    const NAME: &'static str = "outlives";

    fn run(&self, args: &[&str]) -> String {
        let mut cmd = self.0.command(self.1.to_str().unwrap(), &["-L", Self::NAME]);
        let out = cmd.env("TMUX_TMPDIR", &self.0.0).args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

impl Drop for Tmux<'_> {
    fn drop(&mut self) {
        self.run(&["kill-server"]);
    }
}

/// A tmux server started in a session outlives it, as it does any terminal's: through a hand-over,
/// the session's close and dinod's end. With its client in front, closing the tab would stop
/// nothing, so nothing is said to run there (the app asks first when something is); a program in
/// front is said, as ever.
#[test]
fn a_tmux_started_in_a_session_outlives_it() {
    let Some(bin) = ["/opt/homebrew/bin/tmux", "/usr/local/bin/tmux", "/usr/bin/tmux"].iter().map(PathBuf::from).find(|p| p.exists()) else {
        eprintln!("skipped: needs tmux");
        return;
    };
    let dir = Dir::new("tmux", None);
    let tmux = Tmux(&dir, bin);
    let wait = |what: &str, is: &dyn Fn() -> bool| {
        let until = Instant::now() + Duration::from_secs(30);
        while !is() {
            assert!(Instant::now() < until, "never: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let said = |id: &str| {
        let Response::Foreground { foreground } = dir.ask(&Request::Foreground { id: id.into() }) else { panic!("no foreground") };
        let Response::State { sessions, .. } = dir.ask(&Request::State) else { panic!("no state") };
        let s = sessions.into_iter().find(|s| s.id == id).unwrap();
        (foreground.map(|f| f.name), s.running, s.foreground.map(|f| f.name))
    };
    let typed = format!("TMUX_TMPDIR={} {} -L {} -f /dev/null", dir.0.display(), tmux.1.display(), Tmux::NAME);

    let (tab, other) = (dir.shell(), dir.shell());
    dir.type_in(&other, "sleep 600\r");
    wait("a program in front is said", &|| said(&other) == (Some("sleep".into()), true, Some("sleep".into())));
    dir.type_in(&tab, &format!("{typed} new -s work 'exec sleep 601'\r"));
    wait("its client is in front", &|| tmux.run(&["list-clients", "-F", "#{client_session}"]) == "work");
    // And one nothing is attached to, as an agent starts them.
    tmux.run(&["new-session", "-d", "-s", "job", "exec sleep 602"]);
    let runs = || tmux.run(&["list-panes", "-a", "-F", "#{session_name} #{pane_pid}"]);
    let before = runs();
    assert_eq!(before.lines().count(), 2, "{before}");
    let nothing_said = |when: &str| {
        // Longer than dinod takes to look at its shells again.
        for _ in 0..30 {
            assert_eq!(said(&tab), (None, false, None), "{when}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    nothing_said("attached");

    assert!(dir.restart().contains("kept running"));
    nothing_said("after a hand-over");
    assert_eq!(tmux.run(&["list-clients", "-F", "#{client_session}"]), "work", "its client goes on too");

    // Longer than dinod waits before it kills what doesn't end.
    let outlives = |what: &str| {
        for _ in 0..80 {
            assert_eq!(runs(), before, "{what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    assert!(dir.dino(&["kill", &tab]).status.success());
    wait("its client left", &|| tmux.run(&["list-clients"]).is_empty());
    outlives("the session closed");
    dir.type_in(&dir.shell(), &format!("{typed} attach -t job\r"));
    wait("a client again", &|| tmux.run(&["list-clients", "-F", "#{client_session}"]) == "job");
    assert!(dir.dino(&["stop"]).status.success());
    wait("dinod stopped", &|| UnixStream::connect(dir.socket()).is_err());
    // Starts it again, the sessions before with it.
    dir.shell();
    outlives("dinod stopped and started");
}

/// Text typed into a session and not sent is still known to be there to the dino that takes
/// over: a message from the user waits for it rather than join it.
#[test]
fn unsent_text_is_still_unsent_after_dinod_becomes_another_dino() {
    let dir = Dir::new("draft", None);
    let id = dir.shell();
    let unsent = || {
        let Response::State { sessions, .. } = dir.ask(&Request::State) else { panic!("no state") };
        sessions.into_iter().find(|s| s.id == id).unwrap().unsent
    };
    assert!(!unsent());
    dir.type_in(&id, "echo half");
    assert!(unsent());
    assert!(dir.restart().contains("kept running"));
    assert!(unsent(), "the dino that took over knows of it");
    // Sent.
    dir.type_in(&id, "\r");
    assert!(!unsent());
}

/// The dino that takes over ends rather than hold the sessions where nothing reaches them: dinod
/// is started afresh, and they resume.
fn resumes_when_the_dino_taking_over(fails: &'static str) {
    let dir = Dir::new(fails, Some(fails));
    let id = dir.shell();
    let before = dir.pids(&id, "1");
    let said = dir.restart();
    assert!(said.contains("your sessions resume"), "{said}");
    assert_eq!(dir.running(), std::slice::from_ref(&id));
    let after = dir.pids(&id, "2");
    assert!(after.0 != before.0 && after.1 != before.1, "a new shell under a new dinod: {before:?} then {after:?}");
}

#[test]
fn sessions_resume_when_the_dino_taking_over_cannot_read_what_it_was_handed() {
    resumes_when_the_dino_taking_over("unreadable");
}

#[test]
fn sessions_resume_when_the_dino_taking_over_never_gets_to_serving() {
    resumes_when_the_dino_taking_over("hangs");
}

/// A dinod from before this, which doesn't know the request: it says so and stops when asked to.
fn older(socket: PathBuf) -> std::thread::JoinHandle<Vec<String>> {
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        let mut asked = vec![];
        for mut s in listener.incoming().flatten() {
            let Ok((_, body)) = ipc::read_frame(&mut s) else { continue };
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let kind = request["type"].as_str().unwrap_or_default().to_string();
            let stop = kind == "shutdown";
            let answer = if stop { Response::Ok } else { Response::Error { message: format!("bad request: unknown variant `{kind}`") } };
            asked.push(kind);
            if stop {
                let _ = std::fs::remove_file(&socket);
            }
            ipc::write_json(&mut s, &answer).unwrap();
            if stop {
                break;
            }
        }
        asked
    })
}

/// A dinod from before this is stopped and started, as it always was.
#[test]
fn a_dinod_that_cannot_hand_over_is_stopped_and_started() {
    let dir = Dir::new("older", None);
    let older = older(dir.socket());
    let said = dir.restart();
    assert_eq!(older.join().unwrap(), ["handover", "shutdown"]);
    assert!(said.contains("your sessions resume") && said.contains("unknown variant"), "{said}");
    assert!(matches!(dir.ask(&Request::Version), Response::Version { .. }), "dinod started");
}

/// The app asks for it to be left stopped instead (`--or-stop`): it starts dinod itself, having
/// registered its launch agent again, as it did before dinod could become another dino.
#[test]
fn a_dinod_that_cannot_hand_over_is_left_stopped_when_asked() {
    let dir = Dir::new("left", None);
    let older = older(dir.socket());
    let out = dir.dino(&["restart", "--or-stop"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.starts_with("Stopped dino's background service") && said.contains("unknown variant"), "{said}");
    assert_eq!(older.join().unwrap(), ["handover", "shutdown"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(UnixStream::connect(dir.socket()).is_err(), "dinod was started");
    // And one that isn't running stays so.
    assert!(String::from_utf8_lossy(&dir.dino(&["restart", "--or-stop"]).stdout).contains("isn't running"));
    assert!(UnixStream::connect(dir.socket()).is_err(), "dinod was started");
}

/// A dinod that ends once asked, letting go of every connection as soon as it's made, is waited out:
/// `dino restart` says how it went, not "Invalid argument" (macOS's answer to a timeout set on one).
#[test]
fn a_dinod_letting_go_of_every_connection_is_waited_out() {
    let dir = Dir::new("lets-go", None);
    let (listener, socket) = (UnixListener::bind(dir.socket()).unwrap(), dir.socket());
    let ending = std::thread::spawn(move || {
        drop(ipc::read_frame(&mut listener.accept().unwrap().0).unwrap());
        listener.set_nonblocking(true).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        let mut let_go = 0;
        while Instant::now() < until {
            let_go += listener.accept().is_ok() as u32;
        }
        let _ = std::fs::remove_file(&socket);
        let_go
    });
    let out = dir.dino(&["restart", "--or-stop"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("couldn't take the running sessions over"), "{said}{}", String::from_utf8_lossy(&out.stderr));
    assert!(ending.join().unwrap() > 0);
}

/// A dinod that neither answers nor lets go isn't waited for without end: what an update runs
/// after `dino restart` (the app opening again) still comes.
#[test]
fn a_dinod_that_never_answers_is_not_waited_for_without_end() {
    let dir = Dir::new("stuck", None);
    let listener = UnixListener::bind(dir.socket()).unwrap();
    let stuck = std::thread::spawn(move || {
        let (held, _) = listener.accept().unwrap();
        std::thread::sleep(Duration::from_secs(40));
        drop(held);
    });
    let since = Instant::now();
    let out = dir.dino(&["restart"]);
    assert!(!out.status.success() && since.elapsed() < Duration::from_secs(35), "{:?} after {:?}", out.status, since.elapsed());
    assert!(String::from_utf8_lossy(&out.stderr).contains("didn't answer"), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = std::fs::remove_file(dir.socket());
    drop(stuck);
}

/// Only what dinod hands over stays open in the dino it becomes: what a library had opened
/// besides without close-on-exec (macOS's network sockets; here dinod opens one itself each time)
/// was one more open file in every dinod after.
#[test]
fn no_more_files_are_open_after_each_time_dinod_becomes_another_dino() {
    let dir = Dir::new("files", Some("open"));
    let id = dir.shell();
    let (shell, dinod) = dir.pids(&id, "before");
    // Its count once it has settled after becoming this dino, the middle one of a few looks (a
    // connection, a look at a repository come and go, and its own connections come a moment later).
    let settled = |n: &str| {
        assert!(dir.restart().contains("kept running"));
        assert_eq!(dir.pids(&id, n), (shell, dinod));
        let mut looks: Vec<usize> = (0..20).map(|_| (std::thread::sleep(Duration::from_millis(100)), open_files(dinod)).1).collect();
        looks.sort_unstable();
        looks[looks.len() / 2]
    };
    let first = settled("first");
    let later = [settled("second"), settled("third"), settled("fourth")];
    assert!(first > 0 && later.iter().all(|n| *n <= first), "open files after the first time: {first}; after the next three: {later:?}");
}

/// `dino stop` while dinod is becoming another dino (an update's restart): it stops, rather than
/// answer that it did and go on as the new dino; and what asked for the restart leaves it stopped,
/// as whoever typed `dino stop` wants it.
#[test]
fn a_stop_asked_while_dinod_becomes_another_dino_stops_it_for_good() {
    // In this test dinod waits, about to become the other dino, until a stop is asked.
    let dir = std::sync::Arc::new(Dir::new("stop", Some("stop")));
    let id = dir.shell();
    let (shell, dinod) = dir.pids(&id, "before");
    let alive = |pid: u32| Command::new("/bin/kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().unwrap().success();

    let restarting = std::thread::spawn({
        let dir = dir.clone();
        move || dir.restart()
    });
    let until = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(dir.0.join("dino/dinod.log")).unwrap_or_default().contains("to become") {
        assert!(Instant::now() < until, "dinod wasn't asked to become another dino");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(dir.dino(&["stop"]).status.success());
    let said = restarting.join().unwrap();
    assert!(said.contains("asked to stop meanwhile"), "{said}");
    // It answers, then closes its sessions and ends; nothing starts it again.
    let until = Instant::now() + Duration::from_secs(10);
    while alive(dinod) || alive(shell) {
        assert!(Instant::now() < until, "dinod {dinod} or its shell {shell} went on after dino stop");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(UnixStream::connect(dir.socket()).is_err(), "dinod was started again after dino stop");
}

/// Under launchd dinod is kept by the app's executable, which an update replaces too. Only one
/// kept by an executable that says it can become the new one hands its sessions over, and it
/// tells that executable to once dinod itself is the new dino.
#[test]
fn what_keeps_dinod_is_told_to_become_the_new_app_once_dinod_is_the_new_dino() {
    let keeps = r#"trap 'echo told > "$TOLD"' USR2; "$DINO" daemon > /dev/null 2>&1 & while kill -0 $! 2> /dev/null; do wait; done"#;
    // As launchd starts it: with the launch agent's name (none is registered under this one).
    let kept = |dir: &Dir, becomes: bool| {
        let mut host = dir.command("/bin/sh", &["-c", keeps]);
        host.env("DINO", env!("CARGO_BIN_EXE_dino")).env("TOLD", dir.0.join("told")).env(dino_core::LAUNCHD_ENV, "dev.dino.test.restart");
        if becomes {
            host.env("DINO_HOST_BECOMES", "1");
        }
        let host = host.spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while UnixStream::connect(dir.socket()).is_err() {
            assert!(Instant::now() < until, "dinod didn't start");
            std::thread::sleep(Duration::from_millis(50));
        }
        host
    };
    let version = |dir: &Dir| {
        let Response::Version { handover, took_over, launchd, .. } = dir.ask(&Request::Version) else { panic!("no version") };
        assert_eq!(launchd.as_deref(), Some("dev.dino.test.restart"));
        (handover, took_over)
    };

    // Kept by something that can't: an app has to stop it to update it.
    let plain = Dir::new("plain-host", None);
    let mut host = kept(&plain, false);
    assert_eq!(version(&plain), (None, false));
    drop(plain);
    host.wait().unwrap();

    let dir = Dir::new("host", None);
    let told = dir.0.join("told");
    let mut host = kept(&dir, true);
    let format: u32 = String::from_utf8_lossy(&dir.dino(&["handover-format"]).stdout).trim().parse().unwrap();
    assert_eq!(version(&dir), (Some(format), false));
    let id = dir.shell();
    let (shell, _) = dir.pids(&id, "before");

    assert!(dir.restart().contains("kept running"));
    let until = Instant::now() + Duration::from_secs(10);
    while !told.exists() {
        assert!(Instant::now() < until, "what keeps dinod wasn't told");
        std::thread::sleep(Duration::from_millis(50));
    }
    // It can again, as the dino it became: what keeps it said so to the one before.
    assert_eq!(version(&dir), (Some(format), true));
    // The shell it types into doesn't know of any of it.
    assert_eq!(dir.pids(&id, "after").0, shell);

    drop(dir);
    host.wait().unwrap();
}
