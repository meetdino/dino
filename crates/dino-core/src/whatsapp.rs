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

/// Left by `dino whatsapp link` and `unlink` while they run, with their process id: dinod stops
/// the bot it keeps and starts none, so the two never use the device store at once (WhatsApp
/// would take the link from one for the other, or a bot started again would undo an unlink).
pub fn pause_mark(dir: &Path) -> PathBuf {
    dir.join("paused")
}

/// A `link` or `unlink` is running (its mark is there and its process too).
pub fn paused(dir: &Path) -> bool {
    let pid = std::fs::read_to_string(pause_mark(dir)).ok().and_then(|p| p.trim().parse::<libc::pid_t>().ok());
    // SAFETY: a signal 0 only asks whether the process is there.
    pid.is_some_and(|p| p > 0 && unsafe { libc::kill(p, 0) } == 0)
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
