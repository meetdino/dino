/// dino runs the SQLite compiled into it, never the system's: macOS 14's is older than rusqlite
/// needs, a fresh Ubuntu has none, and neither says when it has a fix (CVE-2026-119375, a crafted
/// database reading back dino's memory: fixed in 3.54.0).
#[test]
fn sqlite_is_the_one_compiled_in_with_its_fixes() {
    // The version its headers were built as, and the one that answers.
    assert_eq!(rusqlite::ffi::SQLITE_VERSION_NUMBER, rusqlite::version_number());
    assert!(rusqlite::version_number() >= 3_054_000, "{}", rusqlite::version());
}
