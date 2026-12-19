//! `dino restart`, as an update runs it once the new dino is in place: dinod becomes that dino in
//! place and its sessions go on in their terminals, the same programs; whenever that doesn't come
//! through, dinod starts as after `dino stop` and they resume.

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
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color")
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

    /// The shell in session `id` and the dinod it runs under, by pid, as the shell says them.
    fn pids(&self, id: &str, name: &str) -> (u32, u32) {
        let file = self.0.join(name);
        let typed = self.ask(&Request::SendInput { id: id.into(), text: format!("echo $$ $PPID > {}.part; mv {0}.part {0}", file.display()), submit: true });
        assert!(matches!(typed, Response::Ok), "{typed:?}");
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
    assert!(matches!(dir.ask(&Request::SendInput { id: open.clone(), text: "echo before-$((6 * 7))".into(), submit: true }), Response::Ok));
    let (open_before, closed_before) = (dir.pids(&open, "open-1"), dir.pids(&closed, "closed-1"));
    assert_eq!(open_before.1, closed_before.1, "one dinod");
    // A program that isn't a dino that takes over is refused, and dinod goes on.
    assert!(matches!(dir.ask(&Request::Handover { exe: Some("/usr/bin/true".into()) }), Response::Error { .. }));
    // Closed, with time to undo it.
    assert!(matches!(dir.ask(&Request::Close { id: closed.clone(), undo_ms: 60_000 }), Response::Ok));

    let said = dir.restart();
    assert!(said.contains("kept running"), "{said}");
    assert_eq!(dir.pids(&open, "open-2"), open_before, "the same shell, under the same process");
    let Response::Text { text } = dir.ask(&Request::ReadSession { id: open.clone(), lines: None }) else { panic!("no screen") };
    assert!(text.contains("before-42"), "its screen from before: {text}");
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

/// A dinod from before this (it doesn't know the request) is stopped and started, as it always was.
#[test]
fn a_dinod_that_cannot_hand_over_is_stopped_and_started() {
    let dir = Dir::new("older", None);
    let socket = dir.socket();
    let listener = UnixListener::bind(&socket).unwrap();
    let older = std::thread::spawn(move || {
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
    });
    let said = dir.restart();
    assert_eq!(older.join().unwrap(), ["handover", "shutdown"]);
    assert!(said.contains("your sessions resume") && said.contains("unknown variant"), "{said}");
    assert!(matches!(dir.ask(&Request::Version), Response::Version { .. }), "dinod started");
}

/// `dino stop` while dinod is becoming another dino: it stops, rather than answer that it did and
/// go on as the new dino.
#[test]
fn a_stop_asked_while_dinod_becomes_another_dino_stops_it() {
    let dir = std::sync::Arc::new(Dir::new("stop", Some("slow")));
    let id = dir.shell();
    let (_, dinod) = dir.pids(&id, "before");

    let restarting = std::thread::spawn({
        let dir = dir.clone();
        move || dir.restart()
    });
    std::thread::sleep(Duration::from_millis(400));
    assert!(dir.dino(&["stop"]).status.success());
    // It answers, then closes its sessions and ends.
    let until = Instant::now() + Duration::from_secs(10);
    while Command::new("/bin/kill").args(["-0", &dinod.to_string()]).stderr(Stdio::null()).status().unwrap().success() {
        assert!(Instant::now() < until, "dinod {dinod} went on after dino stop");
        std::thread::sleep(Duration::from_millis(50));
    }
    // What asked it to restart starts it again, as after any hand-over that didn't come through.
    let said = restarting.join().unwrap();
    assert!(said.contains("resume") && said.contains("asked to stop"), "{said}");
}

/// Under launchd dinod is kept by the app's executable, which an update replaces too: it says it
/// can become the new one, and dinod tells it to once dinod itself has.
#[test]
fn what_keeps_dinod_is_told_to_become_the_new_app_once_dinod_is_the_new_dino() {
    let dir = Dir::new("host", None);
    let told = dir.0.join("told");
    let keeps = r#"trap 'echo told > "$TOLD"' USR2; "$DINO" daemon > /dev/null 2>&1 & while kill -0 $! 2> /dev/null; do wait; done"#;
    let mut host = dir.command("/bin/sh", &["-c", keeps]).env("DINO", env!("CARGO_BIN_EXE_dino")).env("TOLD", &told).env("DINO_HOST_BECOMES", "1").spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while UnixStream::connect(dir.socket()).is_err() {
        assert!(Instant::now() < until, "dinod didn't start");
        std::thread::sleep(Duration::from_millis(50));
    }
    let Response::Version { keeps_sessions, took_over, .. } = dir.ask(&Request::Version) else { panic!("no version") };
    assert!(keeps_sessions && !took_over);
    let id = dir.shell();
    let (shell, _) = dir.pids(&id, "before");

    assert!(dir.restart().contains("kept running"));
    let until = Instant::now() + Duration::from_secs(10);
    while !told.exists() {
        assert!(Instant::now() < until, "what keeps dinod wasn't told");
        std::thread::sleep(Duration::from_millis(50));
    }
    let Response::Version { keeps_sessions, took_over, .. } = dir.ask(&Request::Version) else { panic!("no version") };
    assert!(keeps_sessions && took_over);
    // The shell it types into doesn't know of any of it.
    assert!(std::fs::read_to_string(&told).is_ok() && dir.pids(&id, "after").0 == shell);

    drop(dir);
    host.wait().unwrap();
}
