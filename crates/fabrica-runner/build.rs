use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=FABRICA_GIT_SHA");
    println!("cargo:rerun-if-changed=../../.git/HEAD");

    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=FABRICA_TARGET_TRIPLE={target}");

    let git_sha = std::env::var("FABRICA_GIT_SHA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=FABRICA_GIT_SHA={git_sha}");
}
