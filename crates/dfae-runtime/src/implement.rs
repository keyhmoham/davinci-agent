//! The acting phase: turning a planner's intent into an action, step by step, right before the step runs.
//!
//! A brief plan (written by the planner model) says *what* each step should achieve. This module decides
//! *how*, using the self-hosted triple under the program's control — deterministic first, models only where
//! the rules run out, and always checked against the tool's schema and the policy before anything executes:
//!
//! 1. **GLiNER** (with the rules) reads the step's sentence for paths, names, versions, quoted text;
//! 2. **rules** bind arguments straight from the sentence (the tools' own patterns), then from the entities
//!    the tool's parameters ask for;
//! 3. the **decision model** judges which tool a step needs when the planner left it open, and later whether
//!    the result met the planner's expectation;
//! 4. the **worker model** fills in what is still missing (reading the results of earlier steps), with the validation
//!    error fed back if it gets it wrong;
//! 5. only if the worker model cannot, the **planner model** is asked for the arguments, in a lean prompt.
//!
//! A step that none of this can carry out fails with a precise message, and recovery (retry, repair, a
//! re-plan by the planner model) takes over.

use crate::economy::repair;
use crate::engine::{Inner, TaskCtx};
use crate::executor::StepFailure;
use crate::{planner, prompts};
use dfae_core::*;
use dfae_extract::labels_for;
use dfae_models::Tier;
use dfae_tools::bind_direct;
use serde_json::{Map, Value};
use std::sync::Arc;

type Dep = (String, Option<String>, String, String);

/// The most common of several candidate argument sets (ties go to the earliest).
fn majority(candidates: Vec<Map<String, Value>>) -> Option<Map<String, Value>> {
    let keyed: Vec<String> = candidates.iter().map(|c| Value::Object(c.clone()).to_string()).collect();
    let best = (0..candidates.len()).max_by_key(|&i| (keyed.iter().filter(|k| **k == keyed[i]).count(), std::cmp::Reverse(i)))?;
    candidates.into_iter().nth(best)
}

/// A model that was told to reply with the file alone still wraps it in a code fence, or adds a sentence in front.
///
/// `path` is the file the text is for: a sentence before a bare HTML document is cut only from an `.html`/`.htm` file, and only when
/// what would be cut holds no code. A JSX layout's `<html>` is part of its code (`export default function RootLayout(…) { return (`
/// came before it, and was lost — coding plan X4).
pub(crate) fn strip_fences(text: &str, path: &str) -> String {
    let t = text.trim();
    // Only a reply that IS one fenced block (optionally after a one-line "here is the file:" and before a one-line sign-off) is
    // unwrapped. Fences inside the content — a README's code samples, a doc's examples — are the content, and are kept.
    let lines: Vec<&str> = t.lines().collect();
    let fences: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| l.trim_start().starts_with("```")).map(|(i, _)| i).collect();
    if let (Some(&first), Some(&last)) = (fences.first(), fences.last())
        && last > first
    {
        let before: Vec<&str> = lines[..first].iter().copied().filter(|l| !l.trim().is_empty()).collect();
        let after: Vec<&str> = lines[last + 1..].iter().copied().filter(|l| !l.trim().is_empty()).collect();
        let is_preamble = |l: &str| {
            let l = l.trim();
            let w = l.split_whitespace().next().unwrap_or("").trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase();
            !l.starts_with('#') && l.len() <= 160 && (l.ends_with(':') || matches!(w.as_str(), "here" | "sure" | "certainly" | "below" | "okay" | "ok"))
        };
        let wrapped_start = before.is_empty() || (before.len() <= 2 && before.iter().all(|l| is_preamble(l)));
        let wrapped_end = after.is_empty() || (after.len() <= 2 && after.iter().all(|l| l.len() <= 160 && !l.trim_start().starts_with('#')));
        if wrapped_start && wrapped_end {
            return lines[first + 1..last].join("\n").trim_matches('\n').to_string();
        }
        return t.to_string();
    }
    // a sentence before a bare HTML document, in an HTML file
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
    let html_file = matches!(ext.as_deref(), Some("html" | "htm"));
    let lower = t.to_ascii_lowercase();
    if html_file
        && let Some(at) = lower.find("<!doctype").or_else(|| lower.find("<html"))
        && at > 0
        && !looks_like_code(&t[..at])
    {
        return t[at..].to_string();
    }
    t.to_string()
}

/// When the step's sentence names a file of its own, the file paths that came from elsewhere (the request) are dropped.
fn step_paths_only(entities: Vec<Entity>, step_text: &str) -> Vec<Entity> {
    let own = |e: &Entity| e.label == "file path" && step_text.contains(e.text.as_str());
    if !entities.iter().any(own) {
        return entities;
    }
    entities.into_iter().filter(|e| e.label != "file path" || own(e)).collect()
}

/// Does this text hold code (rather than a sentence such as "Here is the page:")?
fn looks_like_code(prefix: &str) -> bool {
    static WORDS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\b(?:export|import|function|return|const|let|var|class|require)\b").unwrap());
    prefix.contains(['{', '}', '(', ')', ';', '=']) || WORDS.is_match(prefix)
}

/// Should this shell command run in the background? The step's sentence says so, or the command is a server (`http.server`, `uvicorn`,
/// `npm start`, `flask run`…), which would otherwise hold the step until its timeout.
pub(crate) fn implies_background(description: &str, command: &str) -> bool {
    static SENTENCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)\b(?:in the background|background(?:ed)?|detached|as a daemon|keep(?:s|ing)? (?:it )?running|leave (?:it )?running|and serve)\b",
        )
        .unwrap()
    });
    static SERVER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:http\.server|SimpleHTTPServer|uvicorn|gunicorn|flask\s+run|php\s+-S|npm\s+(?:run\s+)?(?:start|dev|serve)|yarn\s+(?:start|dev)|vite(?:\s|$)|next\s+dev|live-server|http-server|python3?\s+-m\s+(?:http\.server|flask|uvicorn))\b").unwrap()
    });
    // `pip install fastapi uvicorn pytest` names a server as a package to install, it does not start one
    static INSTALLER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^\s*(?:sudo\s+)?(?:(?:python3?\s+-m\s+)?pip3?|pipx|uv(?:\s+pip)?|poetry|npm|yarn|pnpm|bun|apt(?:-get)?|dfae-apt|cargo|go|gem|brew)\s+(?:install|add|i|get|ci)\b").unwrap()
    });
    SENTENCE.is_match(description)
        || command.split(['&', ';', '|']).filter(|seg| !seg.trim().is_empty() && !INSTALLER.is_match(seg)).any(|seg| SERVER.is_match(seg))
}

/// Does this command only look (`command -v node npm nvm; npm --version`, `ls`, `cat package.json`)? A non-zero exit of such a command is
/// a finding ("nvm is not installed"), not a failed step (coding plan X8). Every part of it must be an inspection; anything that could
/// change state (an installer, `rm`, a redirect into a file, a build or test runner, a script) makes it a real command.
/// A command (or, for a step not bound yet, its sentence) that only checks: runs tests, a build, a linter or type check, or looks
/// around — and changes nothing. A plan whose only "effect" is such a step makes no change (seen: a refactor written as a thinking step,
/// then `pytest`, and a reply that said it was refactored).
pub(crate) fn check_only(text: &str) -> bool {
    static CHECK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:pytest|unittest|vitest|jest|mocha|go (?:test|vet)|cargo (?:test|check|clippy)|npm (?:test|run (?:test|build|lint|typecheck|check))|npx (?:vitest|jest|tsc|eslint)|tsc|eslint|ruff|mypy|flake8|pylint|py_compile|make (?:test|check)|test suite|tests?|build|lint|type.?check|compile|verify|--version)\b").unwrap()
    });
    static CHANGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:write|writes|create|creates|add|edit|modify|refactor|move|rename|delete|remove|install|implement|fix|generate|scaffold|init|commit|apply|patch|mkdir|cp|mv|rm|tee|touch|update|replace|split|extract|start|serve|deploy)\b|sed\s+-i|>>?\s*\S").unwrap()
    });
    // `2>&1` and `> /dev/null` move output, they write no file
    static NOT_A_WRITE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\d*>>?&\d|&>\s*/dev/null|\d*>>?\s*/dev/null").unwrap());
    let text = NOT_A_WRITE.replace_all(text, " ");
    probe_like(&text) || (CHECK.is_match(&text) && !CHANGE.is_match(&text))
}

pub(crate) fn probe_like(command: &str) -> bool {
    const LOOK: &[&str] = &[
        "command",
        "which",
        "type",
        "whereis",
        "ls",
        "cat",
        "head",
        "tail",
        "wc",
        "grep",
        "egrep",
        "rg",
        "find",
        "echo",
        "printf",
        "pwd",
        "whoami",
        "id",
        "uname",
        "env",
        "printenv",
        "test",
        "[",
        "stat",
        "file",
        "df",
        "du",
        "free",
        "ps",
        "pgrep",
        "ss",
        "netstat",
        "lsof",
        "nproc",
        "date",
        "hostname",
        "realpath",
        "readlink",
        "dirname",
        "basename",
        "true",
        "jq",
        "sort",
        "uniq",
        "cut",
        "tr",
        "awk",
        "tree",
        "diff",
        "sha256sum",
        "md5sum",
    ];
    let cleaned = command.replace("2>&1", " ").replace("2>/dev/null", " ").replace(">/dev/null", " ").replace("&>/dev/null", " ");
    if cleaned.contains('>') || cleaned.contains("$(") || cleaned.contains('`') || cleaned.trim().is_empty() {
        return false;
    }
    cleaned.split(['&', ';', '|', '\n']).map(str::trim).filter(|seg| !seg.is_empty()).all(|seg| {
        let words: Vec<&str> = seg.split_whitespace().collect();
        let first = words[0].rsplit('/').next().unwrap_or(words[0]);
        // `awk`/`find` can write (`-exec`, `-delete`, `system(`): only their read-only forms are a look
        if (first == "find" && words.iter().any(|w| matches!(*w, "-exec" | "-execdir" | "-delete" | "-ok"))) || (first == "awk" && seg.contains("system(")) {
            return false;
        }
        // `npm --version`, `node -v`, `python3 -V`: asking a program its version is a look
        LOOK.contains(&first) || (words.len() == 2 && matches!(words[1], "--version" | "-v" | "-V" | "version"))
    })
}

/// Does this plan scaffold, install or build a project? Such a task gets the project budget (time is not tokens).
pub(crate) fn project_plan(plan: &Plan) -> bool {
    static BUILD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:create-[\w-]+|npm\s+(?:install|ci|i|run\s+build|create|init)|yarn\s+(?:install|add|build)|pnpm\s+(?:install|add|build)|next\s+build|vite\s+build|cargo\s+(?:build|new|init)|pip\s+install|poetry\s+install|go\s+build|mvn|gradle|scaffold)\b").unwrap()
    });
    plan.steps.iter().any(|s| s.tool.as_deref() == Some("shell") && (BUILD.is_match(&s.description) || BUILD.is_match(&s.args.to_string())))
}

/// Parameters whose values are content (text to write): the one thing allowed to run long.
const CONTENT_PARAMS: &[&str] = &["content", "new_string", "body", "text"];
/// Parameters that hold a command line, which may carry a short script.
const COMMAND_PARAMS: &[&str] = &["command", "script"];

/// Is this step writing something that is itself the product — a page, code, a document, data — rather than doing ordinary work?
/// Only then may the worker model write at length.
pub(crate) fn content_like(description: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:write|compose|draft|generate|create|produce|implement|build|code|script|essay|article|report|document|page|html|css|function|class|module|readme|template|stylesheet|dataset|csv|json|yaml|poem|story|email|letter)\b").unwrap()
    });
    RE.is_match(description)
}

