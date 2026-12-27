//! `dino attach --fresh`, as the app's panes, the quick terminal and tmux windows run it.

include!("../../../scripts/test_home.rs");

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// A folder of its own, and whatever dinod got started in it stopped.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let sock = self.0.join("dino/dinod.sock");
        if let Ok(mut s) = UnixStream::connect(&sock) {
            let _ = dino_core::ipc::write_json(&mut s, &dino_core::ipc::Request::Shutdown);
            let _ = dino_core::ipc::read_frame(&mut s);
            for _ in 0..100 {
                if UnixStream::connect(&sock).is_err() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Ghostty runs a pane's command under login(1), which sets HOME to the user's own: a dinod a pane
/// started would run a second dino (a test's own HOME and DINO_HOME) in the user's home, and
/// resume its sessions there (#23). Starting dinod is for what made the pane.
#[test]
fn a_panes_attach_never_starts_dinod() {
    let dir = Dir(std::env::temp_dir().join(format!("dino-attach-test-{}", std::process::id())));
    let dino_home = dir.0.join("dino");
    std::fs::create_dir_all(dir.0.join("home")).unwrap();
    std::fs::create_dir_all(&dino_home).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_dino"))
        .args(["attach", "--fresh", "1"])
        .env_clear()
        .env("HOME", dir.0.join("home"))
        .env("DINO_HOME", &dino_home)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("dinod isn't running"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!dino_home.join("dinod.sock").exists(), "a pane's attach started dinod");
    assert!(!dino_home.join("dinod.log").exists(), "a pane's attach started dinod");
}

/// A pane whose terminal goes (its window closed, or the app quit while the session wrote to it)
/// ends, and quietly: no panic (an abort, and a crash report, in a release build) on telling a
/// terminal that isn't there any more. The session runs on in dinod.
#[test]
fn a_pane_whose_terminal_closes_ends_quietly() {
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};

    use dino_core::ipc::{self, Request, Response};

    // In /tmp: a socket's path is at most 104 bytes.
    let dir = Dir(PathBuf::from("/tmp").join(format!("dino-attach-closes-{}", std::process::id())));
    for d in ["home/Library", "dino"] {
        std::fs::create_dir_all(dir.0.join(d)).unwrap();
    }
    // Nothing started here registers with launchd, or sets up the Mac's agents.
    std::fs::write(dir.0.join("home/Library/LaunchAgents"), "").unwrap();
    std::fs::write(dir.0.join("dino/settings.toml"), "[machine]\ncomputer_use = false\n").unwrap();
    let dino = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dino"));
        cmd.args(args)
            .env_clear()
            .env("HOME", dir.0.join("home"))
            .env("ZDOTDIR", dir.0.join("home"))
            .env("HISTFILE", "/dev/null")
            .env("DINO_HOME", dir.0.join("dino"))
            .env("PATH", "/usr/bin:/bin")
            // One with a line editor, to type at: macOS's sh is bash, Linux's is often dash, which has none.
            .env("SHELL", if cfg!(target_os = "macos") { "/bin/sh" } else { "/bin/bash" })
            .env("TERM", "xterm-256color")
            .current_dir(dir.0.join("home"));
        cmd
    };
    let new = dino(&["new", "shell"]).stdin(Stdio::null()).output().unwrap();
    assert!(new.status.success(), "{}", String::from_utf8_lossy(&new.stderr));
    let id = String::from_utf8_lossy(&new.stdout).trim().to_string();

    // A terminal, as Ghostty's pane is: the pane's program isn't its session's leader (login(1)
    // is), so it isn't sent SIGHUP as the terminal goes.
    let (mut master, mut slave) = (0, 0);
    // SAFETY: two descriptors out, owned below.
    assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) }, 0);
    // Only the test has the terminal's end: attach mustn't keep it open for itself.
    // SAFETY: a flag on a descriptor just opened.
    unsafe { libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) };
    let (master, slave) = unsafe { (std::fs::File::from(OwnedFd::from_raw_fd(master)), OwnedFd::from_raw_fd(slave)) };
    let mut attach = dino(&["attach", "--fresh", &id]);
    attach.stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave.try_clone().unwrap());
    // SAFETY: only setsid between fork and exec. No terminal of the test's, nor this one, controls it.
    unsafe { attach.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }) };
    let mut attach = attach.spawn().unwrap();
    drop(slave);
    // Attached: what it shows comes.
    let mut master = master;
    let mut buf = [0u8; 4096];
    assert!(master.read(&mut buf).unwrap() > 0);
    // The session writing all the while.
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let mut s = std::os::unix::net::UnixStream::connect(dir.0.join("dino").join(ipc::SOCKET_NAME)).unwrap();
        ipc::write_json(&mut s, &Request::SendKeys { id: id.clone(), text: "while :; do echo tick; sleep 0.05; done\r".into() }).unwrap();
        let (_, body) = ipc::read_frame(&mut s).unwrap();
        match serde_json::from_slice(&body).unwrap() {
            Response::Ok => break,
            // Not at its prompt yet.
            r => assert!(Instant::now() < until, "{r:?}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("tick\r\ntick") {
        assert!(Instant::now() < until, "the session's output never came: {:?}", String::from_utf8_lossy(&seen));
        let n = master.read(&mut buf).unwrap();
        seen.extend_from_slice(&buf[..n]);
    }
    // The terminal goes.
    drop(master);
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = attach.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < until, "attach still runs with its terminal gone");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0), "ended by itself, quietly: {status:?}");
}

