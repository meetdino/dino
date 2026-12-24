//! What `dino whatsapp` and dinod, which keeps it running, agree on: where its things are, and
//! how a run of the bot ends.

use std::path::{Path, PathBuf};

/// whatspipe's folder for dino: the linked account's keys and the numbers allowed, and the bot's
/// own files.
pub fn dir() -> PathBuf {
    crate::config_dir().join("whatsapp")
}

/// whatspipe's store of the linked device: there while a WhatsApp account is linked (`unlink`
/// deletes it), and written as it's linked again.
pub fn linked(dir: &Path) -> bool {
    dir.join(DEVICE).is_file()
}

const DEVICE: &str = "device.db";

/// When the device store last changed, SQLite's log beside it included: a link made again since
/// the bot said it isn't linked.
pub fn store_changed(dir: &Path) -> Option<std::time::SystemTime> {
    ["", "-wal"].iter().filter_map(|s| std::fs::metadata(dir.join(format!("{DEVICE}{s}"))).and_then(|m| m.modified()).ok()).max()
}

/// Left by `dino whatsapp off`: dinod doesn't keep the bot running.
pub fn off_mark(dir: &Path) -> PathBuf {
    dir.join("off")
}

/// Locked by `dino whatsapp link` and `unlink` while they run: dinod stops the bot it keeps and
/// starts none, so the two never use the device store at once (WhatsApp would take the link from
/// one for the other, or a bot started again would undo an unlink).
pub fn pause_mark(dir: &Path) -> PathBuf {
    dir.join("paused")
}

/// Holds the pause (see `pause_mark`) for as long as the file it returns is open: a `link` or
/// `unlink` ended any way, Ctrl-C or a crash included, lets go with its process, though its mark
/// stays. With another already holding it: `WouldBlock`.
pub fn pause(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mark = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(pause_mark(dir))?;
    // dinod looking (`paused`) holds it shared for a moment.
    for _ in 0..40 {
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(mark.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(mark);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Err(std::io::ErrorKind::WouldBlock.into())
}

/// A `link` or `unlink` is running: its mark is held (see `pause`), not only there.
pub fn paused(dir: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(mark) = std::fs::File::open(pause_mark(dir)) else { return false };
    // SAFETY: flock on a descriptor this function owns; it goes with it.
    unsafe { libc::flock(mark.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

/// Whether dinod should keep the bot running: linked, not turned off, no `link` or `unlink` running.
pub fn wanted(dir: &Path) -> bool {
    linked(dir) && !off_mark(dir).exists() && !paused(dir)
}

/// What the bot dinod runs says, its errors and what it logs.
pub fn log(dir: &Path) -> PathBuf {
    dir.join("bot.log")
}

/// Set to dinod's process id in the bot dinod runs: it stops once that isn't its parent (dinod
/// crashed), rather than run on beside the one the next dinod starts.
pub const OWNER: &str = "DINO_WHATSAPP_OWNER";

/// How `dino whatsapp run` ends when starting it again won't help: no account linked, WhatsApp
/// unlinked it, or another one is running.
pub const NOT_LINKED: i32 = 2;
pub const UNLINKED: i32 = 3;
pub const ANOTHER: i32 = 4;

#[cfg(test)]
mod tests {
    use super::*;

    /// Paused while `link` or `unlink` holds it, and not once it's let go, though its mark is
    /// still there with a process id that's alive (one reused, or a mark from before).
    #[test]
    fn a_pause_lasts_only_while_its_holder_runs() {
        use std::os::fd::AsRawFd;
        let dir = std::env::temp_dir().join(format!("dino-wa-pause-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!paused(&dir));
        let held = pause(&dir).unwrap();
        assert!(paused(&dir));
        assert_eq!(pause(&dir).unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "one at a time");
        // A process another test forks meanwhile has it too, until it runs its program: let go a
        // moment after, as here.
        // SAFETY: a copy of a descriptor `held` owns, closed once, below.
        let copy = unsafe { libc::dup(held.as_raw_fd()) };
        drop(held);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            // SAFETY: the copy above, closed only here.
            unsafe { libc::close(copy) };
        });
        let let_go = (0..200).any(|_| {
            !paused(&dir) || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        });
        assert!(let_go, "let go");
        std::fs::write(pause_mark(&dir), std::process::id().to_string()).unwrap();
        assert!(!paused(&dir), "a mark left behind, with a live process's id");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
