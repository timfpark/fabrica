use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn write_exec_script(dir: &Path, name: &str, script: &str) -> PathBuf {
    let path = dir.join(name);
    // Only the child opens the script for writing. A concurrent test's fork can
    // otherwise inherit the writer until exec and cause ETXTBSY on Linux.
    let mut writer = Command::new("tee")
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let status = writer.wait().unwrap();
    assert!(
        status.success(),
        "tee failed for {}: {status}",
        path.display()
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}
