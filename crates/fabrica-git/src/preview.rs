//! Read-only worktree inputs for `render-prompt`. Deliberately not an `OriginMainReader`.

use crate::origin_main::candidate_agent_paths;
use fabrica_core::agent::{
    extract_decision_summary, extract_subsystems_from_issue_body, select_relevant_adr_paths,
};
use fabrica_core::prompt::{AdrSummaryEntry, PromptContext, PromptOverrides, ScopedGuideSources};
use fabrica_core::stage::{ReasoningStage, Stage};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

pub struct PreviewGuides {
    pub agents_guide: Option<String>,
    pub adr_index: Option<String>,
    pub relevant_adrs: Vec<AdrSummaryEntry>,
    pub scoped: Option<ScopedGuideSources>,
}

impl PreviewGuides {
    pub fn apply_to(self, ctx: &mut PromptContext) {
        ctx.agents_guide = self.agents_guide.unwrap_or_default();
        ctx.adr_index = self.adr_index.unwrap_or_default();
        ctx.relevant_adrs = self.relevant_adrs;
        ctx.scoped_guide_sources = self.scoped;
    }
}

fn is_repo_relative(path: &str) -> bool {
    !path.trim().is_empty()
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git"))
}

pub fn load_preview_overrides(
    root: &Path,
    prompts_dir: &str,
    stage: ReasoningStage,
) -> Result<PromptOverrides, String> {
    let dir = prompts_dir.trim_end_matches('/');
    if !is_repo_relative(dir) {
        return Err("prompts.dir must be a repository-relative directory without '.', '..' or '.git' components, using '/' separators".into());
    }
    let key = stage.as_str();
    Ok(PromptOverrides {
        replace_template: read_optional(root, &format!("{dir}/{key}.md"))?,
        common_append: read_optional(root, &format!("{dir}/common.append.md"))?,
        stage_append: read_optional(root, &format!("{dir}/{key}.append.md"))?,
    })
}

pub fn load_preview_guides(
    root: &Path,
    stage: impl Into<ReasoningStage>,
    issue_body: &str,
    changed_files: &[String],
) -> Result<PreviewGuides, String> {
    for (i, path) in changed_files.iter().enumerate() {
        if !is_repo_relative(path) {
            return Err(format!(
                "changed_files[{i}] must be a repository-relative file path without '.' or '..' components, using '/' separators"
            ));
        }
    }
    let agents_guide = read_optional(root, "AGENTS.md")?;
    let adr_index = read_optional(root, "docs/adrs/README.md")?;
    let mut relevant_adrs = Vec::new();
    if let Some(index) = &adr_index {
        let subsystems = extract_subsystems_from_issue_body(issue_body);
        for (path, matches_scope) in select_relevant_adr_paths(index, &subsystems, changed_files) {
            let content = read_optional(root, &path)?
                .ok_or_else(|| format!("missing {path} listed in docs/adrs/README.md"))?;
            relevant_adrs.push(AdrSummaryEntry {
                path,
                matches_scope,
                decision_summary: extract_decision_summary(&content),
            });
        }
    }
    let scoped = if stage.into() == Stage::Review {
        let mut sources = ScopedGuideSources {
            copilot_instructions: read_optional(root, ".github/copilot-instructions.md")?,
            ..Default::default()
        };
        for path in candidate_agent_paths(changed_files) {
            if let Some(content) = read_optional(root, &path)? {
                sources.subdir_agents.push((path, content));
            }
        }
        collect_instructions(root, ".github/instructions", &mut sources.instruction_files)?;
        Some(sources)
    } else {
        None
    };
    Ok(PreviewGuides {
        agents_guide,
        adr_index,
        relevant_adrs,
        scoped,
    })
}

// Check intermediate directories too: even a valid changed path may point through a symlink.
fn local_type(root: &Path, relative: &str) -> Result<Option<fs::FileType>, String> {
    let mut path = root.to_path_buf();
    let mut kind = None;
    for part in relative.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() => return Err(format!("refusing symlink in {relative}")),
            Ok(meta) => kind = Some(meta.file_type()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{relative}: {e}")),
        }
    }
    Ok(kind)
}

fn read_optional(root: &Path, relative: &str) -> Result<Option<String>, String> {
    let Some(kind) = local_type(root, relative)? else {
        return Ok(None);
    };
    if !kind.is_file() {
        return Err(format!("{relative}: expected a regular file"));
    }
    fs::read_to_string(root.join(relative))
        .map(|s| Some(s.trim().to_string()))
        .map_err(|e| format!("{relative}: {e}"))
}

fn collect_instructions(
    root: &Path,
    dir: &str,
    files: &mut Vec<(String, String)>,
) -> Result<(), String> {
    if local_type(root, dir)?.is_none() {
        return Ok(());
    }
    let entries = fs::read_dir(root.join(dir)).map_err(|e| format!("{dir}: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{dir}: {e}"))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("{dir}: non-UTF-8 filename"))?;
        let path = format!("{dir}/{name}");
        if entry
            .file_type()
            .map_err(|e| format!("{path}: {e}"))?
            .is_dir()
        {
            collect_instructions(root, &path, files)?;
        } else if name.ends_with(".instructions.md")
            && let Some(content) = read_optional(root, &path)?
        {
            files.push((path, content));
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn changed_paths_cannot_select_guides_through_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("AGENTS.md"), "outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("src")).unwrap();
        let result = load_preview_guides(root.path(), Stage::Review, "", &["src/lib.rs".into()]);
        assert!(matches!(result, Err(e) if e.contains("symlink") && e.contains("src/AGENTS.md")));
    }
}
