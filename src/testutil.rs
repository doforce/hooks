// Shared scratch directories for tests.
//
// Tests write to a real filesystem because they shell out to git and /bin/sh.
// HOOKSD_TEST_DIR moves that scratch space somewhere with room, which matters
// when the system temp directory is a small tmpfs.

use std::path::PathBuf;

pub fn scratch(name: &str) -> PathBuf {
    let root = match std::env::var_os("HOOKSD_TEST_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => std::env::temp_dir(),
    };
    let dir = root.join(format!("hooksd-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}
