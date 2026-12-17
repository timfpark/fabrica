use crate::config_loader::LoadedConfig;
use fabrica_core::prompt::{CommentEntry, PromptContext, PromptOverrides, render_stage_prompt};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::stage::ReasoningStage;
use fabrica_core::telemetry::redact_json_value;
use fabrica_git::preview::load_preview_guides;
use serde::Deserialize;
use serde_json::json;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    issue_title: String,
    issue_body: String,
    #[serde(default)]
    issue_comments: Vec<String>,
    #[serde(default)]
    changed_files: Vec<String>,
}

pub fn render(
    path: &Path,
    root: &Path,
    stage: ReasoningStage,
    mut ctx: PromptContext,
    loaded: &LoadedConfig,
    redactor: &SecretRedactor,
) -> Result<(), String> {
    if !path.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("expected a regular JSON file".into());
    }
    let input = std::fs::read(path).map_err(|e| e.to_string())?;
    let mut fixture: Fixture = serde_json::from_slice(&input).map_err(|e| e.to_string())?;
    if fixture.issue_title.trim().is_empty() || fixture.issue_body.trim().is_empty() {
        return Err("issue_title and issue_body must be non-empty strings".into());
    }
    ctx.issue_title = fixture.issue_title;
    ctx.issue_body = fixture.issue_body;
    ctx.issue_comments = fixture
        .issue_comments
        .into_iter()
        .enumerate()
        .map(|(i, body)| CommentEntry {
            id: (i + 1).to_string(),
            resolved: false,
            body,
        })
        .collect();
    fixture.changed_files.append(&mut ctx.changed_files);
    ctx.changed_files = fixture.changed_files;
    let guides = load_preview_guides(root, stage, &ctx.issue_body, &ctx.changed_files)?;
    let root_guide = guides.agents_guide.as_ref().map(|_| "AGENTS.md");
    let index = guides.adr_index.as_ref().map(|_| "docs/adrs/README.md");
    ctx.agents_guide = guides.agents_guide.unwrap_or_default();
    ctx.adr_index = guides.adr_index.unwrap_or_default();
    ctx.relevant_adrs = guides.relevant_adrs;
    ctx.scoped_guide_sources = guides.scoped;

    let budgets = &loaded.config.prompts.budgets;
    let rendered = render_stage_prompt(stage, &ctx, &PromptOverrides::default(), budgets)
        .map_err(|e| e.to_string())?;
    let report = json!({
        "source": "local-worktree (non-production)",
        "fixture": path.display().to_string(),
        "root": root.display().to_string(),
        "base_branch": ctx.base_branch,
        "config": loaded.source.to_string(),
        "template_source": rendered.template_source,
        "root_guide": root_guide,
        "adr_index": index,
        "selection": rendered.selection,
        "rendered_bytes": rendered.rendered_bytes,
        "total_prompt_bytes": budgets.total_prompt_bytes,
        "scoped_guides_budget_bytes": budgets.scoped_guides_bytes,
        "adrs_budget_bytes": budgets.adrs_bytes,
        "truncations": rendered.truncations,
    });
    eprintln!("{}", redact_json_value(&report, redactor));
    println!("{}", rendered.content);
    Ok(())
}
