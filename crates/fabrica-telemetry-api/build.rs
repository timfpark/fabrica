use std::path::{Path, PathBuf};

fn emit_rerun_recursive(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
    if let Ok(entries) = std::fs::read_dir(path) {
        let mut child_paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        child_paths.sort();
        for child in child_paths {
            if child.is_dir() {
                emit_rerun_recursive(&child);
            } else {
                println!("cargo:rerun-if-changed={}", child.display());
            }
        }
    }
}

fn main() {
    if std::env::var_os("CARGO_FEATURE_EMBED_UI").is_none() {
        return;
    }

    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo"),
    );
    let dist_dir = manifest_dir.join("../../webapp/dist");
    let index_html = dist_dir.join("index.html");

    emit_rerun_recursive(&dist_dir);
    println!("cargo:rerun-if-changed={}", index_html.display());

    if !index_html.is_file() {
        eprintln!(
            "error: embedded UI assets missing: expected '{}' to exist when building \
             `fabrica-telemetry-api` with the default `embed-ui` feature.\n\
             hint: build the webapp bundle first with `(cd webapp && npm ci && npm run build)`, \
             or compile headless without embedded UI using `--no-default-features`.",
            index_html.display()
        );
        std::process::exit(1);
    }
}