/// A command whose terminal has gone says what went wrong to nobody, rather than panicking on
/// it (an abort, and a crash report, in a release build): it fails as it would have.
#[test]
fn an_error_with_no_terminal_to_say_it_on_is_no_crash() {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    let dir = Dir(std::env::temp_dir().join(format!("dino-attach-gone-{}", std::process::id())));
    std::fs::create_dir_all(dir.0.join("home")).unwrap();
    std::fs::create_dir_all(dir.0.join("dino")).unwrap();
    let (mut master, mut slave) = (0, 0);
    // SAFETY: two descriptors out, owned below.
    assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) }, 0);
    // The terminal gone before it starts.
    // SAFETY: closed once, here.
    unsafe { libc::close(master) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dino"));
    cmd.args(["attach", "--fresh", "1"])
        .env_clear()
        .env("HOME", dir.0.join("home"))
        .env("DINO_HOME", dir.0.join("dino"))
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    // SAFETY: only setsid between fork and exec, so the test's own terminal isn't this one's.
    unsafe { cmd.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }) };
    let status = cmd.status().unwrap();
    assert_eq!(status.code(), Some(1), "failed, without a panic: {status:?}");
}

/// Input from elsewhere that ends (a pipe, /dev/null) ends attach, and leaves the terminal it
/// draws in as it found it: out of raw mode, its modes undone. Before, it exited raw, and the
/// shell after it took no Enter.
#[test]
fn input_that_ends_leaves_the_terminal_as_it_was() {
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};

    let dir = Dir(PathBuf::from("/tmp").join(format!("dino-attach-eof-{}", std::process::id())));
    for d in ["home/Library", "dino"] {
        std::fs::create_dir_all(dir.0.join(d)).unwrap();
    }
    std::fs::write(dir.0.join("home/Library/LaunchAgents"), "").unwrap();
    std::fs::write(dir.0.join("dino/settings.toml"), "[machine]\ncomputer_use = false\n").unwrap();
    let run = |program: &str| {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("HOME", dir.0.join("home"))
            .env("ZDOTDIR", dir.0.join("home"))
            .env("HISTFILE", "/dev/null")
            .env("DINO_HOME", dir.0.join("dino"))
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color")
            .current_dir(dir.0.join("home"));
        cmd
    };
    let new = run(env!("CARGO_BIN_EXE_dino")).args(["new", "shell"]).stdin(Stdio::null()).output().unwrap();
    assert!(new.status.success(), "{}", String::from_utf8_lossy(&new.stderr));
    let id = String::from_utf8_lossy(&new.stdout).trim().to_string();

    let (mut master, mut slave) = (0, 0);
    // SAFETY: two descriptors out, owned below.
    assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) }, 0);
    // SAFETY: flags on a descriptor just opened.
    unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK);
    }
    let (mut master, slave) = unsafe { (std::fs::File::from(OwnedFd::from_raw_fd(master)), OwnedFd::from_raw_fd(slave)) };
    // Under a shell that then says how the terminal was left (attach as its session's leader would
    // take the terminal with it as it exits), its input not the terminal: raw mode is set on the
    // terminal it runs in, /dev/tty.
    let mut sh = run("/bin/sh");
    sh.args(["-c", r#""$0" attach --fresh "$1"; echo "attach ended: $?"; stty -a </dev/tty"#, env!("CARGO_BIN_EXE_dino"), &id]);
    sh.stdin(Stdio::null()).stdout(slave.try_clone().unwrap()).stderr(slave.try_clone().unwrap());
    // SAFETY: setsid and taking the terminal as its own, between fork and exec.
    unsafe {
        sh.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(1, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
    let mut sh = sh.spawn().unwrap();
    drop(slave);
    // Read as a terminal does, or its writes wait for room.
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    let mut drain = |seen: &mut Vec<u8>| {
        while let Ok(n @ 1..) = master.read(&mut buf) {
            seen.extend_from_slice(&buf[..n]);
        }
    };
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        drain(&mut seen);
        if sh.try_wait().unwrap().is_some() {
            break;
        }
        assert!(Instant::now() < until, "attach still runs with its input over: {:?}", String::from_utf8_lossy(&seen));
        std::thread::sleep(Duration::from_millis(20));
    }
    drain(&mut seen);
    let said = String::from_utf8_lossy(&seen);
    assert!(said.contains("attach ended: 0"), "{said:?}");
    let after = &said[said.find("attach ended").unwrap()..];
    // Whole words: some `stty`s print a line for each on a terminal with no width.
    let on = |mode: &str| after.split_whitespace().any(|w| w.trim_end_matches(';') == mode);
    assert!(on("icanon") && on("echo"), "left in raw mode: {after:?}");
    assert!(said.contains("\x1b[?1004l"), "its focus reports left on: {said:?}");
}

/// `dino attach` in a terminal of its own, on a stand-in for dinod: under a shell that then says how
/// it ended and how it left the terminal.
struct Pane {
    // Before the folder, whose own drop asks what answers there to stop.
    dinod: std::os::unix::net::UnixListener,
    dir: Dir,
    master: std::fs::File,
    sh: std::process::Child,
    seen: Vec<u8>,
}

impl Pane {
    fn new(name: &str) -> Pane {
        Pane::with(name, dino_core::ipc::SOCKET_NAME, "--fresh")
    }

    /// The same, the stand-in at `socket`, attach given `flag`.
    fn with(name: &str, socket: &str, flag: &str) -> Pane {
        use std::os::fd::{FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        // In /tmp: a socket's path is at most 104 bytes.
        let dir = Dir(PathBuf::from("/tmp").join(format!("dino-attach-{name}-{}", std::process::id())));
        std::fs::create_dir_all(dir.0.join("dino")).unwrap();
        let dinod = std::os::unix::net::UnixListener::bind(dir.0.join("dino").join(socket)).unwrap();
        // Nothing started here registers with launchd, or sets up the Mac's agents.
        std::fs::create_dir_all(dir.0.join("Library")).unwrap();
        std::fs::write(dir.0.join("Library/LaunchAgents"), "").unwrap();
        std::fs::write(dir.0.join("dino/settings.toml"), "[machine]\ncomputer_use = false\n[machine.build_cache]\nenabled = false\n").unwrap();
        let (mut master, mut slave) = (0, 0);
        // SAFETY: two descriptors out, owned below; flags on one of them.
        let (master, slave) = unsafe {
            assert_eq!(libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()), 0);
            libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK);
            (std::fs::File::from(OwnedFd::from_raw_fd(master)), OwnedFd::from_raw_fd(slave))
        };
        let mut sh = Command::new("/bin/sh");
        sh.args(["-c", r#""$0" attach $1 1; echo "ended: $?"; stty -a"#, env!("CARGO_BIN_EXE_dino"), flag]);
        sh.env_clear().env("HOME", &dir.0).env("DINO_HOME", dir.0.join("dino")).env("PATH", "/usr/bin:/bin").env("TERM", "xterm-256color");
        sh.stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave);
        // SAFETY: setsid and taking the terminal as its own, between fork and exec.
        unsafe { sh.pre_exec(|| if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }) };
        let sh = sh.spawn().unwrap();
        Pane { dinod, dir, master, sh, seen: vec![] }
    }

    fn keys(&mut self, keys: &[u8]) {
        use std::io::Write;
        self.master.write_all(keys).unwrap();
    }

    /// Whether `done` comes within `secs`, its output read as a terminal does meanwhile.
    fn within(&mut self, secs: u64, mut done: impl FnMut(&mut Pane) -> bool) -> bool {
        use std::io::Read;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        loop {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = self.master.read(&mut buf) {
                self.seen.extend_from_slice(&buf[..n]);
            }
            if done(self) {
                return true;
            }
            if std::time::Instant::now() > until {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Its terminal is raw: it makes nothing of keys itself.
    fn raw(&self) -> bool {
        use std::os::fd::AsRawFd;
        // SAFETY: tcgetattr fills one termios.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            libc::tcgetattr(self.master.as_raw_fd(), &mut t) == 0 && t.c_lflag & (libc::ICANON | libc::ISIG) == 0
        }
    }

    /// dinod's side of an attach, asked for and not answered yet.
    fn asked(&self) -> UnixStream {
        let (mut s, _) = self.dinod.accept().unwrap();
        dino_core::ipc::read_frame(&mut s).unwrap();
        s
    }

    /// It ended with `code`, its terminal as it was before.
    fn ended(&mut self, code: i32) {
        let over = self.within(15, |p| p.sh.try_wait().unwrap().is_some());
        self.within(0, |_| true);
        let said = String::from_utf8_lossy(&self.seen).into_owned();
        assert!(over && said.contains(&format!("ended: {code}\r\n")), "over {over}, not with {code}: {said:?}");
        let after = &said[said.find("ended: ").unwrap()..];
        for mode in ["icanon", "echo", "isig", "icrnl", "opost"] {
            assert!(after.split_whitespace().any(|w| w.trim_end_matches(';') == mode), "left without {mode}: {after:?}");
        }
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        let _ = self.sh.kill();
        // Read meanwhile: it can't go while its terminal has something to show.
        self.within(10, |p| p.sh.try_wait().is_ok_and(|s| s.is_some()));
    }
}

/// What's typed in a pane from the moment it's shown reaches its program, once and in order, however
/// long dinod (another Mac's, over a tunnel) takes to answer: Enter as Enter, not a line feed that
/// leaves a message unsent, and Ctrl-C and Ctrl-Z as keys of the program's.
#[test]
fn keys_typed_before_dinod_answers_reach_the_program() {
    use dino_core::ipc::{self, Response};
    use std::time::Duration;
    for ms in [0u64, 40, 400] {
        let mut p = Pane::new(&format!("early-{ms}"));
        // Before it's up, even.
        std::thread::sleep(Duration::from_millis(5));
        p.keys(b"hi\r");
        let mut dinod = p.asked();
        p.within(2, |p| p.raw());
        p.keys(b"a\x03\x1ab\r");
        std::thread::sleep(Duration::from_millis(ms));
        ipc::write_json(&mut dinod, &Response::Ok).unwrap();
        p.within(0, |_| true);
        std::thread::sleep(Duration::from_millis(50));
        p.keys(b"later\r");
        dinod.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = Vec::new();
        while !got.ends_with(b"later\r") {
            match ipc::read_frame(&mut dinod) {
                Ok((ipc::DATA, keys)) => got.extend(keys),
                Ok(_) => {}
                Err(e) => panic!("{ms} ms: {e}, after {:?}; {:?}", String::from_utf8_lossy(&got), String::from_utf8_lossy(&p.seen)),
            }
        }
        assert_eq!(String::from_utf8_lossy(&got), "hi\ra\x03\x1ab\rlater\r", "{ms} ms");
        // Removed: over, and nothing to come back to.
        ipc::write_frame(&mut dinod, ipc::EXIT, b"").unwrap();
        p.ended(0);
    }
}

/// However an attach ends before it's under way, its terminal is left as it was found: turned down,
/// dinod gone, Ctrl-C while dinod says nothing or goes and comes, a signal.
#[test]
fn an_attach_that_comes_to_nothing_leaves_the_terminal_as_it_was() {
    use dino_core::ipc::{self, Response};
    let mut p = Pane::new("refused");
    let mut dinod = p.asked();
    assert!(p.within(5, |p| p.raw()));
    ipc::write_json(&mut dinod, &Response::Error { message: "no session 1".into() }).unwrap();
    p.ended(1);
    assert!(String::from_utf8_lossy(&p.seen).contains("no session 1"));

    let mut p = Pane::new("silent");
    let _dinod = p.asked();
    assert!(p.within(5, |p| p.raw()));
    p.keys(b"\x03");
    p.ended(130);

    // Each try let go before it's answered, as while dinod starts again.
    let mut p = Pane::new("dropped");
    drop(p.asked());
    let again = p.dinod.try_clone().unwrap();
    std::thread::spawn(move || again.incoming().for_each(drop));
    assert!(p.within(5, |p| p.raw()));
    p.keys(b"\x03");
    p.ended(130);

    let mut p = Pane::new("gone");
    std::fs::remove_file(p.dir.0.join("dino").join(ipc::SOCKET_NAME)).unwrap();
    p.ended(1);

    for attached in [false, true] {
        let mut p = Pane::new(&format!("signal-{attached}"));
        let mut dinod = p.asked();
        assert!(p.within(5, |p| p.raw()));
        if attached {
            ipc::write_json(&mut dinod, &Response::Ok).unwrap();
            assert!(p.within(5, |p| String::from_utf8_lossy(&p.seen).contains("\x1b[?1004h")));
        }
        let attach = dino_core::procinfo::processes().into_values().find(|x| x.parent == p.sh.id() && x.name == "dino").unwrap();
        // SAFETY: this test's own attach, just seen under its own shell.
        unsafe { libc::kill(attach.pid as i32, libc::SIGTERM) };
        p.ended(128 + libc::SIGTERM);
        assert_eq!(String::from_utf8_lossy(&p.seen).contains("\x1b[?1004l"), attached, "its modes undone where they were set");
    }
}

/// A dinod that an attach starts still ends when it's asked to by a signal: attach holds those back in
/// itself, and what it starts would have that from it.
#[test]
fn a_dinod_an_attach_starts_heeds_signals() {
    let mut p = Pane::with("starts", "another.sock", "");
    p.ended(1);
    assert!(String::from_utf8_lossy(&p.seen).contains("no session 1"), "{:?}", String::from_utf8_lossy(&p.seen));
    let sock = p.dir.0.join("dino").join(dino_core::ipc::SOCKET_NAME);
    let home = format!("DINO_HOME={}", p.dir.0.join("dino").display());
    let ours =
        |x: &dino_core::procinfo::Proc| x.name == "dino" && dino_core::procinfo::args_and_env(x.pid).is_some_and(|(args, env)| args.last().is_some_and(|a| a == "daemon") && env.contains(&home));
    let dinod = dino_core::procinfo::processes().into_values().find(ours).unwrap();
    assert!(UnixStream::connect(&sock).is_ok());
    // SAFETY: the dinod of this test's own folder, just seen to be.
    unsafe { libc::kill(dinod.pid as i32, libc::SIGTERM) };
    assert!(p.within(10, |_| !dino_core::procinfo::alive(dinod.pid, dinod.started_us)), "it runs on");
}