/// The tool as the binding model sees it: its required parameters, the optional text ones, and the optional numbers and flags the
/// step names; the rest is left to the tool's defaults. (Digits in the step are no reason: a port is not a timeout.)
/// `name=value` pairs a sentence gives for the tool's own parameters (`team="Decillion"`, `limit=250`, `includeArchived=true`), typed as
/// the parameters are. Words that are not parameter names are ignored.
pub(crate) fn named_values(text: &str, meta: &ToolMetadata) -> Vec<(String, Value)> {
    static PAIR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"\b([A-Za-z_][A-Za-z0-9_]*)\s*[=:]\s*(?:"([^"]*)"|'([^']*)'|`([^`]*)`|([^\s,;)"'`]+))"#).unwrap()
    });
    let mut out: Vec<(String, Value)> = Vec::new();
    for c in PAIR.captures_iter(text) {
        let Some(p) = meta.params.iter().find(|p| p.name == c[1]) else { continue };
        if out.iter().any(|(k, _)| *k == p.name) {
            continue;
        }
        let raw = c.get(2).or(c.get(3)).or(c.get(4)).or(c.get(5)).map(|m| m.as_str().trim_end_matches('.')).unwrap_or("");
        let v = match p.ty {
            ParamType::Integer => raw.parse::<i64>().ok().map(Value::from),
            ParamType::Number => raw.parse::<f64>().ok().map(Value::from),
            ParamType::Boolean => raw.parse::<bool>().ok().map(Value::from),
            ParamType::String => (!raw.is_empty()).then(|| Value::String(raw.to_string())),
        };
        if let Some(v) = v {
            out.push((p.name.clone(), v));
        }
    }
    out
}

/// A step whose purpose is to see what fails: its failing is what it was for.
pub(crate) fn diagnostic(description: &str) -> bool {
    static SEE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:capture|collect|record|see|show|find|identify|inspect|get|read|list|reproduce|observe)\b[^.;]{0,50}\b(?:failures?|failing|errors?|what fails|tracebacks?|the failure output)\b").unwrap()
    });
    static FIX: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\b(?:fix|until|must pass|all pass|make (?:them|it|the tests) pass|verify)\b").unwrap());
    SEE.is_match(description) && !FIX.is_match(description)
}

/// A rewrite of an existing source file that throws away what it should keep: a definition the old file had that the new one lacks
/// (unless the step says to remove or rename it), or, for a fix, most of the old lines. `None` when the rewrite keeps what it should.
pub(crate) fn lost_in_rewrite(path: &str, old: &str, new: &str, step: &str) -> Option<String> {
    if !code_file(path) || old.lines().filter(|l| !l.trim().is_empty()).count() < 8 {
        return None;
    }
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:def|class|fn|function|struct|enum|trait|interface|type|func)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    });
    let names = |t: &str| -> Vec<String> { outline(t).lines().filter_map(|l| NAME.captures(l).map(|c| c[1].to_string())).collect() };
    let new_names = names(new);
    let step_l = step.to_lowercase();
    let dropping = ["remove", "delete", "rename", "replace", "drop"].iter().any(|w| step_l.contains(w));
    let lost: Vec<String> = names(old).into_iter().filter(|n| !new_names.contains(n) && !n.starts_with('_') && !(dropping && step_l.contains(&n.to_lowercase()))).collect();
    if !lost.is_empty() {
        let mut l = lost;
        l.dedup();
        l.truncate(6);
        return Some(format!(
            "it removes {} that {path} defines and other code may use: keep every definition the step does not say to remove, with its signature",
            l.join(", ")
        ));
    }
    static FIXING: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\b(?:fix|fixed|bug|correct|corrected|repair|patch|adjust|change|update)\b").unwrap());
    if FIXING.is_match(step) {
        let old_lines: Vec<&str> = old.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let new_set: std::collections::HashSet<&str> = new.lines().map(str::trim).collect();
        let kept = old_lines.iter().filter(|l| new_set.contains(*l)).count();
        if old_lines.len() >= 20 && kept * 10 < old_lines.len() * 4 {
            return Some(format!(
                "it rewrites {path} (keeps {kept} of {} lines) where the step asks for a fix: change only the lines the fix needs and copy every other line as it is",
                old_lines.len()
            ));
        }
    }
    None
}

/// The project's own workspace path written inside its source (`path.join(process.cwd(), "projects/notes-app/data/notes.json")`): run
/// from its directory, the project finds `projects/notes-app/projects/notes-app/…`. `Some(dir)` when the code does that.
pub(crate) fn workspace_prefix_in_code(path: &str, text: &str, project_dir: Option<&str>) -> Option<String> {
    let dir = project_dir.filter(|d| !d.is_empty() && d.contains('/')).or_else(|| path.rsplit_once('/').map(|(d, _)| d).filter(|d| d.contains('/')))?;
    if !code_file(path) || path.contains("/test") || path.contains(".test.") || path.contains("_test.") {
        return None;
    }
    ["\"", "'", "`"].iter().any(|q| text.contains(&format!("{q}{dir}/")) || text.contains(&format!("{q}./{dir}/"))).then(|| dir.to_string())
}

/// A program written where data or a report belongs (`stale.txt` holding a Python script that would write it: seen, and then read back
/// as the file's content).
pub(crate) fn program_for_data(path: &str, text: &str) -> bool {
    let data = matches!(path.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str(), "txt" | "md" | "markdown" | "csv" | "tsv" | "log");
    let t = text.trim_start();
    let code_lines = text
        .lines()
        .filter(|l| {
            let l = l.trim_start();
            l.starts_with("import ") || l.starts_with("from ") && l.contains(" import ") || l.starts_with("def ") || l.starts_with("const ") || l.starts_with("function ")
        })
        .count();
    data && (t.starts_with("#!/") || code_lines >= 2) && !t.starts_with("```") && !t.starts_with('#') || data && t.starts_with("#!/")
}

/// Source code, whose interface other files use.
fn code_file(path: &str) -> bool {
    matches!(
        path.rsplit('.').next().unwrap_or(""),
        "py" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "rs" | "go" | "java" | "kt" | "rb" | "php" | "cs" | "swift" | "c" | "h" | "cpp" | "hpp"
    )
}

/// Every definition of a source file, one per line with its number (`12: def get(self, key, default=None):`): its interface, when the
/// file is too long to show whole.
pub(crate) fn outline(text: &str) -> String {
    static DEF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^\s*(?:(?:pub(?:\([a-z]+\))?|export|async|public|private|protected|static|default)\s+)*(?:def|class|fn|function|struct|enum|trait|impl|interface|type|func|const\s+\w+\s*=\s*(?:async\s*)?\()\b").unwrap()
    });
    text.lines().enumerate().filter(|(_, l)| DEF.is_match(l)).take(80).map(|(n, l)| format!("{}: {}", n + 1, l.trim_end())).collect::<Vec<_>>().join("\n")
}

/// A value the model took from the parameter's documentation or made up as a wildcard, not from the task: in none of `grounds` (the
/// request, the step, earlier results), and either quoted in the parameter's description or a wildcard word. An ISO duration (`-P30D`) is
/// grounded when its number is ("the last 30 days").
pub(crate) fn ungrounded_example(value: &str, param_desc: &str, grounds: &str) -> bool {
    let v = value.trim().to_lowercase();
    if v.is_empty() || grounds.contains(&v) {
        return false;
    }
    static DURATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^-?p(?:t)?(\d+)[a-z]$").unwrap());
    if let Some(c) = DURATION.captures(&v) {
        let n = &c[1];
        let token = regex::Regex::new(&format!(r"\b{n}\b")).unwrap();
        return !token.is_match(grounds);
    }
    let wildcard = matches!(v.as_str(), "all" | "any" | "*" | "%" | "everything" | "none");
    wildcard || param_desc.to_lowercase().contains(&v)
}

/// A parameter that only chooses which fields a result returns (`fields`, `select`, `properties`).
pub(crate) fn selects_fields(p: &ParamSpec) -> bool {
    let d = p.description.to_lowercase();
    matches!(p.name.to_lowercase().as_str(), "fields" | "select" | "properties" | "attributes" | "columns" | "include_fields" | "includefields")
        && (d.is_empty() || ["include", "return", "result", "response"].iter().any(|w| d.contains(w)))
        && !d.contains(" set")
}

fn bind_view(meta: &ToolMetadata, step_text: &str) -> ToolMetadata {
    // an outside service's parameters are its filters and options (`state`, `limit`, `includeArchived`): each is one the step may ask for
    if meta.category == "mcp" {
        return meta.clone();
    }
    let text = step_text.to_lowercase();
    let mut m = meta.clone();
    m.params.retain(|p| {
        p.required
            || text.contains(&p.name.to_lowercase())
            // a word of the name ("timeout" of `timeout_secs`, "lines" of `max_lines`) is the step asking for it
            || p.name.split('_').any(|w| w.len() >= 4 && text.contains(&w.to_lowercase()))
            || p.ty == ParamType::String
    });
    m
}

/// `command` without its leading `cd <cwd> &&` (or `;`), when that is where it already runs.
pub(crate) fn strip_redundant_cd(command: &str, cwd: &str) -> Option<String> {
    let norm = |d: &str| d.trim().trim_matches(['"', '\'', '`']).trim_start_matches("./").trim_end_matches('/').to_string();
    let rest = command.trim_start().strip_prefix("cd ")?;
    let (dir, tail) = rest.split_once("&&").or_else(|| rest.split_once(';'))?;
    (norm(dir) == norm(cwd) && !norm(cwd).is_empty() && !tail.trim().is_empty()).then(|| tail.trim().to_string())
}

/// The directory of the workspace a shell step says it runs in ("…in proj", "inside the folder site", "cwd app"), unless the command
/// already goes there itself (`cd`, `-C`, a path through it).
pub(crate) fn directory_named(step: &str, command: &str, workspace: &std::path::Path) -> Option<String> {
    static IN_DIR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // "from cwd projects/app" names the directory after "cwd": the preposition must not take "cwd" itself as the name (seen: a test
        // run "from cwd projects/csvstats" run from the workspace root, collecting every project's tests)
        regex::Regex::new(r#"(?i)\b(?:in|inside|within|under|into|from|cwd|directory|folder|dir)\s+(?:cwd\s*[:=]?\s+)?(?:the\s+|a\s+|an\s+)?(?:(?:directory|folder|dir|repo|repository|project)\s+)?[`"']?([A-Za-z0-9_][A-Za-z0-9_./-]*)[`"']?"#).unwrap()
    });
    if command.trim_start().starts_with("cd ") || command.contains(" cd ") || command.contains("&& cd") {
        return None;
    }
    // "the site directory", "the app folder": the name before the word
    static NAMED_DIR: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"(?i)[`"']?([A-Za-z0-9_][A-Za-z0-9_./-]*)[`"']?\s+(?:directory|folder|dir)\b"#).unwrap());
    IN_DIR
        .captures_iter(step)
        .chain(NAMED_DIR.captures_iter(step))
        .map(|c| c[1].trim_end_matches(['.', '/']).to_string())
        .find(|d| !d.is_empty() && !d.starts_with("..") && workspace.join(d).is_dir() && !command.contains(d.as_str()))
}

/// The numbers of a data file (`.csv`, `.tsv`) that appear in none of `sources`: values a model made up while "writing" data that had to
/// be computed. Only numbers of three digits or more (or with decimals) count; two such numbers make it a finding.
pub(crate) fn invented_numbers(path: &str, content: &str, sources: &[&str]) -> Vec<String> {
    static NUM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\b\d+(?:\.\d+)?\b").unwrap());
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(ext.as_str(), "csv" | "tsv") {
        return vec![];
    }
    let mut out: Vec<String> = Vec::new();
    for m in NUM.find_iter(content) {
        let n = m.as_str();
        let digits = n.chars().filter(|c| c.is_ascii_digit()).count();
        if (digits >= 3 || n.contains('.')) && !sources.iter().any(|s| s.contains(n)) && !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    }
    if out.len() >= 2 {
        out.truncate(5);
        out
    } else {
        vec![]
    }
}

