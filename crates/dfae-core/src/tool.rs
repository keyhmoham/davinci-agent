//! Tool metadata, the `Tool` trait and execution context.

use crate::{Check, ErrorKind, Risk, ToolError};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    String,
    Integer,
    Number,
    Boolean,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamSpec {
    pub name: String,
    pub ty: ParamType,
    pub required: bool,
    pub description: String,
    /// Entity labels (from the extractor) that can fill this parameter.
    #[serde(default)]
    pub entity_hints: Vec<String>,
    /// Value used by the deterministic binder when nothing else matches.
    #[serde(default)]
    pub default: Option<Value>,
}

impl ParamSpec {
    pub fn new(name: &str, ty: ParamType, required: bool, description: &str) -> Self {
        Self { name: name.into(), ty, required, description: description.into(), entity_hints: vec![], default: None }
    }
    pub fn hints(mut self, hints: &[&str]) -> Self {
        self.entity_hints = hints.iter().map(|s| s.to_string()).collect();
        self
    }
    pub fn default(mut self, v: Value) -> Self {
        self.default = Some(v);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolMetadata {
    pub name: String,
    pub description: String,
    pub category: String,
    pub risk: Risk,
    pub requires_approval: bool,
    pub side_effects: bool,
    pub reversible: bool,
    /// `free`, `low`, `medium`, `high`.
    pub cost_class: String,
    pub params: Vec<ParamSpec>,
    /// Extra lexical hints for tool selection.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Regexes with named groups that bind arguments straight from the user's
    /// text — the basis of the worker model-free Direct mode.
    #[serde(default)]
    pub direct_patterns: Vec<String>,
    /// Read-only and deterministic enough that agents of one team may share
    /// the result (invalidated whenever any team member performs a side effect).
    #[serde(default)]
    pub cacheable: bool,
    /// Zero-cost post-conditions on this tool's output, checked after every call
    /// so a malformed result never reaches a downstream model step.
    #[serde(default)]
    pub contract: Vec<Check>,
}

impl ToolMetadata {
    /// Token-lean signature shown to models: `fs_read(path:str*, max_bytes:int) read a file`
    pub fn signature(&self) -> String {
        let ps: Vec<String> = self
            .params
            .iter()
            .map(|p| {
                let t = match p.ty {
                    ParamType::String => "str",
                    ParamType::Integer => "int",
                    ParamType::Number => "num",
                    ParamType::Boolean => "bool",
                };
                format!("{}:{}{}", p.name, t, if p.required { "*" } else { "" })
            })
            .collect();
        format!("{}({}) {}", self.name, ps.join(", "), self.description)
    }

    /// `name: what it does` (first sentence): enough for a planner that only chooses tools, because a local
    /// system fills in the arguments.
    pub fn brief_line(&self) -> String {
        let first = self.description.split(". ").next().unwrap_or(&self.description);
        let first: String = first.chars().take(140).collect();
        format!("{}: {}", self.name, first.trim_end_matches('.'))
    }

    /// The arguments as a JSON schema, for servers that constrain decoding to one: the model cannot answer with a
    /// wrong parameter name or type, only with a wrong value.
    pub fn args_schema(&self) -> Value {
        let ty = |t: ParamType| match t {
            ParamType::String => "string",
            ParamType::Integer => "integer",
            ParamType::Number => "number",
            ParamType::Boolean => "boolean",
        };
        let props: serde_json::Map<String, Value> = self
            .params
            .iter()
            .map(|p| (p.name.clone(), serde_json::json!({"type": ty(p.ty), "description": p.description.chars().take(160).collect::<String>()})))
            .collect();
        let required: Vec<&str> = self.params.iter().filter(|p| p.required).map(|p| p.name.as_str()).collect();
        serde_json::json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
    }

    /// A catalogue line for a prompt prefix that is cached (so its length is cheap): the parameter names, which are
    /// optional (`?`), and the whole description.
    pub fn catalog_line(&self) -> String {
        let params: Vec<String> = self.params.iter().map(|p| if p.required { p.name.clone() } else { format!("{}?", p.name) }).collect();
        let desc: String = self.description.chars().take(420).collect();
        format!("{}({}): {}", self.name, params.join(", "), desc.trim_end_matches('.'))
    }

    /// The signature plus what each parameter means: for self-hosted models, where extra prompt text costs nothing.
    pub fn signature_detailed(&self) -> String {
        let help: Vec<String> = self.params.iter().filter(|p| !p.description.trim().is_empty()).map(|p| format!("{}: {}", p.name, p.description)).collect();
        if help.is_empty() { self.signature() } else { format!("{}\n   params — {}", self.signature(), help.join(" · ")) }
    }

    /// Text used for lexical tool selection.
    pub fn search_text(&self) -> String {
        format!("{} {} {} {}", self.name.replace('_', " "), self.description, self.category, self.keywords.join(" "))
    }

    /// Validate JSON arguments against the parameter specs.
    pub fn validate_args(&self, args: &Value) -> Result<(), String> {
        let obj = match args {
            Value::Object(m) => m.clone(),
            Value::Null => Default::default(),
            _ => return Err("arguments must be a JSON object".into()),
        };
        for p in &self.params {
            match obj.get(&p.name) {
                None | Some(Value::Null) => {
                    if p.required {
                        return Err(format!("missing required argument '{}'", p.name));
                    }
                }
                // an empty required text is no value: `url: ""`, `path: ""`, `command: " "` cannot be what a step meant
                // (content may be empty: `new_string: ""` deletes, `content: ""` makes an empty file)
                Some(Value::String(s))
                    if p.required
                        && s.trim().is_empty()
                        && !matches!(p.name.as_str(), "content" | "new_string" | "text" | "body" | "replacement" | "value" | "input" | "stdin" | "data") =>
                {
                    return Err(format!("missing required argument '{}' (it is empty)", p.name));
                }
                Some(v) => {
                    let ok = match p.ty {
                        ParamType::String => v.is_string(),
                        ParamType::Integer => v.is_i64() || v.is_u64(),
                        ParamType::Number => v.is_number(),
                        ParamType::Boolean => v.is_boolean(),
                    };
                    if !ok {
                        return Err(format!("argument '{}' must be {:?}", p.name, p.ty));
                    }
                }
            }
        }
        for k in obj.keys() {
            if !self.params.iter().any(|p| &p.name == k) {
                return Err(format!("unknown argument '{k}'"));
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub task_id: String,
    pub step_id: String,
    pub workspace: PathBuf,
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub ok: bool,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub evidence: Vec<String>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), ok: true, exit_code: Some(0), evidence: vec![] }
    }
}

/// The executor's backstop for a tool call when the tool names no runtime of its own.
pub const DEFAULT_MAX_RUNTIME_SECS: u64 = 120;

#[async_trait]
pub trait Tool: Send + Sync {
    fn metadata(&self) -> ToolMetadata;

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError>;

    /// The longest this call may run before the executor gives up on it. A tool with its own timeout (the shell: `timeout_secs`, a
    /// longer one for installs and builds) says so here, so the executor's backstop never cuts it short (coding plan A1).
    fn max_runtime(&self, _input: &Value) -> std::time::Duration {
        std::time::Duration::from_secs(DEFAULT_MAX_RUNTIME_SECS)
    }

    /// Independent post-condition check (e.g. read the file back). Returns
    /// human-readable evidence strings, or an error describing the mismatch.
    async fn verify(&self, _input: &Value, _output: &ToolOutput, _ctx: &ToolContext) -> Option<Result<String, String>> {
        None
    }
}

/// Convenience for tools: pull a typed argument.
pub fn arg_str<'a>(v: &'a Value, k: &str) -> Result<&'a str, ToolError> {
    v.get(k).and_then(|x| x.as_str()).ok_or_else(|| ToolError::new(ErrorKind::InvalidArgs, format!("missing string argument '{k}'")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(params: Vec<ParamSpec>) -> ToolMetadata {
        ToolMetadata {
            name: "t".into(),
            description: String::new(),
            category: "x".into(),
            risk: Risk::Low,
            requires_approval: false,
            side_effects: false,
            reversible: true,
            cost_class: "low".into(),
            params,
            keywords: vec![],
            direct_patterns: vec![],
            cacheable: false,
            contract: vec![],
        }
    }

    #[test]
    fn an_empty_required_text_is_missing_but_empty_content_is_content() {
        let get = meta(vec![ParamSpec::new("url", ParamType::String, true, "")]);
        assert!(get.validate_args(&json!({"url": ""})).unwrap_err().contains("empty"));
        assert!(get.validate_args(&json!({"url": "https://example.com"})).is_ok());
        let edit = meta(vec![ParamSpec::new("path", ParamType::String, true, ""), ParamSpec::new("new_string", ParamType::String, true, "")]);
        assert!(edit.validate_args(&json!({"path": "a.py", "new_string": ""})).is_ok(), "an edit that deletes text");
        let opt = meta(vec![ParamSpec::new("team", ParamType::String, false, "")]);
        assert!(opt.validate_args(&json!({"team": ""})).is_ok(), "only required ones");
    }
}
