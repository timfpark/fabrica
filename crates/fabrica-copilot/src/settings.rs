use fabrica_core::diagnostics::parse_copilot_sandbox_settings;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxSettingsAction {
    AlreadyCompliant,
    Updated,
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxSettingsSetupError {
    #[error("failed to read/write '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("COPILOT_HOME/settings.json is not valid JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

/// Resolves `COPILOT_HOME` from environment or `$HOME/.copilot`.
pub fn resolve_copilot_home() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("COPILOT_HOME")
        && !home.trim().is_empty()
    {
        return Some(PathBuf::from(home));
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".copilot"))
}

/// Verifies or configures `COPILOT_HOME/settings.json` so `sandbox.auth.gh: false`
/// and `sandbox.auth.git: false` per ADR 0003, preserving all unrelated keys.
pub fn ensure_copilot_sandbox_settings(
    copilot_home: &Path,
) -> Result<SandboxSettingsAction, SandboxSettingsSetupError> {
    let settings_path = copilot_home.join("settings.json");

    let mut root: Value = if settings_path.exists() {
        let raw =
            fs::read_to_string(&settings_path).map_err(|source| SandboxSettingsSetupError::Io {
                path: settings_path.display().to_string(),
                source,
            })?;
        if let Ok(status) = parse_copilot_sandbox_settings(&raw)
            && status.is_compliant()
        {
            return Ok(SandboxSettingsAction::AlreadyCompliant);
        }
        serde_json::from_str(&raw)?
    } else {
        fs::create_dir_all(copilot_home).map_err(|source| SandboxSettingsSetupError::Io {
            path: copilot_home.display().to_string(),
            source,
        })?;
        json!({})
    };

    if !root.is_object() {
        root = json!({});
    }
    let root_obj = root.as_object_mut().expect("ensured JSON object");
    let sandbox_entry = root_obj
        .entry("sandbox".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !sandbox_entry.is_object() {
        *sandbox_entry = Value::Object(Map::new());
    }
    let auth_entry = sandbox_entry
        .as_object_mut()
        .expect("ensured sandbox object")
        .entry("auth".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !auth_entry.is_object() {
        *auth_entry = Value::Object(Map::new());
    }
    let auth_obj = auth_entry.as_object_mut().expect("ensured auth object");
    auth_obj.insert("gh".to_string(), Value::Bool(false));
    auth_obj.insert("git".to_string(), Value::Bool(false));

    let serialized = serde_json::to_string_pretty(&root)?;
    fs::write(&settings_path, format!("{serialized}\n")).map_err(|source| {
        SandboxSettingsSetupError::Io {
            path: settings_path.display().to_string(),
            source,
        }
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o600));
    }

    Ok(SandboxSettingsAction::Updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configures_and_preserves_unrelated_settings_keys() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        fs::write(
            &settings,
            r#"{"theme":"dark","sandbox":{"auth":{"gh":true}}}"#,
        )
        .unwrap();

        assert_eq!(
            ensure_copilot_sandbox_settings(dir.path()).unwrap(),
            SandboxSettingsAction::Updated
        );

        let updated = fs::read_to_string(&settings).unwrap();
        assert!(
            parse_copilot_sandbox_settings(&updated)
                .unwrap()
                .is_compliant()
        );
        let val: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(val.get("theme").and_then(Value::as_str), Some("dark"));

        // Second call is a no-op
        assert_eq!(
            ensure_copilot_sandbox_settings(dir.path()).unwrap(),
            SandboxSettingsAction::AlreadyCompliant
        );
    }
}