/// The numbers of a report written from records that are in none of its inputs and cannot be worked out from two of them (counts,
/// totals and medians a model typed): at least three, or nothing (a stray number is not evidence of typing).
pub(crate) fn invented_aggregates(content: &str, sources: &[&str]) -> Vec<String> {
    static NUM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\b\d+(?:\.\d+)?\b").unwrap());
    // dates and times are when, not how many: their parts (`…T05:25:14Z`) would ground, or "derive", nearly every count
    static WHEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?)?|\b\d{1,2}:\d{2}(?::\d{2}(?:\.\d+)?)?").unwrap()
    });
    let src = WHEN.replace_all(&sources.join("\n"), " ").into_owned();
    // whole numbers of the inputs, not substrings
    let tokens: std::collections::HashSet<&str> = NUM.find_iter(&src).map(|m| m.as_str()).collect();
    let known: Vec<f64> = {
        let mut v: Vec<f64> = tokens.iter().filter_map(|m| m.parse().ok()).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        v.dedup();
        v.truncate(300);
        v
    };
    let mut out: Vec<String> = Vec::new();
    for m in NUM.find_iter(content) {
        let n = m.as_str();
        let digits = n.chars().filter(|c| c.is_ascii_digit()).count();
        if (digits >= 2 || n.contains('.')) && !tokens.contains(n) && !crate::answer::derived(n, &known) && !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    }
    if out.len() >= 3 {
        out.truncate(5);
        out
    } else {
        vec![]
    }
}

/// `DFAE_EXTRACT_AUDIT=<file>`: for every string argument a step was bound with, one JSON line saying which extractor's entities hold
/// the value (`gliner`, `rules`, `both`, `none`). It answers whether the semantic extractor earns its keep: how often it is the only
/// source of a value that ends up in a tool call.
fn audit_extraction(task: &str, step: &str, tool: &str, args: &Map<String, Value>, entities: &[Entity]) {
    let Ok(path) = std::env::var("DFAE_EXTRACT_AUDIT") else { return };
    use std::io::Write;
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) else { return };
    for (k, v) in args {
        let Some(v) = v.as_str().filter(|v| !v.is_empty() && v.len() <= 300) else { continue };
        let holds = |src: &str| entities.iter().any(|e| e.source.contains(src) && !e.text.is_empty() && (v == e.text || v.contains(e.text.as_str())));
        let source = match (holds("gliner"), holds("rules")) {
            (true, true) => "both",
            (true, false) => "gliner",
            (false, true) => "rules",
            _ => "none",
        };
        let _ = writeln!(f, "{}", serde_json::json!({"task": task, "step": step, "tool": tool, "arg": k, "value": v, "source": source}));
    }
}

/// Some models end a reply with their own tool-call syntax (`</arg_value><arg_key>path</arg_key>…</tool_call>`): it is never part
/// of a file or an argument.
pub(crate) fn strip_tool_markup(text: &str) -> String {
    const MARKS: [&str; 5] = ["</arg_value>", "<arg_key>", "<tool_call>", "</tool_call>", "<arg_value>"];
    let cut = MARKS.iter().filter_map(|m| text.find(m)).min().unwrap_or(text.len());
    text[..cut].trim_end().to_string()
}

/// The names a step gives (a product, a person, a place, a quoted title) that a prose or page file about them must mention: a README
/// for "a tool called Brewster" that never says Brewster was written about something else, or is an empty shell. Only for prose and
/// pages; code and config files name things in their own ways.
pub(crate) fn missing_names(step: &str, path: &str, text: &str) -> Vec<String> {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(ext.as_str(), "md" | "markdown" | "html" | "htm" | "txt" | "rst") || path.ends_with(".gitignore") {
        return vec![];
    }
    const COMMON: &[&str] = &[
        "README",
        "Markdown",
        "HTML",
        "CSS",
        "JSON",
        "YAML",
        "TOML",
        "URL",
        "API",
        "UI",
        "UX",
        "SEO",
        "FAQ",
        "I",
        "A",
        "An",
        "The",
        "It",
        "Write",
        "Create",
        "Add",
        "Make",
        "Use",
        "Include",
        "Python",
        "JavaScript",
        "TypeScript",
        "Rust",
        "Go",
        "Node",
        "React",
        "Next",
        "Tailwind",
    ];
    let lower = text.to_lowercase();
    let mut names: Vec<String> = Vec::new();
    // quoted titles
    for part in step.split('"').skip(1).step_by(2) {
        let p = part.trim();
        if !p.is_empty() && p.len() <= 60 && !p.contains('/') && !p.contains('.') {
            names.push(p.to_string());
        }
    }
    // proper nouns: capitalised words that do not start a sentence
    let unquoted: String = step.split('"').step_by(2).collect::<Vec<_>>().join(" ");
    let mut sentence_start = true;
    for raw in unquoted.split_whitespace() {
        let w = raw.trim_matches(|c: char| !c.is_alphanumeric());
        let starts = sentence_start;
        sentence_start = raw.ends_with(['.', ':', '!', '?']);
        if starts || w.len() < 3 || w.contains(['/', '.', '_']) || COMMON.contains(&w) {
            continue;
        }
        if w.chars().next().is_some_and(|c| c.is_uppercase()) && w.chars().skip(1).any(|c| c.is_lowercase()) && !names.iter().any(|n| n == w) {
            names.push(w.to_string());
        }
    }
    names.into_iter().filter(|n| !lower.contains(&n.to_lowercase())).take(3).collect()
}

/// A long text stuck in a loop: one substantial line over and over (`*.egg-info` a hundred times), or a text that is mostly copies of
/// its own lines. Structural lines every real page and program repeats (`}`, `</div>`, `end`) are not evidence: only lines of 12
/// characters or more count (8 for a run of identical lines).
pub(crate) fn degenerate(text: &str) -> bool {
    // the same line (of 8 characters or more) forty times in a row: a starfield of 30 `<div class="star"></div>` is a page, a
    // loop goes on until the token limit
    let near: Vec<&str> = text.lines().map(str::trim).filter(|l| l.chars().count() >= 8).collect();
    let mut run = 1;
    for w in near.windows(2) {
        run = if w[0] == w[1] { run + 1 } else { 1 };
        if run >= 40 {
            return true;
        }
    }
    let lines: Vec<&str> = near.into_iter().filter(|l| l.chars().count() >= 12).collect();
    if lines.len() < 40 {
        return false;
    }
    let unique: std::collections::HashSet<&str> = lines.iter().copied().collect();
    (unique.len() as f64) / (lines.len() as f64) < 0.25
}

/// Keep each line at most twice in a row (and a long line three times in all): what is left of a loop. Short structural lines
/// (`</div>`, `}`) are legitimately everywhere and are only collapsed when they run on.
pub(crate) fn collapse_repeats(text: &str) -> String {
    let mut seen: std::collections::HashMap<&str, u32> = Default::default();
    let mut out: Vec<&str> = Vec::new();
    for l in text.lines() {
        let key = l.trim();
        if key.is_empty() {
            out.push(l);
            continue;
        }
        let n = seen.entry(key).or_insert(0);
        *n += 1;
        if (*n <= 3 || key.chars().count() < 20) && !(out.len() >= 2 && out[out.len() - 1].trim() == key && out[out.len() - 2].trim() == key) {
            out.push(l);
        }
    }
    out.join("\n").trim_end().to_string()
}

