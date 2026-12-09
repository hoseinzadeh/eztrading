//! What the assistant tells the model, as text files rather than code.
//!
//! The built-in set lives in `core/agent/prompts/`. A folder of your own (the
//! assistant's `prompts_dir` setting) replaces any of those files it has, so
//! you can change the rules, the task wording or the tool descriptions without
//! rebuilding. Templates use `{{name}}` placeholders; see [`Prompts::render`].

use ezt_inference::ToolSpec;
use serde_json::Value;
use std::path::Path;

/// The files a prompts folder may hold.
pub const FILES: &[&str] = &[
    "system.md",
    "generate.md",
    "fix.md",
    "explain.md",
    "chat.md",
    "cpp_allowed.md",
    "cpp_forbidden.md",
    "tools.json",
    "language_reference.md",
    "example.sm",
];

/// The tools the agent loop runs; `tools.json` describes them to the model.
pub const TOOL_NAMES: &[&str] = &["check_strategy", "submit_strategy"];

/// Largest prompt file accepted from a prompts folder.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Prompts {
    /// The system prompt. Placeholders: `language_reference`, `stdlib`, `example`.
    pub system: String,
    /// Placeholders: `request`, `cpp_rule`.
    pub generate: String,
    /// Placeholders: `source`, `diagnostics`, `cpp_rule`.
    pub fix: String,
    /// Placeholders: `source`.
    pub explain: String,
    /// Added to the system prompt in the chat panel.
    pub chat: String,
    pub cpp_allowed: String,
    pub cpp_forbidden: String,
    pub tools: Vec<ToolSpec>,
    pub language_reference: String,
    pub example: String,
}

impl Prompts {
    pub fn builtin() -> Self {
        Prompts {
            system: include_str!("../prompts/system.md").into(),
            generate: include_str!("../prompts/generate.md").into(),
            fix: include_str!("../prompts/fix.md").into(),
            explain: include_str!("../prompts/explain.md").into(),
            chat: include_str!("../prompts/chat.md").into(),
            cpp_allowed: include_str!("../prompts/cpp_allowed.md").into(),
            cpp_forbidden: include_str!("../prompts/cpp_forbidden.md").into(),
            tools: parse_tools(include_str!("../prompts/tools.json")).expect("the built-in tools.json is valid"),
            language_reference: include_str!("../../../docs/sml-language.md").into(),
            example: include_str!("../../../examples/threshold.sm").into(),
        }
    }

    /// The built-in set with every file that `dir` holds put in its place.
    pub fn load(dir: Option<&Path>) -> Result<Self, String> {
        let mut p = Self::builtin();
        let Some(dir) = dir else { return Ok(p) };
        if !dir.is_dir() {
            return Err(format!("the prompts folder {} does not exist", dir.display()));
        }
        for name in FILES {
            let path = dir.join(name);
            if !path.is_file() {
                continue;
            }
            let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if len > MAX_FILE_BYTES {
                return Err(format!("{} is larger than {MAX_FILE_BYTES} bytes", path.display()));
            }
            let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let slot = match *name {
                "system.md" => &mut p.system,
                "generate.md" => &mut p.generate,
                "fix.md" => &mut p.fix,
                "explain.md" => &mut p.explain,
                "chat.md" => &mut p.chat,
                "cpp_allowed.md" => &mut p.cpp_allowed,
                "cpp_forbidden.md" => &mut p.cpp_forbidden,
                "language_reference.md" => &mut p.language_reference,
                "example.sm" => &mut p.example,
                _ => {
                    p.tools = parse_tools(&text).map_err(|e| format!("{}: {e}", path.display()))?;
                    continue;
                }
            };
            *slot = text;
        }
        Ok(p)
    }

    /// Fills `{{name}}` placeholders in one pass, so text that comes in
    /// through a value (a user's request, a strategy) is never expanded again.
    /// Unknown placeholders are left as they are.
    pub fn render(template: &str, vars: &[(&str, &str)]) -> String {
        let mut out = String::with_capacity(template.len());
        let mut rest = template;
        while let Some(i) = rest.find("{{") {
            out.push_str(&rest[..i]);
            let after = &rest[i + 2..];
            match after.find("}}").and_then(|j| vars.iter().find(|(k, _)| *k == after[..j].trim()).map(|(_, v)| (j, *v))) {
                Some((j, v)) => {
                    out.push_str(v);
                    rest = &after[j + 2..];
                }
                None => {
                    out.push_str("{{");
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out.trim_end().to_owned()
    }
}

fn parse_tools(text: &str) -> Result<Vec<ToolSpec>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("not valid JSON: {e}"))?;
    let list = v.as_array().ok_or("expected a list of tools")?;
    let mut tools = vec![];
    for t in list {
        let name = t["name"].as_str().ok_or("a tool needs a `name`")?;
        if !TOOL_NAMES.contains(&name) {
            return Err(format!("unknown tool `{name}` (the assistant runs {})", TOOL_NAMES.join(" and ")));
        }
        if !t["input_schema"].is_object() {
            return Err(format!("tool `{name}` needs an `input_schema` object"));
        }
        tools.push(ToolSpec {
            name: name.to_owned(),
            description: t["description"].as_str().unwrap_or("").to_owned(),
            input_schema: t["input_schema"].clone(),
        });
    }
    for name in TOOL_NAMES {
        if !tools.iter().any(|t| t.name == *name) {
            return Err(format!("tool `{name}` is missing"));
        }
    }
    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendering_is_single_pass() {
        let out = Prompts::render("A {{request}} B {{ other }} C", &[("request", "{{other}}"), ("other", "x")]);
        assert_eq!(out, "A {{other}} B x C");
        assert_eq!(Prompts::render("{{unknown}} {{", &[]), "{{unknown}} {{");
    }

    #[test]
    fn a_folder_replaces_only_the_files_it_has() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("generate.md"), "Make: {{request}}").unwrap();
        let p = Prompts::load(Some(dir.path())).unwrap();
        assert_eq!(p.generate, "Make: {{request}}");
        assert_eq!(p.system, Prompts::builtin().system);

        std::fs::write(dir.path().join("tools.json"), r#"[{"name":"check_strategy","input_schema":{}}]"#).unwrap();
        assert!(Prompts::load(Some(dir.path())).unwrap_err().contains("submit_strategy"));
        std::fs::write(dir.path().join("tools.json"), r#"[{"name":"rm_rf","input_schema":{}}]"#).unwrap();
        assert!(Prompts::load(Some(dir.path())).unwrap_err().contains("unknown tool"));
        assert!(Prompts::load(Some(&dir.path().join("nope"))).is_err());
    }

    #[test]
    fn builtin_set_is_complete() {
        let p = Prompts::builtin();
        assert_eq!(p.tools.len(), 2);
        assert!(p.system.contains("{{language_reference}}"));
        assert!(p.generate.contains("{{request}}"));
        assert!(p.fix.contains("{{diagnostics}}"));
    }
}
