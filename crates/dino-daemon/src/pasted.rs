//! Images and files pasted into a session from the app on another Mac: that Mac's clipboard and
//! files are out of reach of the agent, which reads them here. Each is a file in a folder of
//! dino's own, only yours to open, whose path the app pastes; gone a day later.

use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const KEPT: Duration = Duration::from_secs(24 * 60 * 60);

fn dir() -> PathBuf {
    dino_core::config_dir().join("pasted")
}

/// `data` in a new file named after `name` (its last part, kept short), and its path.
pub(crate) fn store(name: &str, data: &[u8]) -> io::Result<PathBuf> {
    store_in(&dir(), name, data)
}

fn store_in(dir: &Path, name: &str, data: &[u8]) -> io::Result<PathBuf> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    // Nothing that leads out of the folder, hides the file or ends a line in the terminal.
    let name: String = name.rsplit('/').next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && (1..=16).contains(&e.len()) => (s, format!(".{e}")),
        _ => (name.as_str(), String::new()),
    };
    let stem: String = stem.trim_start_matches('.').chars().take(60).collect();
    let stem = if stem.is_empty() { "pasted" } else { &stem };
    let mut n = 1;
    loop {
        let path = dir.join(if n == 1 { format!("{stem}{ext}") } else { format!("{stem}-{n}{ext}") });
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut f) => {
                return match f.write_all(data) {
                    Ok(()) => Ok(path),
                    Err(e) => {
                        let _ = std::fs::remove_file(&path);
                        Err(e)
                    }
                };
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Files older than a day go: looked for as dinod starts, and every so often after.
pub(crate) fn sweep_old() {
    sweep(&dir(), KEPT);
}

fn sweep(dir: &Path, age: Duration) {
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = f.metadata().and_then(|m| m.modified()).is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d > age));
        if old {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_file_is_private_never_replaces_another_and_goes_after_a_day() {
        let root = std::env::temp_dir().join(format!("dino-pasted-{}", std::process::id()));
        let dir = root.join("pasted");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let a = store_in(&dir, "Screenshot 1.png", b"one").unwrap();
        let b = store_in(&dir, "Screenshot 1.png", b"two").unwrap();
        assert_eq!((a.file_name().unwrap().to_str(), b.file_name().unwrap().to_str()), (Some("Screenshot 1.png"), Some("Screenshot 1-2.png")));
        assert_eq!((std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()), (b"one".to_vec(), b"two".to_vec()));
        assert_eq!((mode(&dir), mode(&a)), (0o700, 0o600));
        // Never outside its folder, hidden, or with a line break in its name.
        for (name, kept) in [("../../x.png", "x.png"), (".zshrc", "zshrc"), ("a\nb.png", "ab.png"), ("..", "pasted"), ("", "pasted-2")] {
            let p = store_in(&dir, name, b"x").unwrap();
            assert_eq!((p.parent(), p.file_name().unwrap().to_str()), (Some(&*dir), Some(kept)), "{name:?}");
        }
        let old = SystemTime::now() - KEPT - Duration::from_secs(60);
        std::fs::File::options().write(true).open(&a).unwrap().set_modified(old).unwrap();
        sweep(&dir, KEPT);
        assert!(!a.exists() && b.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
