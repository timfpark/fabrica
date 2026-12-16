use fabrica_core::config::{CliOverrides, EnvOverrides, FabricaConfig};
use fabrica_core::governance::{
    CODEOWNERS_CANONICAL_PATH, CodeownersFile, ParityDiagnostic, verify_codeowners_parity,
};
use std::path::Path;
use std::process::Command;

fn repository_policy() -> (CodeownersFile, Vec<String>) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let yaml = std::fs::read_to_string(root.join(".fabrica/config.yml")).expect("read repo config");
    let config = FabricaConfig::load_from_yaml_str(
        Some(&yaml),
        &EnvOverrides::default(),
        &CliOverrides::default(),
    )
    .expect("parse repo config");
    let contents = std::fs::read_to_string(root.join(CODEOWNERS_CANONICAL_PATH))
        .expect("read .github/CODEOWNERS");
    (
        CodeownersFile::parse(&contents),
        config.merge.require_human_paths,
    )
}

#[test]
fn repository_codeowners_covers_reserved_paths_without_warnings() {
    let output = Command::new("git")
        .args(["ls-files", "--full-name", "-z", ":/"])
        .output()
        .expect("run git ls-files");
    assert!(
        output.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tracked: Vec<_> = String::from_utf8(output.stdout)
        .expect("UTF-8 repository paths")
        .split_terminator('\0')
        .map(str::to_owned)
        .collect();
    let (codeowners, reserved) = repository_policy();
    assert!(tracked.iter().any(|path| path == CODEOWNERS_CANONICAL_PATH));
    let report = verify_codeowners_parity(&codeowners, &reserved, Some(&tracked), &[]);
    assert!(report.diagnostics.is_empty(), "{report:#?}");
    assert!(report.corroborated_reserved_files > 0);
}

#[test]
fn repository_parity_rejects_new_reserved_directory_even_before_files_exist() {
    let (codeowners, mut reserved) = repository_policy();
    let new_pattern = "new-reserved-directory/**";
    reserved.push(new_pattern.to_owned());

    let report = verify_codeowners_parity(&codeowners, &reserved, None, &[]);
    assert!(
        report.errors().any(|diagnostic| matches!(
            diagnostic,
            ParityDiagnostic::UncoveredReservedPath { reserved_pattern, .. }
                if reserved_pattern == new_pattern
        )),
        "{report:#?}"
    );
}