fn object(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

/// Merge `extra` into `base` for keys `base` does not have a usable value for.
fn fill(base: &mut Map<String, Value>, extra: &Map<String, Value>) {
    for (k, v) in extra {
        if base.get(k).map(|b| b.is_null() || b == &Value::String(String::new())).unwrap_or(true) {
            base.insert(k.clone(), v.clone());
        }
    }
}

impl Inner {
    /// Entities in a step's sentence (GLiNER + rules), merged with what the task already knows.
    async fn step_entities(&self, ctx: &Arc<TaskCtx>, text: &str) -> Vec<Entity> {
        let (task_type, mut known) = {
            let r = ctx.rec.lock().await;
            (r.route.as_ref().map(|x| x.task_type.clone()), r.entities.clone())
        };
        let labels = labels_for(task_type.as_deref());
        if let Ok(res) = self.extractor.extract(ExtractionRequest { text: text.to_string(), labels, threshold: 0.4 }).await {
            if res.backend.contains("gliner") {
                self.add_ledger(
                    ctx,
                    LedgerEntry {
                        ts: chrono::Utc::now(),
                        component: Component::Gliner,
                        model: res.backend.clone(),
                        purpose: "extract_step".into(),
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        cached_tokens: 0,
                        prefixed: false,
                        latency_ms: res.latency_ms,
                        cached: res.cached,
                        origin: None,
                        reasoning_tokens: 0,
                        cache_write_tokens: 0,
                        cost_usd: None,
                    },
                )
                .await;
            }
            // the step's own entities come first: they are the most specific
            let mut out = res.entities;
            for e in known.drain(..) {
                if !out.iter().any(|x| x.label == e.label && x.text == e.text) {
                    out.push(e);
                }
            }
            return out;
        }
        known
    }

    fn inputs_text(deps: &[Dep], per_dep_tokens: usize) -> String {
        deps.iter()
            .map(|(id, tool, summary, _)| {
                dfae_core::safety::wrap_untrusted(
                    &format!("{id} {}", tool.as_deref().unwrap_or("reasoning")),
                    &tokens::truncate_tokens(summary, crate::quarantine::records_cap(summary, per_dep_tokens)),
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Ask a model for the arguments of one tool call. The reply is merged, repaired and validated by the caller.
    #[allow(clippy::too_many_arguments)]
    async fn ask_for_args(
        &self,
        ctx: &Arc<TaskCtx>,
        tier: Tier,
        meta: &ToolMetadata,
        step: &Step,
        entities: &[Entity],
        prebound: &Map<String, Value>,
        deps: &[Dep],
        problem: Option<&str>,
        rejected: bool,
        temperature: f32,
    ) -> Result<Map<String, Value>, String> {
        let paid = tier == Tier::Planner;
        let ents = entities
            .iter()
            .filter(|e| e.label != "action")
            .take(24)
            .map(|e| format!("{}={}", e.label.replace(' ', "_"), e.text))
            .collect::<Vec<_>>()
            .join(" | ");
        // The model is asked for what the step needs, not for every knob of the tool: an optional number nobody mentioned
        // (`timeout_secs`) is a number a small model can run away with ("1200120120…" until the token limit).
        let mut asked = bind_view(meta, &step.description);
        // content a model already wrote (as plain text, in full) is never asked for again as a JSON string: that is the most expensive
        // thing a retry can do, and what is wrong with the arguments is not it
        asked
            .params
            .retain(|p| !(CONTENT_PARAMS.contains(&p.name.as_str()) && prebound.get(&p.name).and_then(|v| v.as_str()).is_some_and(|c| !c.trim().is_empty())));
        let meta = &asked;
        // both hosted models are billed by the token: compact signature (the parameter help rides in the schema), trimmed inputs.
        // An outside service's tool is the exception: what its parameters accept ("User ID, name, email, or \"me\"", "exactly one of")
        // is only in their descriptions, and a model that is not shown them guesses.
        let mcp = meta.category == "mcp";
        let sig = if mcp { meta.signature_detailed() } else { meta.signature() };
        let mut inputs = Self::inputs_text(deps, if paid { 120 } else { 400 });
        // an edit replaces text that exists: a model that is not shown the file invents it (or leaves it empty)
        if meta.name == "fs_edit"
            && let Some(file) = self.file_to_edit(prebound, entities, &step.description)
        {
            inputs.push_str(&format!("\n{}", dfae_core::safety::wrap_untrusted("FILE (copy old_string from it exactly)", &file)));
        }
        let values = ctx.base_ctx.lock().artifacts.iter().map(|(n, _, d)| format!("{{{{{n}}}}} = {d}")).collect::<Vec<_>>().join("; ");
        let goal = ctx.rec.lock().await.goal.clone();
        let step_text = if step.description.split_whitespace().count() < 9 {
            // a short step ("so what is its price ??") leans on the conversation: the last turns say what "its" is
            let recent: Vec<String> = {
                let turns = ctx.base_ctx.lock().turns.clone();
                turns
                    .iter()
                    .skip(turns.len().saturating_sub(2))
                    .map(|(q, a)| format!("user: {} → assistant: {}", tokens::truncate_tokens(q, 40), tokens::truncate_tokens(a, 60)))
                    .collect()
            };
            let recent = if recent.is_empty() { String::new() } else { format!("\nRECENT TURNS: {}", recent.join(" | ")) };
            format!("{}\nFULL REQUEST (background only; other steps do the other parts): {}{recent}", step.description, tokens::truncate_tokens(&goal, 300))
        } else {
            step.description.clone()
        };
        let mut user = prompts::bind_user(&sig, &step_text, &ents, &Value::Object(prebound.clone()).to_string(), &inputs, &values, problem, rejected);
        if mcp && let Some(notes) = self.mcp_tool_notes(&meta.name) {
            user.push_str(&format!("HOW TO USE THIS TOOL (the service's usage guide):\n{notes}\n"));
        }
        // what binds a shell command is told what the shell is, and that it may install (other tools need no such words)
        let system = match meta.name.as_str() {
            "shell" => format!("{}\n{}", prompts::BIND_SYSTEM, self.shell_environment(true)),
            "fs_edit" => format!(
                "{}\nold_string is copied exactly from the FILE (indentation included) and long enough to occur once; new_string replaces it.",
                prompts::BIND_SYSTEM
            ),
            _ if mcp => format!("{}\n{}", prompts::BIND_SYSTEM, prompts::BIND_MCP),
            _ => prompts::BIND_SYSTEM.to_string(),
        };
        let mut req = self.gen_request(tier, &system, user, "bind");
        req.json = true;
        req.temperature = temperature;
        // a self-hosted server can be told the exact shape: wrong parameter names and types become impossible
        req.schema = Some(meta.args_schema());
        // Choosing a path or a pattern is a few dozen tokens and is held to a small limit. A tool whose arguments *are* content — a
        // file's text, a shell command that may carry a script — is not: cutting that off mid-string is a broken JSON object.
        let has = |names: &[&str]| meta.params.iter().any(|p| names.contains(&p.name.as_str()));
        if has(CONTENT_PARAMS) {
            req.max_tokens = req.max_tokens.max(self.cfg.worker.content_max_tokens);
        } else if has(COMMAND_PARAMS) && step.description.contains("python3 script") {
            // a script that computes over saved records (see `planner::compute_with_scripts`): a program, not a command line
            req.max_tokens = req.max_tokens.max(self.cfg.worker.content_max_tokens.min(4000));
        } else if has(COMMAND_PARAMS) {
            req.max_tokens = req.max_tokens.max(600); // a command line: not a document, and a runaway must be cheap
        } else if paid {
            req.max_tokens = req.max_tokens.min(400);
        }
        let v = self.gen_json(ctx, tier, req).await?;
        // some models wrap the arguments: {"args": {...}}
        let v = v.get("args").filter(|a| a.is_object()).cloned().unwrap_or(v);
        let mut args = v.as_object().cloned().ok_or_else(|| "the reply was not a JSON object of arguments".to_string())?;
        for value in args.values_mut() {
            if let Value::String(t) = value {
                *t = strip_tool_markup(t);
            }
        }
        Ok(args)
    }

    /// The files this task has written so far (the last three, from the same project), as text for a prompt: what a file written now must
    /// agree with. Each is cut short; only files, never what is outside the workspace.
    async fn related_files(&self, ctx: &Arc<TaskCtx>, this_step: &str, target: &str, per_file: usize) -> String {
        let paths: Vec<String> = {
            let r = ctx.rec.lock().await;
            let Some(plan) = r.plan.as_ref() else { return String::new() };
            plan.steps
                .iter()
                .filter(|s| s.id != this_step && s.status == StepStatus::Succeeded && s.tool.as_deref() == Some("fs_write"))
                .filter_map(|s| s.args.get("path").and_then(|p| p.as_str()).map(String::from))
                .filter(|p| p != target)
                .collect()
        };
        // files in the same directory or one inside the other are one piece of work (`projects/lru/cache.py` and `projects/lru/tests/…`;
        // not `projects/intervals/…`, which only shares the first segment)
        let dir = |p: &str| p.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
        let mine = dir(target);
        let related = |p: &str| {
            let d = dir(p);
            d == mine || (!d.is_empty() && !mine.is_empty() && (d.starts_with(&format!("{mine}/")) || mine.starts_with(&format!("{d}/"))))
        };
        let mut shown: Vec<String> = Vec::new();
        for p in paths.iter().rev().filter(|p| related(p)).take(3) {
            if let Ok(full) = self.policy.guard().read_path(p)
                && let Ok(text) = std::fs::read_to_string(full)
                && !text.is_empty()
            {
                // the interface must be seen whole: a test written against the first 3500 characters of a module called a method
                // defined after them (seen: `cache.size()`, 7 tests failing with AttributeError)
                let budget = per_file.max(if code_file(p) { 8000 } else { 0 });
                let cut: String = text.chars().take(budget).collect();
                let body = if cut.len() < text.len() {
                    let outline = outline(&text);
                    if outline.is_empty() { format!("{cut}\n… [file continues]") } else { format!("{cut}\n… [file continues; every definition in it:]\n{outline}") }
                } else {
                    cut
                };
                shown.push(dfae_core::safety::wrap_untrusted(&format!("file {p}"), &body));
            }
        }
        // files the step or the request names that already exist (the sample a test counts the words of, the data a script reads): the
        // content must agree with them, and a model that has not seen them guesses
        let (goal, step_text) = {
            let r = ctx.rec.lock().await;
            (r.goal.clone(), r.plan.as_ref().and_then(|p| p.step(this_step)).map(|s| s.description.clone()).unwrap_or_default())
        };
        let mut named: Vec<String> = Vec::new();
        for w in step_text.split_whitespace().chain(goal.split_whitespace()) {
            let w = w.trim_matches(['`', '"', '\'', ',', '.', ':', ';', '(', ')']);
            if w.contains('.') && !w.contains("..") && w != target && !paths.iter().any(|p| p == w) && !named.iter().any(|n| n == w) {
                named.push(w.to_string());
            }
        }
        for p in named.iter().filter(|p| self.policy.guard().read_path(p).is_ok_and(|f| f.is_file())).take(2) {
            if let Ok(full) = self.policy.guard().read_path(p)
                && std::fs::metadata(&full).is_ok_and(|m| m.len() <= 20_000)
                && let Ok(text) = std::fs::read_to_string(full)
                && !text.is_empty()
            {
                // a source file the step works from (a module to split, code to port) is read whole, or with its every definition
                let budget = if code_file(p) { 8000 } else { 1500 };
                let cut: String = text.chars().take(budget).collect();
                let body = if cut.len() < text.len() {
                    let o = if code_file(p) { outline(&text) } else { String::new() };
                    if o.is_empty() { format!("{cut}\n… [file continues]") } else { format!("{cut}\n… [file continues; every definition in it:]\n{o}") }
                } else {
                    cut
                };
                shown.push(dfae_core::safety::wrap_untrusted(&format!("file {p} (exists)"), &body));
            }
        }
        if shown.is_empty() { String::new() } else { format!("RELATED FILES:\n{}", shown.join("\n")) }
    }

    /// The text of the file an edit step is about (as far as the model needs to see it), found from the arguments or the step.
    fn file_to_edit(&self, prebound: &Map<String, Value>, entities: &[Entity], step_text: &str) -> Option<String> {
        let candidates = prebound
            .get("path")
            .and_then(|p| p.as_str())
            .map(String::from)
            .into_iter()
            .chain(entities.iter().filter(|e| e.label == "file path").map(|e| e.text.clone()))
            .chain(
                step_text
                    .split_whitespace()
                    .map(|w| w.trim_matches(['`', '"', '\'', ',', '.', ':', ';', '(', ')']).to_string())
                    .filter(|w| w.contains('/') || w.contains('.')),
            );
        for c in candidates {
            if let Ok(p) = self.policy.guard().read_path(&c)
                && p.is_file()
                && let Ok(text) = std::fs::read_to_string(&p)
            {
                let shown: String = text.chars().take(8000).collect();
                return Some(if shown.len() < text.len() { format!("{shown}\n… [file continues]") } else { shown });
            }
        }
        None
    }

    /// "write {{prev_code}} to index.html", "save that code": the content is something said earlier, used by name — never
    /// written again.
    fn names_an_earlier_value(&self, ctx: &Arc<TaskCtx>, step: &Step) -> bool {
        static EARLIER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?i)\b(?:that|this|the|above|previous|earlier|last|same)\s+(?:code|page|html|snippet|script|text|reply|answer|content)\b")
                .unwrap()
        });
        let artifacts = ctx.base_ctx.lock().artifacts.clone();
        !artifacts.is_empty() && (EARLIER.is_match(&step.description) || artifacts.iter().any(|(n, _, _)| step.description.contains(n.as_str())))
    }

    fn step_tier_for_content(&self, step: &Step) -> Tier {
        if (step.planner && self.models.has(Tier::Planner)) || !self.models.has(Tier::Worker) { Tier::Planner } else { Tier::Worker }
    }

    /// The content of the file a step writes, from the request, the step and the earlier results.
    async fn write_content(&self, ctx: &Arc<TaskCtx>, step: &Step, args: &Map<String, Value>, deps: &[Dep], feedback: Option<&str>) -> Option<String> {
        let tier = self.step_tier_for_content(step);
        if !self.models.has(tier) {
            return None;
        }
        let goal = ctx.rec.lock().await.goal.clone();
        let values = ctx.base_ctx.lock().artifacts.iter().map(|(n, _, d)| format!("{{{{{n}}}}} = {d}")).collect::<Vec<_>>().join("; ");
        // The step is the instruction. The whole request is background, and only when the step alone is too thin to go on:
        // with two files in one request a small model writes the wrong one into the wrong file.
        let path = args.get("path").and_then(|p| p.as_str()).unwrap_or("");
        // what kind of file this is, for this project (a Next.js page is not a standalone HTML document), and the project it belongs to
        let project = crate::project::find(self.policy.workspace(), path);
        let contract = crate::project::content_contract(path, project.as_ref());
        let card = project.as_ref().and_then(crate::project::project_card);
        let mut user = format!("FILE TO WRITE (write only this one): {path}\nFILE CONTRACT: {contract}\nSTEP: {}\n", step.description);
        if let Some(card) = &card {
            user.push_str(&format!("{}\n", dfae_core::safety::wrap_untrusted("PROJECT", card)));
        }
        if step.description.split_whitespace().count() < 9 {
            user.push_str(&format!("BACKGROUND (the whole request; other files in it are written by other steps): {}\n", tokens::truncate_tokens(&goal, 300)));
        }
        // what the whole piece of work must satisfy, so this file fits it (names, behaviour the acceptance checks test)
        if let Some(b) = ctx.base_ctx.lock().brief.clone() {
            user.push_str(&format!("BRIEF OF THE WHOLE WORK (this step writes only the FILE TO WRITE): {}\n", tokens::truncate_tokens(&b, 250)));
        }
        let inputs = Self::inputs_text(deps, if tier == Tier::Planner { 150 } else { 1500 });
        if !inputs.is_empty() {
            user.push_str(&format!("INPUTS:\n{inputs}\n"));
        }
        // a file that exists is being replaced: what it holds may be what the framework needs (a stylesheet's `@import "tailwindcss"`, a
        // config's plugins), and a rewrite from scratch loses it
        let mut previous: Option<String> = None;
        if let Ok(existing) = self.policy.guard().read_path(path)
            && existing.is_file()
            && let Ok(old) = std::fs::read_to_string(&existing)
            && !old.trim().is_empty()
        {
            // the whole file, not its first 3000 characters: what is not shown is rewritten from imagination (seen: a fix that dropped
            // the `add` method the tests call)
            let shown: String = old.chars().take(24_000).collect();
            previous = Some(old.clone());
            user.push_str(&format!(
                "{}\nThis file already exists and is being replaced: keep what the project's tooling needs from it (imports, directives, configuration, exports the other files use).\n",
                dfae_core::safety::wrap_untrusted(&format!("CURRENT {path}"), &shown)
            ));
        }
        // a file that belongs to a project is written knowing the others (the tests of a module see the module; a page sees its styles)
        // with the project card at hand, the other files are shown shorter: the card already says what the project is
        let related = self.related_files(ctx, &step.id, path, if card.is_some() { 1200 } else { 3500 }).await;
        if !related.is_empty() {
            user.push_str(&format!("{related}\nThis file must fit with the files above (names, imports, paths, interfaces).\n"));
        }
        if !values.is_empty() {
            user.push_str(&format!("AVAILABLE VALUES (they are only for you to read here): {values}\n"));
        }
        if let Some(f) = feedback {
            user.push_str(&format!("YOUR PREVIOUS VERSION WAS REJECTED: {f}\nWrite the whole file again and fix that.\n"));
        }
        let mut req = self.gen_request(tier, prompts::CONTENT_SYSTEM, user.clone(), "content");
        // No frequency penalty: markup and code repeat their own tokens (`</div>`, `class`) by nature, and a penalty on them makes a
        // long page decay into word salad. Loops are caught afterwards by `degenerate`.
        req.temperature = 0.2;
        let text = strip_tool_markup(&strip_fences(&self.generate_text(ctx, tier, req).await.ok()?, path));
        // looping, or cut off by the limit / never finished (an unclosed tag, a half JSON object)
        let missing = missing_names(&step.description, path, &text);
        let unpinned = if path.ends_with("package.json") { crate::recipes::unpinned_deps(&text) } else { vec![] };
        let why = if degenerate(&text) {
            Some("it repeated the same lines".to_string())
        } else if !unpinned.is_empty() {
            Some(format!("it pins nothing for {}: give each dependency a known major version (\"^15.5.0\"), never latest or *", unpinned.join(", ")))
        } else if !missing.is_empty() {
            Some(format!("it does not mention {}, which the step names: the file is about that", missing.join(", ")))
        } else if let Some(lost) = previous.as_deref().and_then(|old| lost_in_rewrite(path, old, &text, &step.description)) {
            Some(lost)
        } else if let Some(dir) = workspace_prefix_in_code(path, &text, project.as_ref().map(|p| p.dir.as_str())) {
            Some(format!(
                "it refers to its own files as `{dir}/…`, the agent's workspace path: the project runs in {dir}, so its paths are relative to that \
                 (`data/notes.json`, not `{dir}/data/notes.json`)"
            ))
        } else if program_for_data(path, &text) {
            Some(format!(
                "it is a program, but {path} is a data or report file: write what the file holds (its lines, its table), not code that would \
                 produce it; if its values have to be computed, they are computed by a shell step that runs a script, not here"
            ))
        } else {
            crate::syntax::problem(&self.policy.workspace().join(path), &text).await
        };
        let Some(why) = why else {
            return (!text.trim().is_empty()).then_some(text);
        };
        self.emit(ctx, EventKind::Warning { message: format!("{path}: the first version was rejected ({why}); it is written again") }).await;
        // once more, hotter and with a heavier penalty, told what went wrong and to keep it short
        let mut req = self.gen_request(
            tier,
            prompts::CONTENT_SYSTEM,
            format!(
                "{user}YOUR PREVIOUS VERSION WAS REJECTED: {why}. Write the whole file again, complete, following the FILE CONTRACT, and with no repetition.\n"
            ),
            "content",
        );
        req.temperature = 0.4;
        let again = strip_tool_markup(&strip_fences(&self.generate_text(ctx, tier, req).await.ok()?, path));
        let text = if degenerate(&again) { collapse_repeats(&again) } else { again };
        (!text.trim().is_empty()).then_some(text)
    }

    /// Decide what a brief step becomes and bind its arguments. Returns the concrete step.
    ///
    /// `feedback` is set when a previous implementation of this step ran and its result was unusable (the file it wrote
    /// does not parse): the generated parts are produced again by a model, told what was wrong.
    pub(crate) async fn implement_step(self: &Arc<Self>, ctx: &Arc<TaskCtx>, step: &Step, deps: &[Dep], feedback: Option<&str>) -> Result<Step, StepFailure> {
        let fail = |kind: ErrorKind, m: String| StepFailure { kind, message: m };
        let allowed = ctx.allowed.lock().clone();
        let scoped: Vec<ToolMetadata> = self.scoped_metas(ctx).into_iter().filter(|m| allowed.contains(&m.name)).collect();
        let entities = self.step_entities(ctx, &step.description).await;

        // ---- what kind of action? -------------------------------------------------
        let mut tool = step.tool.clone().filter(|t| scoped.iter().any(|m| &m.name == t));
        let mut how: Vec<&str> = Vec::new();
        let mut direct_args: Option<Map<String, Value>> = None;
        if tool.is_none() {
            // the planner left it to thinking; a request that binds to a tool outright is still just a tool call
            if let Some(calls) = bind_direct(&scoped, &step.description, &entities)
                && calls.len() == 1
            {
                tool = Some(calls[0].tool.clone());
                direct_args = calls[0].args.as_object().cloned();
                how.push("rules");
            }
        }
        let mut done = step.clone();
        done.brief = false;
        let Some(tool) = tool else {
            // reasoning: the worker model writes it, unless the planner wants the planner model to
            done.kind = StepKind::Reasoning;
            done.tool = None;
            done.how = Some("reasoning".into());
            self.emit(ctx, EventKind::StepImplemented { step_id: step.id.clone(), how: "reasoning".into(), tool: None, args: String::new() }).await;
            return Ok(done);
        };
        let meta = scoped.iter().find(|m| m.name == tool).cloned().ok_or_else(|| fail(ErrorKind::NotFound, format!("tool '{tool}' is not available")))?;

        // A planner's sentence about a file describes it ("a landing page with `Earth` in the title"): a quoted word in it is not the file's
        // content. Content comes from a model that writes it, unless the sentence is a short, literal "write 'x' to y".
        let describes_content = meta.name == "fs_write" && step.description.split_whitespace().count() >= 12;
        let mut entities_for_args: Vec<Entity> =
            if describes_content { entities.iter().filter(|e| e.label != "quoted").cloned().collect() } else { entities.clone() };
        // A file step's path is the one its own sentence names (`site/app/page.tsx`), never one the request happens to contain.
        if matches!(meta.name.as_str(), "fs_write" | "fs_edit") {
            entities_for_args = step_paths_only(entities_for_args, &step.description);
        }
        // ---- arguments: the planner's, then rules, then entities --------------------
        let mut args = object(&step.args);
        // an outside service's arguments the planner wrote in its sentence (`state="In Review" limit=250`): the planner read the tool's
        // documentation and chose them; the worker guessing again picks another filter (seen: `triagedAt` for "completed since")
        if meta.category == "mcp" && args.is_empty() && feedback.is_none() {
            for (k, v) in named_values(&step.description, &meta) {
                args.insert(k, v);
            }
        }
        if feedback.is_some() {
            for k in ["content", "new_string", "text", "body"] {
                args.remove(k);
            }
        }
        let planned = !args.is_empty();
        if let Some(d) = &direct_args {
            fill(&mut args, d);
        }
        if meta.validate_args(&Value::Object(args.clone())).is_err()
            && let Some(calls) = bind_direct(std::slice::from_ref(&meta), &step.description, &entities)
            && let Some(c) = calls.iter().find(|c| c.tool == tool)
        {
            fill(&mut args, &object(&c.args));
            if !how.contains(&"rules") {
                how.push("rules");
            }
        }
        if meta.validate_args(&Value::Object(args.clone())).is_err() {
            if let Some(f) = repair::fix_args(&meta, &Value::Object(args.clone()), &step.description, &entities_for_args) {
                args = object(&f.args);
                if !how.contains(&"rules") {
                    how.push("rules");
                }
            } else {
                // not complete yet, but what the entities do supply is taken before any model is asked
                let (partial, added) = repair::fill_partial(&meta, &Value::Object(args.clone()), &step.description, &entities_for_args);
                if added {
                    args = object(&partial);
                    if !how.contains(&"rules") {
                        how.push("rules");
                    }
                }
            }
        }
        let valid = |a: &Map<String, Value>| -> Result<(), String> {
            meta.validate_args(&Value::Object(a.clone()))?;
            let bad = planner::malformed_placeholders(&Value::Object(a.clone()));
            if !bad.is_empty() {
                return Err(format!(
                    "{} is not a value: write the real text, or {{{{<step id>}}}} / {{{{prev_code}}}} to use an earlier result",
                    bad.join(", ")
                ));
            }
            // what a step prints is never a path: a small model told it may use {{s1}} puts it everywhere, a file name included
            for k in ["path", "cwd", "from", "to", "dir", "directory"] {
                if a.get(k).and_then(|v| v.as_str()).is_some_and(|p| p.contains("{{")) {
                    return Err(format!("`{k}` must be written out as a path, not taken from a step's output ({{{{…}}}})"));
                }
            }
            // a directory to run in is one the workspace has by now (the steps before this one have run): a made-up one
            // (`/workspace/site`, `site/background`) is the model's mistake to correct here, not a failed step to re-plan
            if let Some(c) = a.get("cwd").and_then(|v| v.as_str()).filter(|c| !c.is_empty() && !c.contains("{{")) {
                match self.policy.guard().read_path(c) {
                    Ok(p) if p.is_dir() => {}
                    Ok(_) => return Err(format!("`cwd` '{c}' is not a directory of the workspace: use one that exists, or leave cwd out")),
                    Err(_) => return Err(format!("`cwd` '{c}' is outside the workspace: use a directory inside it, relative (`site`), or leave cwd out")),
                }
            }
            // an edit replaces text the file has: a model that invented it is told so here, not by a failed step and a re-plan
            if meta.name == "fs_edit"
                && let (Some(path), Some(old)) = (a.get("path").and_then(|v| v.as_str()), a.get("old_string").and_then(|v| v.as_str()))
                && !path.contains("{{")
            {
                if old.is_empty() {
                    return Err("old_string is empty: copy the exact text to replace from the FILE".into());
                }
                if let Ok(p) = self.policy.guard().read_path(path)
                    && let Ok(text) = std::fs::read_to_string(p)
                {
                    let n = text.matches(old).count();
                    if n == 0 {
                        return Err(format!("old_string is not in {path}: copy a piece of it exactly from the FILE (indentation included)"));
                    }
                    if n > 1 && a.get("replace_all").and_then(|v| v.as_bool()) != Some(true) {
                        return Err(format!("old_string occurs {n} times in {path}: make it longer so it occurs once (or set replace_all)"));
                    }
                }
            }
            // a `{{id}}` template may only name a step this one depends on
            for r in planner::template_refs(&Value::Object(a.clone())) {
                if !step.depends_on.contains(&r) && !crate::session::ARTIFACT_NAMES.contains(&r.as_str()) {
                    return Err(format!("{{{{{r}}}}} is not one of this step's inputs ({})", step.depends_on.join(", ")));
                }
            }
            Ok(())
        };
        // A file's content is written as plain text by a model, not squeezed into a JSON string (see `CONTENT_SYSTEM`); the
        // rules have already found the path.
        // A page or document a planner's step describes ("a contact page for Petal Lane with a title, the address \"12 Market Street\" and
        // opening hours") is not the one quoted fragment in that sentence: the rules bound the quote as the whole file (seen: a 28-byte
        // contact page). The content writer writes it. (A request that gives the content itself — `create notes.txt with "hello"` —
        // says little besides the quote, and keeps it.)
        if meta.name == "fs_write"
            && step.brief
            && let (Some(path), Some(content)) = (args.get("path").and_then(|p| p.as_str()), args.get("content").and_then(|c| c.as_str()))
            && matches!(path.rsplit('.').next().map(|e| e.to_ascii_lowercase()).as_deref(), Some("html" | "htm" | "md" | "markdown"))
            && step.description.split_whitespace().count() > content.split_whitespace().count() + 12
            && content.len() < 400
        {
            args.remove("content");
        }
        let wants_content = meta.name == "fs_write"
            && args.get("path").and_then(|p| p.as_str()).is_some_and(|p| !p.is_empty() && !p.contains("{{"))
            && args.get("content").and_then(|c| c.as_str()).is_none_or(|c| c.trim().is_empty())
            && !self.names_an_earlier_value(ctx, step);
        let mut written = None;
        if wants_content && self.models.has(self.step_tier_for_content(step)) {
            written = self.write_content(ctx, step, &args, deps, feedback).await;
            // A page that did not come back is written again by the content writer, told so — never squeezed into a JSON string by the
            // argument binder, whose 3-sample vote wrote up to four whole pages inside JSON (coding plan X7: 11.4k output tokens, then
            // "cannot determine the arguments of fs_write").
            if written.is_none() {
                let why = "your previous reply was empty or could not be used: reply with the complete file and nothing else";
                let told = feedback.map(|f| format!("{f}; {why}")).unwrap_or_else(|| why.to_string());
                written = self.write_content(ctx, step, &args, deps, Some(&told)).await;
            }
            if written.is_none() {
                let path = args.get("path").and_then(|p| p.as_str()).unwrap_or("");
                return Err(fail(ErrorKind::Other, format!("the content of {path} could not be written: the content writer returned nothing usable twice")));
            }
        }
        if let Some(text) = written {
            // a data file whose numbers come from nowhere was typed, not computed: a model cannot add up 200 rows in its head
            let path = args.get("path").and_then(|p| p.as_str()).unwrap_or("");
            let goal = ctx.rec.lock().await.goal.clone();
            let mut sources: Vec<&str> = deps.iter().flat_map(|(_, _, summary, full)| [summary.as_str(), full.as_str()]).collect();
            sources.extend([goal.as_str(), step.description.as_str()]);
            let mut invented = invented_numbers(path, &text, &sources);
            // a report written from a list of records (an outside service's issues, a page of results): its counts, totals and
            // medians are computed, and a model typing them gets them wrong or leaves them out (seen: "median: N/A")
            let from_records = deps.iter().any(|(_, _, summary, _)| crate::quarantine::record_count(&summary.lines().map(String::from).collect::<Vec<_>>()) > 0);
            if invented.is_empty() && from_records {
                let now = crate::pipeline::now_line(self.cfg.routines.timezone.as_deref());
                let mut with_now = sources.clone();
                with_now.push(now.as_str());
                invented = invented_aggregates(&text, &with_now);
            }
            if !invented.is_empty() {
                return Err(fail(
                    ErrorKind::Other,
                    format!(
                        "the values written to {path} ({}) are in none of the step's inputs: values that have to be computed (totals, counts, \
                         aggregates) are computed by a script — a shell step that reads the data and writes {path} — never typed",
                        invented.join(", ")
                    ),
                ));
            }
            args.insert("content".into(), Value::String(text));
            how.push(if self.step_tier_for_content(step) == Tier::Planner { "planner" } else { "worker" });
        }
        // An outside service's tool whose parameters are all optional validates with none: `list_issues({})` for "the issues assigned
        // to me that are not done" lists every issue (seen: the assignee, the state and the limit the step named were all dropped, and
        // `list_comments({})` failed with "provide exactly one of issueId, …"). Its arguments are the worker's to choose, from the step.
        let choose = meta.category == "mcp" && !planned && feedback.is_none() && !meta.params.is_empty() && self.models.has(Tier::Worker);
        if valid(&args).is_ok() && !choose {
            if how.is_empty() {
                how.push(if planned { "plan" } else { "rules" });
            }
        } else {
            // ---- the models: the worker model first, the planner model only if the worker model cannot ----
            let mut problem = feedback.map(str::to_string).or_else(|| valid(&args).err());
            let mut ladder: Vec<Tier> = Vec::new();
            // a step the planner kept for itself (a fix the worker model could not make) is bound by the planner model
            if step.planner && self.models.has(Tier::Planner) {
                ladder.push(Tier::Planner);
            } else {
                if self.models.has(Tier::Worker) {
                    ladder.extend([Tier::Worker, Tier::Worker]);
                }
                if self.models.has(Tier::Planner) {
                    ladder.push(Tier::Planner);
                }
            }
            // arguments that are already valid are only being chosen better: one ask, and what there was stands if it fails
            if choose && valid(&args).is_ok() {
                ladder.truncate(1);
            }
            if ladder.is_empty() {
                return Err(fail(
                    ErrorKind::InvalidArgs,
                    format!("cannot determine the arguments of {tool}: {} (no language model is configured to help)", problem.unwrap_or_default()),
                ));
            }
            let mut satisfied = false;
            let mut rejected = feedback.is_some(); // the first ask says what is missing; later ones say what was wrong with the answer
            for (rung, tier) in ladder.into_iter().enumerate() {
                // A second self-hosted try is a vote: three samples, and the answer most of the valid ones agree on wins.
                // Self-hosted tokens are free, and one wrong sample no longer decides the step.
                // Never for content (`new_string`, `body`…): three samples of a page cost three pages, and a vote on prose decides nothing.
                let content_view = meta.params.iter().any(|p| CONTENT_PARAMS.contains(&p.name.as_str()) && p.name != "text");
                let samples = if tier == Tier::Worker && rung == 1 && !content_view { 3 } else { 1 };
                let temperature = if samples > 1 { 0.5 } else { 0.1 };
                let asks = (0..samples).map(|_| self.ask_for_args(ctx, tier, &meta, step, &entities, &args, deps, problem.as_deref(), rejected, temperature));
                let mut candidates: Vec<Map<String, Value>> = Vec::new();
                for reply in futures_util::future::join_all(asks).await {
                    match reply {
                        Ok(got) => {
                            let mut merged = args.clone();
                            // the model's values replace rule guesses only where the rules had nothing valid
                            for (k, v) in got {
                                merged.entry(k).or_insert(v);
                            }
                            if let Some(f) = repair::fix_args(&meta, &Value::Object(merged.clone()), &step.description, &entities_for_args) {
                                merged = object(&f.args);
                            }
                            let mut verdict = valid(&merged);
                            // a directory that is nowhere is no reason to throw the command away: without it the command runs in the workspace
                            if verdict.as_ref().is_err_and(|e| e.starts_with("`cwd`")) && !meta.params.iter().any(|p| p.name == "cwd" && p.required) {
                                merged.remove("cwd");
                                verdict = valid(&merged);
                            }
                            match verdict {
                                Ok(()) => candidates.push(merged),
                                Err(e) => problem = Some(e),
                            }
                        }
                        Err(e) => problem = Some(e),
                    }
                }
                if let Some(best) = majority(candidates) {
                    args = best;
                    how.push(if tier == Tier::Planner {
                        "planner"
                    } else if samples > 1 {
                        "worker-vote"
                    } else {
                        "worker"
                    });
                    satisfied = true;
                    break;
                }
                rejected = true;
            }
            if !satisfied && choose && valid(&args).is_ok() {
                how.push("rules");
                satisfied = true;
            }
            if !satisfied {
                return Err(fail(
                    ErrorKind::InvalidArgs,
                    format!(
                        "cannot determine the arguments of {tool} for \"{}\": {}",
                        tokens::truncate_tokens(&step.description, 20),
                        problem.unwrap_or_default()
                    ),
                ));
            }
        }

        // `cd proj && make` with cwd already `proj`: the cd would fail where it is, and the command is right without it
        if tool == "shell"
            && let (Some(cwd), Some(command)) = (args.get("cwd").and_then(|c| c.as_str()), args.get("command").and_then(|c| c.as_str()))
            && let Some(rest) = strip_redundant_cd(command, cwd)
        {
            args.insert("command".into(), Value::String(rest));
            how.push("rules");
        }

        // "…in proj": a command that does not say where it runs, for a step that names a directory that exists, runs there
        // (a cwd of "." says nothing: it is where a command runs anyway)
        if tool == "shell" && args.get("cwd").and_then(|c| c.as_str()).is_some_and(|c| matches!(c.trim(), "" | "." | "./")) {
            args.remove("cwd");
        }
        if tool == "shell" && args.get("cwd").is_none() && meta.params.iter().any(|p| p.name == "cwd") {
            let command = args.get("command").and_then(|c| c.as_str()).unwrap_or("");
            if let Some(dir) = directory_named(&step.description, command, self.policy.workspace()) {
                args.insert("cwd".into(), Value::String(dir));
                how.push("rules");
            }
        }

        // A server never returns: run in the foreground it holds the step until its timeout. The planner's sentence ("in the background") and
        // the command itself say so; a small model forgets to set the flag.
        if tool == "shell" && args.get("background").is_none() && meta.params.iter().any(|p| p.name == "background") {
            let command = args.get("command").and_then(|c| c.as_str()).unwrap_or("");
            if implies_background(&step.description, command) {
                args.insert("background".into(), Value::Bool(true));
                how.push("rules");
            }
        }
        // A filter value nobody asked for: the example the parameter's own documentation gives (`updatedAt: "-P1D"`, copied from "e.g.,
        // -P1D") or a wildcard (`team: "all"`). Either one silently narrows or breaks the result (seen: "the issues of the workspace" fetched
        // as those updated in the last day). A value the step, the request or an earlier result holds is kept.
        if meta.category == "mcp" && !planned {
            let goal = ctx.rec.lock().await.goal.clone();
            let grounds = format!("{goal}\n{}\n{}", step.description, deps.iter().map(|d| d.2.as_str()).collect::<Vec<_>>().join("\n")).to_lowercase();
            for p in meta.params.iter().filter(|p| !p.required) {
                if let Some(v) = args.get(&p.name).and_then(|v| v.as_str()).map(str::to_string)
                    && ungrounded_example(&v, &p.description, &grounds)
                {
                    args.remove(&p.name);
                    how.push("rules");
                }
            }
        }
        // A parameter that chooses the fields of an outside service's result narrows what every later step can read (seen: `fields:
        // ["id","title","url"]` for "my issues that are not done", and nobody could tell which were done). Results are compacted for the
        // models anyway: unless the user's request is about fields, such a parameter is left out.
        if meta.category == "mcp" {
            let goal = ctx.rec.lock().await.goal.to_lowercase();
            for p in meta.params.iter().filter(|p| !p.required && selects_fields(p)) {
                if args.contains_key(&p.name) && !goal.contains("field") && !goal.contains("column") {
                    args.remove(&p.name);
                    how.push("rules");
                }
            }
        }
        audit_extraction(&ctx.id, &step.id, &tool, &args, &entities);
        done.kind = StepKind::Tool;
        done.tool = Some(tool.clone());
        done.args = Value::Object(args.clone());
        done.approval_required = meta.requires_approval;
        let how = how.join("+");
        done.how = Some(how.clone());
        self.emit(
            ctx,
            EventKind::StepImplemented { step_id: step.id.clone(), how, tool: Some(tool), args: tokens::truncate_tokens(&Value::Object(args).to_string(), 40) },
        )
        .await;
        Ok(done)
    }

    /// A planner says "index.html exists" for a step that wrote `site/index.html`: the file it named exists under the
    /// path the step used, so the expectation holds.
    fn satisfied_by_arguments(&self, c: &Check, step: &Step) -> bool {
        let Check::FileExists { path } = c else { return false };
        let want = path.trim_start_matches("./").trim_end_matches('/');
        // "report.md exists" of a step that ran in `proj`: the file is where the step was
        if let Some(cwd) = step.args.get("cwd").and_then(|v| v.as_str()).filter(|c| !c.is_empty())
            && self.policy.guard().exists(&format!("{}/{want}", cwd.trim_end_matches('/'))).unwrap_or(false)
        {
            return true;
        }
        let mut texts = Vec::new();
        if let Some(m) = step.args.as_object() {
            texts.extend(m.values().filter_map(|v| v.as_str()));
        }
        texts.iter().any(|t| {
            let t = t.trim_start_matches("./").trim_end_matches('/');
            (t.ends_with(&format!("/{want}")) || want.ends_with(&format!("/{t}")) || t == want)
                && self.policy.guard().read_path(t).map(|p| p.exists()).unwrap_or(false)
        })
    }

    /// Did a step's result meet what the planner expected of it? `Some(reason)` if the decision model says no.
    pub(crate) async fn judge_step(&self, ctx: &Arc<TaskCtx>, step: &Step, output: &str) -> Option<String> {
        let expect = step.expect.as_deref()?;
        // what code can check, code checks: facts about files and output need no model, and a model must not overrule them
        let (checks, understood) = crate::planner::expect_checks(expect);
        let mut missed: Vec<String> = Vec::new();
        for c in &checks {
            if let Check::UrlServes { url, value } = c {
                // a server that was just started builds on its first request: it is given time to come up
                if let Err(why) = crate::verify::probe_url(url, value.as_deref(), std::time::Duration::from_secs(45)).await {
                    missed.push(format!("{} ({why})", c.describe()));
                }
                continue;
            }
            let (pass, ev) = self.eval_check(c, output);
            if !pass && !self.satisfied_by_arguments(c, step) {
                missed.push(format!("{} ({ev})", c.describe()));
            }
        }
        if !missed.is_empty() {
            return Some(format!("not met: {}", missed.join("; ")));
        }
        if understood {
            return None;
        }
        let entities = ctx.rec.lock().await.entities.clone();
        let mut st = self.decision_state(&format!("STEP: {}\nEXPECTATION: {expect}", step.description), &entities);
        st.completion_facts = Some(CompletionFacts {
            steps_ok: 1,
            steps_failed: 0,
            steps_total: 1,
            checks_passed: 0,
            checks_failed: 0,
            evidence: tokens::truncate_tokens(output, 600),
        });
        let p = self.note(ctx, self.decider.judge_step(st).await).await;
        (p < 0.35).then(|| format!("the result does not meet the expectation \"{expect}\" (decision model: {p:.2})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_typed_into_a_report_from_records_are_caught() {
        let src = "issues: 50 records\nissues: {\"id\":\"DEC-1\",\"status\":\"Done\"}";
        assert_eq!(invented_aggregates("| Shayan | 25 | 1 |\n| Keyhan | 14 | 3 |\n| Total | 43 | 4 |", &[src]), vec!["25", "14", "43"]);
        assert!(invented_aggregates("50 issues were read; see DEC-1", &[src]).is_empty());
        let stamps = "issues: 2 records\n{\"createdAt\":\"2026-11-14T05:25:43.506Z\"}";
        assert_eq!(invented_aggregates("| a | 25 | 14 | 43 |", &[stamps]), vec!["25", "14", "43"], "a timestamp's digits are not the counts");
    }

    #[test]
    fn a_project_does_not_name_its_files_by_the_agents_workspace_path() {
        let route = "const dataFile = path.join(process.cwd(), \"projects/notes-app/data/notes.json\");";
        assert_eq!(workspace_prefix_in_code("projects/notes-app/src/app/api/notes/route.ts", route, Some("projects/notes-app")).as_deref(), Some("projects/notes-app"));
        let ok = "const dataFile = path.join(process.cwd(), \"data/notes.json\");";
        assert_eq!(workspace_prefix_in_code("projects/notes-app/src/app/api/notes/route.ts", ok, Some("projects/notes-app")), None);
        assert_eq!(workspace_prefix_in_code("projects/notes-app/README.md", route, Some("projects/notes-app")), None, "documents may say where it is");
    }

    #[test]
    fn running_the_tests_is_not_doing_the_work() {
        assert!(check_only("cd projects/csvstats && (pytest -q 2>&1 || python3 -m pytest -q 2>&1); echo EXIT:$?"));
        assert!(check_only("run the existing test suite for projects/csvstats and capture the results"));
        assert!(check_only("npm run build"));
        assert!(!check_only("python3 - <<'EOF'\nopen('a.py','w').write(x)\nEOF"), "a script that writes");
        assert!(!check_only("npm install && npm test"), "an install changes things");
        assert!(!check_only("sed -i 's/a/b/' x.py && pytest"));
        assert!(!check_only("git commit -m tests"));
    }

    #[test]
    fn a_directory_after_cwd_is_where_a_command_runs() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("projects/csvstats")).unwrap();
        assert_eq!(directory_named("run `python3 -m pytest -v` from cwd projects/csvstats and capture the test results", "python3 -m pytest -v", ws.path()).as_deref(), Some("projects/csvstats"));
        assert_eq!(directory_named("run the tests in projects/csvstats", "python3 -m pytest", ws.path()).as_deref(), Some("projects/csvstats"));
    }

    #[test]
    fn a_documentation_example_is_not_a_filter_the_step_asked_for() {
        let g = "list up to 250 issues across the linear workspace, including archived issues";
        assert!(ungrounded_example("-P1D", "Updated after: ISO-8601 date/duration (e.g., -P1D)", g));
        assert!(ungrounded_example("all", "Team name or ID", g));
        assert!(!ungrounded_example("-P30D", "Completed after: ISO-8601 date/duration (e.g., -P1D)", "issues completed in the last 30 days"));
        assert!(!ungrounded_example("me", "User ID, name, email, or \"me\"", "issues assigned to me that are not done"));
        assert!(!ungrounded_example("Decillion", "Team name or ID", "issues of the decillion team"));
        assert!(!ungrounded_example("In Review", "State type, name, or ID", "the issues in review"));
    }

    #[test]
    fn arguments_the_planner_wrote_in_its_sentence_are_read() {
        let p = |n: &str, t: ParamType| ParamSpec::new(n, t, false, "");
        let meta = ToolMetadata {
            name: "mcp__linear__list_issues".into(),
            description: String::new(),
            category: "mcp".into(),
            risk: Risk::Low,
            requires_approval: false,
            side_effects: false,
            reversible: true,
            cost_class: "medium".into(),
            params: vec![p("team", ParamType::String), p("state", ParamType::String), p("limit", ParamType::Number), p("includeArchived", ParamType::Boolean)],
            keywords: vec![],
            direct_patterns: vec![],
            cacheable: true,
            contract: vec![],
        };
        let got = named_values("List the issues with list_issues team=\"Decillion\" state='In Review' limit=250 includeArchived=true; note: done.", &meta);
        assert_eq!(
            got,
            vec![
                ("team".to_string(), json!("Decillion")),
                ("state".to_string(), json!("In Review")),
                ("limit".to_string(), json!(250.0)),
                ("includeArchived".to_string(), json!(true))
            ]
        );
        assert!(named_values("issues completed since 2026-10-29", &meta).is_empty());
    }

    #[test]
    fn a_run_that_is_for_seeing_what_fails_is_recognised() {
        assert!(diagnostic("Run the project's existing tests with `python3 -m pytest` from projects/inventory, without changing tests, and capture the failure output."));
        assert!(diagnostic("run the build to see the errors"));
        assert!(!diagnostic("Run the tests and fix any failures until they all pass"));
        assert!(!diagnostic("run the complete test suite and report the result"));
    }

    #[test]
    fn a_rewrite_that_drops_what_it_should_keep_is_caught() {
        let old = "class Inventory:\n    def __init__(self):\n        self.items = {}\n\n    def add(self, sku, price, stock):\n        self.items[sku] = stock\n\n    def available(self, sku):\n        return self.items[sku]\n\n    def reserve(self, sku, qty):\n        pass\n";
        let dropped = "class Inventory:\n    def __init__(self):\n        self._items = {}\n\n    def add_item(self, name, price, stock):\n        pass\n\n    def available(self, sku):\n        return 0\n\n    def reserve(self, sku, qty):\n        pass\n";
        assert!(lost_in_rewrite("inventory.py", old, dropped, "fix the bugs in inventory.py").unwrap().contains("removes add"));
        let fixed = old.replace("self.items[sku] = stock", "self.items[sku] = self.items.get(sku, 0) + stock");
        assert_eq!(lost_in_rewrite("inventory.py", old, &fixed, "fix the bugs in inventory.py"), None);
        assert_eq!(lost_in_rewrite("inventory.py", old, dropped, "rename add to add_item"), None, "a rename the step asks for");
        assert_eq!(lost_in_rewrite("notes.md", old, "", "fix"), None, "only source files");
    }

    #[test]
    fn a_program_written_into_a_report_is_recognised() {
        assert!(program_for_data("reports/stale.txt", "#!/usr/bin/env python3\nimport json\nprint(1)\n"));
        assert!(program_for_data("out.csv", "import csv\nfrom pathlib import Path\nrows = []\n"));
        assert!(!program_for_data("reports/stale.txt", "DEC-52\nDEC-58\n"));
        assert!(!program_for_data("README.md", "# Tool\n\nRun it:\n\n```\nimport x\nfrom y import z\n```\n"), "a document that shows code is a document");
        assert!(!program_for_data("app.py", "import json\nimport os\n"));
    }

    #[test]
    fn a_long_module_shows_its_whole_interface() {
        let src = "import threading\n\nclass LRUCache:\n    def __init__(self, capacity):\n        pass\n    def get(self, key):\n        pass\n\n    def size(self) -> int:\n        return 0\n\nasync def warm(cache):\n    pass\n";
        let o = outline(src);
        assert_eq!(o, "3: class LRUCache:\n4:     def __init__(self, capacity):\n6:     def get(self, key):\n9:     def size(self) -> int:\n12: async def warm(cache):");
        assert!(outline("export function merge(a, b) {}\nconst x = 1;\npub fn run() {}").contains("export function merge") );
    }

    #[test]
    fn a_parameter_that_chooses_result_fields_is_recognised() {
        let p = |n: &str, d: &str| ParamSpec::new(n, ParamType::String, false, d);
        assert!(selects_fields(&p("fields", "Fields to include in each result. `id` is always included. (JSON array)")));
        assert!(!selects_fields(&p("fields", "Custom field values to set on the issue: a map of name to value")), "fields to set are data");
        assert!(!selects_fields(&p("state", "State type, name, or ID")));
    }
    use serde_json::json;

    fn m(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn computed_data_that_was_typed_is_caught() {
        use super::invented_numbers;
        let src = "order_id,region,units,unit_price\n1000,north,1,5\n1001,west,5,36";
        assert_eq!(invented_numbers("totals.csv", "region,revenue\nnorth,2914\nwest,3068\n", &[src]), vec!["2914", "3068"]);
        assert!(invented_numbers("copy.csv", "order_id,region\n1000,north\n1001,west\n", &[src]).is_empty(), "copied values are in the input");
        assert!(invented_numbers("notes.md", "north 2914, west 3068", &[src]).is_empty(), "only data files");
        assert!(invented_numbers("t.csv", "a,b\n1,2\n3,4\n", &[src]).is_empty(), "small numbers are not evidence");
    }

    #[test]
    fn a_page_about_a_named_thing_must_name_it() {
        let step = "Create README.md at the workspace root with a concise project description for Brewster, a tool that tracks coffee orders.";
        assert_eq!(missing_names(step, "README.md", "git clone <repository-url>\ncd repo"), vec!["Brewster".to_string()]);
        assert!(missing_names(step, "README.md", "# Brewster\nTracks coffee orders.").is_empty());
        assert!(missing_names("write .gitignore for a Python project", ".gitignore", "__pycache__/").is_empty(), "config files are not checked");
        assert!(missing_names("write src/main.rs that prints Hello", "src/main.rs", "fn main(){}").is_empty(), "code is not checked");
        assert!(missing_names("Write site/index.html, a landing page about planet Earth", "site/index.html", "<html>earth</html>").is_empty());
        assert_eq!(missing_names("write about.html titled \"Our Story\"", "about.html", "<h1>About</h1>"), vec!["Our Story".to_string()]);
    }

    #[test]
    fn the_answer_most_samples_agree_on_wins_and_ties_go_to_the_first() {
        let a = m(json!({"path": "a.txt"}));
        let b = m(json!({"path": "b.txt"}));
        assert_eq!(majority(vec![a.clone(), b.clone(), b.clone()]), Some(b.clone()));
        assert_eq!(majority(vec![a.clone(), b]), Some(a));
        assert_eq!(majority(vec![]), None);
    }
}

#[cfg(test)]
mod content_tests {
    use super::{bind_view, collapse_repeats, degenerate, strip_fences, strip_tool_markup};

    #[test]
    fn a_file_comes_out_of_whatever_a_small_model_wraps_around_it() {
        let page = "<!doctype html>\n<html><body><h1>Earth</h1></body></html>";
        assert_eq!(strip_fences(page, "index.html"), page);
        assert_eq!(strip_fences(&format!("```html\n{page}\n```"), "index.html"), page);
        assert_eq!(strip_fences(&format!("Sure! Here is the page:\n\n```html\n{page}\n```\nLet me know if you want changes."), "index.html"), page);
        assert_eq!(strip_fences(&format!("Here is the page you asked for:\n{page}"), "index.html"), page);
        assert_eq!(strip_fences("```\nport = 1\n```", "index.html"), "port = 1");
        assert_eq!(strip_fences("plain text file", "index.html"), "plain text file");
        // a README's own code samples are content, not a wrapper
        let readme = "# Brewster\n\nTracks coffee orders.\n\n## Usage\n\n```bash\ngit clone https://example.com/brewster.git\ncd brewster\n```\n\nThen run it.";
        assert_eq!(strip_fences(readme, "index.html"), readme);
        let short = "# Brewster\nTracks orders.\n```bash\npip install brewster\n```";
        assert_eq!(strip_fences(short, "index.html"), short, "a heading is content, never a preamble");
        // a markdown file sent inside a fence keeps its own inner fences
        assert_eq!(strip_fences(&format!("```markdown\n{readme}\n```"), "index.html"), readme);
        assert_eq!(strip_fences(&format!("Here is README.md:\n```markdown\n{readme}\n```"), "index.html"), readme);
    }

    #[test]
    fn a_probe_is_told_from_a_command_that_changes_something() {
        use super::probe_like;
        for c in [
            "command -v node npm corepack nvm; npm --version",
            "ls -la site",
            "cat package.json | jq .dependencies",
            "node -v && python3 --version 2>&1",
            "test -d node_modules || echo missing",
            "ss -ltnp | grep 8000",
        ] {
            assert!(probe_like(c), "{c}");
        }
        for c in [
            "npm install",
            "npm run build",
            "rm -rf node_modules",
            "echo x > a.txt",
            "ls; npm test",
            "find . -name '*.tmp' -delete",
            "python3 app.py",
            "cat $(which x)",
            "pytest",
        ] {
            assert!(!probe_like(c), "{c}");
        }
    }

    #[test]
    fn a_file_step_takes_its_own_path_not_the_requests() {
        use dfae_core::Entity;
        let e = |t: &str| Entity { label: "file path".into(), text: t.into(), start: None, end: None, score: 1.0, source: "rules".into() };
        let got = super::step_paths_only(vec![e("Next.js"), e("lab/src/app/page.tsx")], "Write the landing page to lab/src/app/page.tsx");
        assert_eq!(got.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(), ["lab/src/app/page.tsx"]);
        // a step that names no file keeps what the request said
        let got = super::step_paths_only(vec![e("notes.txt")], "write hello into it");
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn a_layout_keeps_the_code_before_its_html() {
        // task 8d665de7: `layout.jsx` lost everything before `<html` and the build failed with "Expression expected"
        let layout = "import './globals.css'\n\nexport const metadata = { title: 'Crypto' }\n\nexport default function RootLayout({ children }) {\n  return (\n    <html lang=\"en\">\n      <body>{children}</body>\n    </html>\n  )\n}";
        assert_eq!(strip_fences(layout, "site/app/layout.jsx"), layout);
        assert_eq!(strip_fences(layout, "site/app/layout.tsx"), layout);
        // even in an .html file, code before the document is not a preamble
        let odd = "<?php $t = 'x'; ?>\n<html><body></body></html>";
        assert_eq!(strip_fences(odd, "index.html"), odd);
        assert_eq!(strip_fences("Here is the page:\n<!doctype html><html></html>", "page.htm"), "<!doctype html><html></html>");
        // a fenced reply is unwrapped for any file
        assert_eq!(strip_fences(&format!("```jsx\n{layout}\n```"), "app/layout.jsx"), layout);
    }

    #[test]
    fn a_real_page_is_not_a_loop_however_much_structure_it_repeats() {
        let mut page = String::from("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<style>\n");
        for i in 0..60 {
            page.push_str(&format!(".card-{i} {{\n  margin: 0 auto;\n  padding: 1rem;\n  color: #fff;\n}}\n"));
        }
        page.push_str("</style>\n</head>\n<body>\n");
        for i in 0..40 {
            page.push_str(&format!("<div class=\"card-{i}\">\n  <h3>Card {i}</h3>\n  <p>Text of card {i}.</p>\n</div>\n"));
        }
        page.push_str("</body>\n</html>\n");
        assert!(!degenerate(&page), "a page with 400 lines of repeated structure is a page");
    }

    #[test]
    fn the_binding_model_is_not_asked_for_numbers_nobody_mentioned() {
        use dfae_core::*;
        let shell = ToolMetadata {
            name: "shell".into(),
            description: "run".into(),
            category: "system".into(),
            risk: Risk::Low,
            requires_approval: false,
            side_effects: true,
            reversible: false,
            cost_class: "low".into(),
            keywords: vec![],
            direct_patterns: vec![],
            cacheable: false,
            contract: vec![],
            params: vec![
                ParamSpec::new("command", ParamType::String, true, "command"),
                ParamSpec::new("cwd", ParamType::String, false, "directory"),
                ParamSpec::new("timeout_secs", ParamType::Integer, false, "seconds"),
                ParamSpec::new("background", ParamType::Boolean, false, "detach"),
            ],
        };
        let names = |m: &ToolMetadata| m.params.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&bind_view(&shell, "start the server in the site directory")), ["command", "cwd"]);
        assert_eq!(names(&bind_view(&shell, "serve it on port 8001")), ["command", "cwd"], "a port is not a timeout");
        assert_eq!(names(&bind_view(&shell, "run the tests with a timeout of 300 seconds")), ["command", "cwd", "timeout_secs"]);
        assert_eq!(names(&bind_view(&shell, "run it in the background")), ["command", "cwd", "background"]);
    }

    #[test]
    fn a_cd_into_the_directory_the_command_already_runs_in_is_dropped() {
        use super::strip_redundant_cd as s;
        assert_eq!(s("cd lumen && npm run build", "lumen").as_deref(), Some("npm run build"));
        assert_eq!(s("cd ./lumen/ ; npm test", "lumen").as_deref(), Some("npm test"));
        assert_eq!(s("cd \"app\" && make -j4", "./app").as_deref(), Some("make -j4"));
        assert_eq!(s("cd lumen/sub && ls", "lumen"), None, "a deeper directory is a real cd");
        assert_eq!(s("npm run build", "lumen"), None);
    }

    #[test]
    fn a_shell_step_that_names_a_directory_runs_in_it() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("proj/src")).unwrap();
        let d = |step: &str, cmd: &str| super::directory_named(step, cmd, ws.path());
        assert_eq!(d("show the Git log in proj using git log", "git log").as_deref(), Some("proj"));
        assert_eq!(d("run the tests inside the folder `proj`", "pytest").as_deref(), Some("proj"));
        assert_eq!(d("compile with cwd proj/src", "make").as_deref(), Some("proj/src"));
        assert_eq!(d("show the log in proj", "cd proj && git log"), None, "it goes there itself");
        assert_eq!(d("show the log in proj", "git -C proj log"), None);
        assert_eq!(d("run in the workspace root", "ls"), None);
        assert_eq!(d("list files in nowhere", "ls"), None, "a directory that is not there is no cwd");
        assert_eq!(
            d("Start a static HTTP server for the proj directory on 0.0.0.0 port 8000", "python3 -m http.server 8000").as_deref(),
            Some("proj"),
            "the name before the word"
        );
        assert_eq!(d("serve the workspace directory", "python3 -m http.server"), None);
    }

    #[test]
    fn a_models_own_tool_call_syntax_never_reaches_a_file_or_an_argument() {
        let page = "<html><body>x</body></html>";
        assert_eq!(strip_tool_markup(&format!("{page}\n</arg_value><arg_key>path</arg_key><arg_value>a.html</arg_value></tool_call>")), page);
        assert_eq!(strip_tool_markup("site/index.html</arg_value>"), "site/index.html");
        assert_eq!(strip_tool_markup(page), page);
    }

    #[test]
    fn a_page_with_a_starfield_is_not_cut_down() {
        let mut page = String::from("<!DOCTYPE html>\n<html>\n<body>\n<div class=\"sky\">\n");
        page.push_str(&"<div class=\"star\"></div>\n".repeat(30));
        page.push_str("</div>\n<div>\n<div>\n<div>\nx\n</div>\n</div>\n</div>\n</body>\n</html>");
        assert!(!degenerate(&page));
        // what a loop leaves is still a whole file: the closing tags far from the loop stay
        let kept = collapse_repeats(&format!("{page}\n{}", "<p>some line of text</p>\n".repeat(50)));
        assert!(kept.contains("</html>") && kept.matches("</body>").count() == 1, "{kept}");
    }

    #[test]
    fn a_loop_is_recognised_and_cut_down() {
        let looped = format!("# ignore\n*.pyc\n{}", "*.egg-info\n".repeat(200));
        assert!(degenerate(&looped));
        assert!(!degenerate("a\nb\nc"));
        let ok: String = (0..60).map(|i| format!("line {i}\n")).collect();
        assert!(!degenerate(&ok));
        let cut = collapse_repeats(&looped);
        assert_eq!(cut.matches("*.egg-info").count(), 2);
        assert!(cut.starts_with("# ignore\n*.pyc"));
    }
}

#[cfg(test)]
mod background_tests {
    use super::implies_background;

    #[test]
    fn installing_a_server_is_not_starting_one() {
        assert!(!implies_background("install the dependencies and run the tests", "pip install fastapi uvicorn pytest httpx && python3 -m pytest -q"));
        assert!(!implies_background("install", "npm install next && npm run build"));
        assert!(implies_background("serve it", "pip install uvicorn && uvicorn main:app --port 8001"));
    }

    #[test]
    fn servers_and_background_work_do_not_hold_the_step() {
        assert!(implies_background("start the server in the background on port 8000", "python3 -m http.server 8000"));
        assert!(implies_background("serve the site directory", "python3 -m http.server 8000 --bind 0.0.0.0"));
        assert!(implies_background("run the dev server", "npm run dev"));
        assert!(implies_background("run it", "uvicorn app:app --port 8001"));
        assert!(!implies_background("list the files", "ls -la"));
        assert!(!implies_background("run the tests", "cargo test"));
    }
}
