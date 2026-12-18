//! Renders the Jinja prompt templates shipped in `assets/templates` (the same
//! files nanobot uses). A workspace can override some of them in `prompts/`.

use minijinja::Environment;
use serde::Serialize;
use std::path::Path;

use crate::assets::BuiltinTemplates;

fn builtin(name: &str) -> Option<String> {
    BuiltinTemplates::get(name).map(|f| String::from_utf8_lossy(&f.data).into_owned())
}

fn environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_trim_blocks(true);
    env.set_lstrip_blocks(true);
    env.set_keep_trailing_newline(false);
    env.set_loader(|name| Ok(builtin(name)));
    env
}

/// Renders a built-in template such as `agent/goal_runtime.md`.
/// Returns an empty string if the template is missing or fails to render.
pub fn render<S: Serialize>(name: &str, ctx: S) -> String {
    let env = environment();
    match env.get_template(name).and_then(|t| t.render(ctx)) {
        Ok(s) => s.trim().to_string(),
        Err(_) => String::new(),
    }
}

/// Renders template source text (used for workspace overrides).
pub fn render_str<S: Serialize>(source: &str, ctx: S) -> String {
    let env = environment();
    env.render_str(source, ctx).map(|s| s.trim().to_string()).unwrap_or_else(|_| source.trim().to_string())
}

/// The raw built-in text of a template (for `/dream-prompt init`).
pub fn builtin_source(name: &str) -> Option<String> {
    builtin(name)
}

/// Workspace override in `<workspace>/prompts/<file>` if it exists and is not empty.
pub fn workspace_override(workspace: &Path, file: &str) -> Option<String> {
    let text = std::fs::read_to_string(workspace.join("prompts").join(file)).ok()?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_builtin_templates() {
        let g = render("agent/goal_runtime.md", json!({ "goal_active": true, "goal_blocked": false, "goal_start_requested": false }));
        assert!(g.contains("update_goal") && !g.contains("{%"), "{g}");
        let ev = render("agent/evaluator.md", json!({ "part": "user", "task_context": "T", "response": "R" }));
        assert!(ev.contains("## Original task") && ev.contains('R'));
    }
}
