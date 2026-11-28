//! Plan construction, parsing and validation. A plan is a *proposal*: it is
//! schema-validated, restricted to the tools selected for the task, and
//! budget-checked before anything executes.

use dfae_core::*;
use dfae_tools::{DirectCall, ToolRegistry};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

static TEMPLATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{\s*([A-Za-z][A-Za-z0-9_]*)\s*\}\}").unwrap());

/// A name the system resolves in `{{…}}`: a step id (a letter, digits, maybe `_digits`) or a value kept from the conversation.
pub fn is_reference(name: &str) -> bool {
    static STEP_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z]\d+(?:_\d+)?$").unwrap());
    STEP_ID.is_match(name) || crate::session::ARTIFACT_NAMES.contains(&name)
}

/// Step ids referenced from `{{id}}` templates anywhere in `v`.
pub fn template_refs(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                for c in TEMPLATE.captures_iter(s) {
                    // `{{s1}}`, `{{r2_1}}`, `{{prev_code}}` are references; `{{ title }}` of a Jinja template or `{{name}}` of a Vue one is code
                    if is_reference(&c[1]) {
                        out.push(c[1].to_string());
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(m) => m.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}

static ANY_BRACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{([^{}]*)\}\}").unwrap());

/// `{{…}}` in string values that is not a reference the system can resolve (`{{s1}}`, `{{prev_code}}`): a small model's
/// invented placeholder such as `{{ENT.location}}`, which would otherwise be written literally into a file.
pub fn malformed_placeholders(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                for c in ANY_BRACES.captures_iter(s) {
                    // an invented variable (`{{ENT.location}}`, `{{}}`), not the template syntax of the file being written: a JSX style
                    // object (`{{ width: v }}`), a Jinja or Vue variable (`{{ title }}`) is code and stays as it is
                    let inner = c[1].trim();
                    let dotted = inner.contains('.')
                        && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
                        && !inner.starts_with('.')
                        && !inner.ends_with('.');
                    if inner.is_empty() || dotted {
                        out.push(c[0].to_string());
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(m) => m.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}

/// Substitute `{{id}}` templates using `lookup`.
pub fn substitute(v: &Value, lookup: &dyn Fn(&str) -> Option<String>) -> Value {
    match v {
        // what is not a reference (or has no value) stays as written: `{{ title }}` in a template file is the file's own syntax
        Value::String(s) => Value::String(
            TEMPLATE.replace_all(s, |c: &regex::Captures| if is_reference(&c[1]) { lookup(&c[1]).unwrap_or_default() } else { c[0].to_string() }).into_owned(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute(x, lookup)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), substitute(x, lookup))).collect()),
        other => other.clone(),
    }
}

/// Plan from deterministic bindings (Direct mode).
pub fn plan_from_calls(goal: &str, calls: &[DirectCall]) -> Plan {
    let mut steps: Vec<Step> = Vec::new();
    for (i, c) in calls.iter().enumerate() {
        let mut s = Step::tool(&format!("s{}", i + 1), &c.tool, &c.clause, c.args.clone());
        s.checks = vec![Check::ExitOk];
        if c.after_prev && i > 0 {
            s.depends_on = vec![format!("s{i}")];
        }
        steps.push(s);
    }
    Plan { goal: goal.into(), steps, source: PlanSource::Direct, revision: 0, estimate: None, report: None }
}

/// Tools a planner needs next to `tool` to use it properly.
pub fn companions(tool: &str) -> &'static [&'static str] {
    match tool {
        "fs_edit" => &["fs_read", "fs_search", "fs_glob"],
        "fs_write" => &["fs_read"],
        "fs_delete" | "fs_move" | "fs_copy" => &["fs_list", "fs_glob"],
        "shell" => &["shell_output", "shell_kill"],
        "shell_output" | "shell_kill" => &["shell"],
        "fs_search" => &["fs_read"],
        "fs_glob" => &["fs_read"],
        _ => &[],
    }
}

/// A conversational reply: one reasoning step, no planning call. `gap` marks a request that
/// needs a capability none of the tools has, so the reply says so honestly.
pub fn chat_plan(goal: &str, gap: bool) -> Plan {
    let desc = if gap { "reply; no tool fits this request" } else { "reply" };
    Plan { goal: goal.into(), steps: vec![Step::reasoning("s1", desc)], source: PlanSource::Chat, revision: 0, estimate: None, report: None }
}

/// Parse a model-produced plan. `prefix` is prepended to every new step id
/// (replans); dependencies on ids outside the new set are kept verbatim.
pub fn parse_plan(v: &Value, goal: &str, source: PlanSource, prefix: &str, registry: &ToolRegistry) -> Result<Vec<Step>, String> {
    let arr = v.get("steps").and_then(|s| s.as_array()).ok_or("missing 'steps' array")?;
    // the replan prompt asks for ids that start with the prefix, so a model that obeys must not get it twice
    let strip = |id: &str| -> String { if prefix.is_empty() { id.to_string() } else { id.strip_prefix(prefix).unwrap_or(id).to_string() } };
    let raw_ids: Vec<String> =
        arr.iter().enumerate().map(|(i, s)| s.get("id").and_then(|x| x.as_str()).map(&strip).unwrap_or_else(|| format!("s{}", i + 1))).collect();
    // A re-plan's steps are numbered in order (`r1_1`, `r1_2`…) whatever ids the model wrote, so a model that repeats an
    // id or mixes `s2` with `r1_s2` can never produce duplicates. References resolve to the first step of that name.
    let new_ids: Vec<String> = raw_ids.iter().enumerate().map(|(i, raw)| if prefix.is_empty() { raw.clone() } else { format!("{prefix}{}", i + 1) }).collect();
    let mut by_raw: HashMap<&str, &String> = HashMap::new();
    for (raw, new) in raw_ids.iter().zip(&new_ids) {
        by_raw.entry(raw.as_str()).or_insert(new);
    }
    let rename = |id: &str| -> String {
        let bare = strip(id);
        by_raw.get(bare.as_str()).map(|n| (*n).clone()).unwrap_or_else(|| id.to_string())
    };
    let mut steps = Vec::new();
    for (i, s) in arr.iter().enumerate() {
        let id = new_ids[i].clone();
        let tool = s.get("tool").and_then(|t| t.as_str()).map(str::trim).filter(|t| !t.is_empty() && *t != "null" && *t != "none");
        let desc = s.get("do").or_else(|| s.get("description")).or_else(|| s.get("action")).and_then(|d| d.as_str()).unwrap_or("").to_string();
        let args = s.get("args").cloned().unwrap_or_else(|| json!({}));
        let args = if args.is_null() { json!({}) } else { args };
        let agent = s.get("agent").filter(|a| !a.is_null()).cloned();
        let mut step = match (tool, agent) {
            (_, Some(a)) => {
                let mut st = Step::reasoning(&id, if desc.is_empty() { "do the delegated part" } else { &desc });
                st.kind = StepKind::Agent;
                st.args = json!({"agent": a});
                st
            }
            (Some(t), None) => {
                let mut st = Step::tool(&id, t, if desc.is_empty() { t } else { &desc }, args);
                if let Some(m) = registry.meta(t) {
                    st.approval_required = m.requires_approval;
                }
                st
            }
            (None, None) => Step::reasoning(&id, if desc.is_empty() { "reason about the inputs" } else { &desc }),
        };
        let mut deps: Vec<String> = s
            .get("after")
            .or_else(|| s.get("depends_on"))
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).map(&rename).collect())
            .unwrap_or_default();
        // template references imply dependencies
        for r in template_refs(&step.args).into_iter().filter(|r| !crate::session::ARTIFACT_NAMES.contains(&r.as_str())) {
            let r = rename(&r);
            if !deps.contains(&r) {
                deps.push(r);
            }
        }
        // args may reference ids relative to the new set: rewrite them too
        if !prefix.is_empty() {
            step.args = substitute_ids(&step.args, &rename);
        }
        deps.retain(|d| d != &id);
        step.depends_on = deps;
        if let Some(cs) = s.get("check").or_else(|| s.get("checks")).and_then(|c| c.as_array()) {
            step.checks = cs.iter().filter_map(|c| c.as_str()).filter_map(Check::parse_compact).collect();
        }
        if s.get("approval").and_then(|a| a.as_bool()).unwrap_or(false) {
            step.approval_required = true;
        }
        steps.push(step);
    }
    let _ = (goal, source);
    Ok(steps)
}

/// Parse a *brief* plan (intents, no arguments): every step is marked `brief`, so the local system turns it into
/// an action just before it runs. Arguments the planner did give are kept as pre-bound hints.
pub fn parse_brief_plan(v: &Value, goal: &str, source: PlanSource, prefix: &str, registry: &ToolRegistry) -> Result<Vec<Step>, String> {
    let mut steps = parse_plan(v, goal, source, prefix, registry)?;
    let arr = v.get("steps").and_then(|s| s.as_array()).ok_or("missing 'steps' array")?;
    for (s, raw) in steps.iter_mut().zip(arr) {
        // an agent step is the agent's to plan: never bound to a tool here
        s.brief = s.kind != StepKind::Agent;
        s.expect = raw.get("expect").or_else(|| raw.get("success")).and_then(|e| e.as_str()).map(|e| e.trim().to_string()).filter(|e| !e.is_empty());
        s.planner = raw.get("planner").and_then(|b| b.as_bool()).unwrap_or(false);
    }
    Ok(steps)
}

/// The planner's pre-written final reply, if it is usable: every `{{id}}` in it names a step of the plan.
pub fn plan_report(v: &Value, steps: &[Step]) -> Option<String> {
    let r = v.get("report").and_then(|r| r.as_str()).map(str::trim).filter(|r| !r.is_empty())?;
    let ids: HashSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
    // ids in the report follow the same renumbering as the steps only for a first plan; a re-plan sets its own
    TEMPLATE.captures_iter(r).all(|c| ids.contains(&c[1])).then(|| r.to_string())
}

/// Apply a re-planning patch to the steps of a plan. Finished steps are never touched; an edited step runs again from a clean
/// state (its arguments are chosen anew by the worker); a failed step that is neither edited nor dropped is an issue, because the
/// plan could not finish. `Err` lists what to tell the planner.
pub fn apply_patch(current: &[Step], patch: &crate::plandoc::PatchDoc, prefix: &str, registry: &ToolRegistry) -> Result<Vec<Step>, Vec<String>> {
    let mut issues: Vec<String> = Vec::new();
    let mut steps: Vec<Step> = current.to_vec();
    let done = |s: &Step| s.status == StepStatus::Succeeded;
    // what a patch puts in a dropped step's place: the tools of the steps it edits or adds
    let provided: HashSet<&str> = patch.edit.iter().chain(patch.add.iter()).filter_map(|s| s.tool.as_deref()).collect();
    for id in &patch.drop {
        match steps.iter().position(|s| &s.id == id) {
            Some(i) if done(&steps[i]) => issues.push(format!("{id} is finished and cannot be dropped")),
            // a step that has not failed is work the request still needs (the build, the server): it goes only when something does it instead
            Some(i) if steps[i].status != StepStatus::Failed && steps[i].tool.as_deref().is_some_and(|t| !provided.contains(t)) => {
                issues.push(format!(
                    "{id} ({}) is still needed: keep it, or replace it with a step that does the same",
                    tokens::truncate_tokens(&steps[i].description, 14)
                ));
            }
            Some(i) => {
                steps.remove(i);
            }
            None => {}
        }
    }
    // new steps get ids `prefix1`, `prefix2`… whatever the planner wrote; edits may refer to them by what it wrote
    let renumber: HashMap<String, String> = patch.add.iter().enumerate().map(|(i, s)| (s.id.clone(), format!("{prefix}{}", i + 1))).collect();
    let fix_dep = |d: &String| renumber.get(d).cloned().unwrap_or_else(|| d.clone());
    for e in &patch.edit {
        let Some(i) = steps.iter().position(|s| s.id == e.id) else { continue };
        if done(&steps[i]) {
            issues.push(format!("{} is finished: add a new step instead of editing it", e.id));
            continue;
        }
        let mut ns = match (&e.tool, &e.agent) {
            (_, Some(a)) => {
                let mut st = Step::reasoning(&e.id, &e.intent);
                st.kind = StepKind::Agent;
                st.args = json!({"agent": a});
                st
            }
            (Some(t), None) => Step::tool(&e.id, t, &e.intent, json!({})),
            (None, None) => Step::reasoning(&e.id, &e.intent),
        };
        if let Some(m) = e.tool.as_deref().and_then(|t| registry.meta(t)) {
            ns.approval_required = m.requires_approval;
        }
        ns.brief = ns.kind != StepKind::Agent;
        ns.expect = e.expect.clone();
        ns.planner = e.planner;
        ns.depends_on = e.after.iter().map(fix_dep).filter(|d| *d != e.id).collect();
        steps[i] = ns;
    }
    if !patch.add.is_empty() {
        let doc = json!({"steps": patch.add.iter().map(|s| s.to_value()).collect::<Vec<_>>()});
        match parse_brief_plan(&doc, "", PlanSource::Replan, prefix, registry) {
            Ok(new) => steps.extend(new),
            Err(e) => issues.push(e),
        }
    }
    // nothing may wait for a step that is gone
    let gone: HashSet<&String> = patch.drop.iter().collect();
    for s in &mut steps {
        s.depends_on.retain(|d| !gone.contains(d));
        // what was waiting on the old version of an edited step, or was cancelled with the run, runs again
        if matches!(s.status, StepStatus::Cancelled) {
            s.status = StepStatus::Pending;
        }
    }
    // A patch that adds steps and says nothing of the failed one has replaced it: the failed step is not worth a second round
    // with the planner (which tends to answer with a patch that has lost its additions).
    if !patch.add.is_empty() {
        // (only when something of the same kind is added: a failed build is not "replaced" by a step that reads a file)
        let failed: HashSet<String> =
            steps.iter().filter(|s| s.status == StepStatus::Failed && s.tool.as_deref().is_none_or(|t| provided.contains(t))).map(|s| s.id.clone()).collect();
        steps.retain(|s| !failed.contains(&s.id));
        for s in &mut steps {
            s.depends_on.retain(|d| !failed.contains(d));
        }
    }
    // A patch that edits a waiting step to run after the new ones ("run the tests after the fix") and has the new ones wait for that
    // same step closes a cycle, and the task would fail on it. The edit is the intent: a new step drops a wait on a step that waits for it.
    let new_ids: HashSet<String> = renumber.values().cloned().collect();
    let waits_on = |steps: &[Step], from: &str, target: &str| -> bool {
        let mut stack = vec![from.to_string()];
        let mut seen = HashSet::new();
        while let Some(id) = stack.pop() {
            if id == target {
                return true;
            }
            if seen.insert(id.clone())
                && let Some(s) = steps.iter().find(|s| s.id == id)
            {
                stack.extend(s.depends_on.iter().cloned());
            }
        }
        false
    };
    for i in 0..steps.len() {
        if !new_ids.contains(&steps[i].id) {
            continue;
        }
        let me = steps[i].id.clone();
        let back: Vec<String> = steps[i].depends_on.iter().filter(|d| !new_ids.contains(*d) && waits_on(&steps, d, &me)).cloned().collect();
        steps[i].depends_on.retain(|d| !back.contains(d));
    }
    for s in &steps {
        if s.status == StepStatus::Failed {
            issues.push(format!("{} failed ({}) and is neither edited nor dropped", s.id, tokens::truncate_tokens(s.error.as_deref().unwrap_or("error"), 20)));
        }
    }
    if issues.is_empty() { Ok(steps) } else { Err(issues) }
}

static EXPECT_EXISTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^(?:the |a )?(?:(?:file|directory|dir|folder) )?[`"']?([\w./~\-]*[\w/])[`"']?(?: (?:file|directory|dir|folder))? (?:now |newly )?(?:exists?|is created|was created|is written|is present)$"#).unwrap()
});
static EXPECT_CONTAINS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^(?:the |a )?(?:(?:file|directory) )?[`"']?([\w./~\-]*[\w/])[`"']? (?:file )?(?:now |then )?contains? (?:the (?:text|line|string|word) )?(?:`([^`]+)`|"([^"]+)"|'([^']+)'|(.+))$"#).unwrap()
});
static EXPECT_OUTPUT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^(?:the )?(?:output|result|response|listing) (?:also |now )?(?:contains?|shows?|lists?|includes?|mentions?|has) (?:the (?:text|line|word|entries?|string) )?(?:`([^`]+)`|"([^"]+)"|'([^']+)'|(.+))$"#).unwrap()
});
static EXPECT_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^(?:the (?:page|app|site|server|service|api) (?:at |on ))?<?(https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0)(?::\d+)?[^\s"`'>]*)>? (?:now |then )?(?:serves|shows|displays|contains|returns|responds(?: with)?|says|is (?:up|reachable|serving|answering)|answers)(?: (?:200|http 200|ok))?\s*(?:(?:the )?(?:text|title|heading|word|phrase|page) )?(?:`([^`]+)`|"([^"]+)"|'([^']+)')?$"#).unwrap()
});
static EXPECT_OK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:the )?(?:command|step|tool|script|build|tests?|process|server|job)?\s*(?:exits?|exited|returns?|finish(?:es|ed)?)(?: with)?(?: (?:exit )?(?:code|status))? 0$|^(?:the )?(?:command |step |tool |script |build |tests? |process |server |job )?(?:succeeds|succeeded|runs successfully|ran successfully|starts|started|starts successfully|is running|runs)$").unwrap()
});

/// Turn what a planner expects of a step into checks code can run, when it is a condition code understands
/// ("site/index.html exists", "config.toml now contains port = 9090", "the command exits 0", "the output lists X").
/// The bool says whether *every* clause of the expectation was understood: if so the checks are the whole judgement and
/// no model has to be asked; otherwise the decision model still judges what code could not.
pub fn expect_checks(expect: &str) -> (Vec<Check>, bool) {
    let mut checks = Vec::new();
    let mut all = true;
    let text = expect.trim().trim_end_matches('.');
    // clauses: split on ";" and " and " but not inside quotes (a quoted value may contain either)
    let mut clauses: Vec<String> = Vec::new();
    let (mut cur, mut quote) = (String::new(), None::<char>);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) if c == q => quote = None,
            None if matches!(c, '"' | '`') => quote = Some(c),
            _ => {}
        }
        let rest: String = chars[i..].iter().take(5).collect();
        if quote.is_none() && (c == ';' || rest.eq_ignore_ascii_case(" and ")) {
            clauses.push(std::mem::take(&mut cur));
            i += if c == ';' { 1 } else { 5 };
            continue;
        }
        cur.push(c);
        i += 1;
    }
    clauses.push(cur);
    // An unquoted phrase after "contains" ("contains the title Moon Landing") describes a thing, it does not quote the text: looking
    // for those words verbatim would send a good result back to the planner. Only a quoted value, or a single word, is a check.
    let bare_phrase = |c: &regex::Captures, group: usize| c.get(group).is_some_and(|m| m.as_str().trim().contains(char::is_whitespace));
    for clause in clauses.iter().map(|c| c.trim()).filter(|c| !c.is_empty()) {
        let pick =
            |c: &regex::Captures, from: usize| (from..c.len()).find_map(|i| c.get(i)).map(|m| m.as_str().trim().trim_matches(['"', '`', '\'']).to_string());
        if let Some(c) = EXPECT_EXISTS.captures(clause) {
            checks.push(Check::FileExists { path: c[1].to_string() });
        } else if let Some(c) = EXPECT_URL.captures(clause) {
            checks.push(Check::UrlServes { url: c[1].to_string(), value: pick(&c, 2).filter(|v| !v.is_empty()) });
        } else if let Some(c) = EXPECT_CONTAINS.captures(clause)
            && let Some(v) = pick(&c, 2).filter(|v| !v.is_empty())
            && !bare_phrase(&c, 5)
            && (c[1].contains('.') || c[1].contains('/'))
        {
            checks.push(Check::FileContains { path: c[1].to_string(), value: v });
        } else if let Some(c) = EXPECT_OUTPUT.captures(clause)
            && let Some(v) = pick(&c, 1).filter(|v| !v.is_empty())
            && !bare_phrase(&c, 4)
        {
            checks.push(Check::Contains { value: v });
        } else if EXPECT_OK.is_match(clause) {
            checks.push(Check::ExitOk);
        } else if clause.eq_ignore_ascii_case("the output is not empty") || clause.eq_ignore_ascii_case("non-empty output") {
            checks.push(Check::NonEmpty);
        } else {
            all = false;
        }
    }
    let understood = all && !checks.is_empty();
    (checks, understood)
}

/// Does every `{{id}}` in a report name a step of the plan?
pub fn report_refs_exist(report: &str, steps: &[Step]) -> bool {
    let ids: HashSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
    TEMPLATE.captures_iter(report).all(|c| ids.contains(&c[1]))
}

static PATHLIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w.\-]+(?:/[\w.\-]+)+/?|[\w\-]+\.[A-Za-z0-9]{1,6}\b").unwrap());

fn norm_path(p: &str) -> String {
    p.trim().trim_start_matches("./").trim_end_matches('/').to_string()
}

pub(crate) fn path_tokens(text: &str) -> Vec<String> {
    PATHLIKE.find_iter(text).map(|m| norm_path(m.as_str())).filter(|p| !p.is_empty() && !p.starts_with("http")).collect()
}

fn string_values(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| string_values(x, out)),
        Value::Object(m) => m.values().for_each(|x| string_values(x, out)),
        _ => {}
    }
}

fn overlaps(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

/// What a step makes (paths it writes) and what it touches (paths it names anywhere: arguments, working directory,
/// command line, or — for a step not yet implemented — its sentence).
fn paths_of(step: &Step) -> (Vec<String>, Vec<String>) {
    let mut texts = vec![step.description.clone()];
    string_values(&step.args, &mut texts);
    let mut uses: Vec<String> = texts.iter().flat_map(|t| path_tokens(t)).collect();
    // arguments that are paths by name count even when they look like a bare word ("public")
    for k in ["path", "cwd", "dir", "directory", "from", "to"] {
        if let Some(p) = step.args.get(k).and_then(|v| v.as_str()).map(norm_path).filter(|p| !p.is_empty() && !p.contains("{{")) {
            uses.push(p);
        }
    }
    let arg = |k: &str| step.args.get(k).and_then(|v| v.as_str()).map(norm_path).filter(|p| !p.is_empty());
    let writes: Vec<String> = match step.tool.as_deref() {
        Some("fs_write" | "fs_edit" | "fs_mkdir" | "fs_delete") => arg("path").into_iter().collect(),
        Some("fs_move") => arg("from").into_iter().chain(arg("to")).collect(),
        Some("fs_copy") => arg("to").into_iter().collect(),
        _ => vec![],
    };
    // a step that has not been given arguments yet makes whatever its sentence names
    let writes =
        if writes.is_empty() && step.brief && matches!(step.tool.as_deref(), Some("fs_write" | "fs_edit" | "fs_mkdir" | "fs_delete" | "fs_move" | "fs_copy")) {
            path_tokens(&step.description)
        } else {
            writes
        };
    (writes, uses)
}

/// A planner (above all a small one) forgets to say that serving a directory must wait until the directory exists.
/// Code knows which steps change things and which paths each step names, so it adds the missing "after"s:
/// * steps that change things run in plan order, one after another (a shell command can change anything);
/// * a step that names a path an earlier step writes waits for that step.
///
/// Dependencies only point backwards, and never close a cycle. Returns what was added, for the log.
pub fn infer_dependencies(steps: &mut [Step], registry: &ToolRegistry) -> Vec<String> {
    let effect: Vec<bool> =
        steps.iter().map(|s| s.kind == StepKind::Tool && s.tool.as_deref().and_then(|t| registry.meta(t)).map(|m| m.side_effects).unwrap_or(false)).collect();
    let paths: Vec<(Vec<String>, Vec<String>)> = steps.iter().map(paths_of).collect();
    let reaches = |steps: &[Step], from: usize, target: &str| -> bool {
        // does `from` (transitively) depend on the step named `target`?
        let mut stack = vec![steps[from].id.clone()];
        let mut seen = HashSet::new();
        while let Some(id) = stack.pop() {
            if id == target {
                return true;
            }
            if !seen.insert(id.clone()) {
                continue;
            }
            if let Some(s) = steps.iter().find(|s| s.id == id) {
                stack.extend(s.depends_on.iter().cloned());
            }
        }
        false
    };
    let mut notes = Vec::new();
    let mut prev_effect: Option<usize> = None;
    for i in 0..steps.len() {
        let mut wanted: Vec<(usize, &str)> = Vec::new();
        if effect[i] {
            if let Some(p) = prev_effect {
                wanted.push((p, "steps that change things run in order"));
            }
            prev_effect = Some(i);
        }
        for j in 0..i {
            if effect[j] && paths[j].0.iter().any(|w| paths[i].1.iter().any(|u| overlaps(w, u))) {
                wanted.push((j, "it uses what that step writes"));
            }
        }
        for (j, why) in wanted {
            let dep = steps[j].id.clone();
            if steps[i].depends_on.contains(&dep) || reaches(steps, j, &steps[i].id) || reaches(steps, i, &dep) {
                continue;
            }
            notes.push(format!("{} now waits for {dep} ({why})", steps[i].id));
            steps[i].depends_on.push(dep);
        }
    }
    notes
}

/// A step that reads files with a one-file tool (`fs_read`) but names several files that exist ("read stats.py and
/// test_stats.py", "rename calcTotal in src/cart.js and src/checkout.js") would be bound to one of them, and the planner would have to
/// re-plan for the rest. Code splits it into one step per file, each told which file it is about, and whatever waited for the step
/// waits for all of them. Returns what was split, for the log.
pub fn split_multi_file_steps(steps: &mut Vec<Step>, workspace: &std::path::Path) -> Vec<String> {
    let mut notes = Vec::new();
    let mut i = 0;
    while i < steps.len() {
        let s = &steps[i];
        // only reads: a step that edits one file names others as references ("fix stats.py to meet test_stats.py"), and splitting
        // it edits the reference (measured: a test file was changed). A rename across files is one fs_edit on the directory.
        let one_file_tool = s.tool.as_deref() == Some("fs_read");
        let prebound = s.args.get("path").is_some_and(|p| p.as_str().is_some_and(|p| !p.is_empty()));
        // an output another step quotes by id cannot be split without changing what that step receives
        let quoted = steps.iter().any(|o| o.description.contains(&format!("{{{{{}}}}}", s.id)) || o.args.to_string().contains(&format!("{{{{{}}}}}", s.id)));
        let mut files: Vec<String> = Vec::new();
        if s.brief && one_file_tool && !prebound && !quoted {
            for p in path_tokens(&s.description) {
                if workspace.join(&p).is_file() && !files.contains(&p) {
                    files.push(p);
                }
            }
        }
        if files.len() < 2 || files.len() > 8 {
            i += 1;
            continue;
        }
        let orig = steps.remove(i);
        let ids: Vec<String> = (1..=files.len()).map(|k| format!("{}_{k}", orig.id)).collect();
        for (k, f) in files.iter().enumerate() {
            let mut part = orig.clone();
            part.id = ids[k].clone();
            part.description = format!("{} (this step: only {f})", orig.description);
            part.args = serde_json::json!({ "path": f });
            // what was expected of the whole step is checked once the last part has run
            if k + 1 < files.len() {
                part.checks.clear();
                part.expect = None;
            }
            steps.insert(i + k, part);
        }
        for o in steps.iter_mut() {
            if let Some(at) = o.depends_on.iter().position(|d| *d == orig.id) {
                o.depends_on.remove(at);
                for id in ids.iter().rev() {
                    o.depends_on.insert(at, id.clone());
                }
            }
        }
        notes.push(format!("{} names {} files: one step per file ({})", orig.id, files.len(), ids.join(", ")));
        i += files.len();
    }
    notes
}

/// Numbers worked out over many records: what a step that computes them says.
static COMPUTES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)\b(?:count|counts|counting|total|totals|sum|sums|median|medians|average|averages|mean|percent|percentage|ratio|rank|ranked|ranking|sort|sorted|group(?:ed)? by|top \d+|how many|number of|days? (?:from|between|since|in|ago|old)|age in days|oldest|newest|most|fewest|least|statistics|growth|cagr)\b",
    )
    .unwrap()
});

/// A step that computes numbers from what an outside service or the web returned is done by a script over the step's whole saved output,
/// whatever the plan says: a model that types a count or a median from a summary of 51 records gets it wrong (seen: 25 for 26, a median
/// of 5.833 for 5.43), and the planner, told so, still wrote such steps. An `fs_write` of such a report becomes a shell step that runs the
/// script and writes the file; a reasoning step that states such numbers gets a script step before it, and words what the script printed.
/// `output_file(id)`: where a step's whole output is saved. Notes say what was changed.
pub fn compute_with_scripts(steps: &mut Vec<Step>, registry: &ToolRegistry, allowed: &[String], output_file: &dyn Fn(&str) -> String) -> Vec<String> {
    if !allowed.iter().any(|a| a == "shell") {
        return vec![];
    }
    let data: HashSet<String> = steps
        .iter()
        .filter(|s| {
            s.tool.as_deref().and_then(|t| registry.meta(t)).is_some_and(|m| matches!(m.category.as_str(), "mcp" | "web")) || s.tool.as_deref() == Some("http_get")
        })
        .map(|s| s.id.clone())
        .collect();
    if data.is_empty() {
        return vec![];
    }
    // the data steps a step depends on, directly or through others
    let sources = |steps: &[Step], i: usize| -> Vec<String> {
        let mut stack = steps[i].depends_on.clone();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            if data.contains(&id) {
                out.push(id.clone());
            }
            if let Some(s) = steps.iter().find(|s| s.id == id) {
                stack.extend(s.depends_on.iter().cloned());
            }
        }
        out.sort();
        out
    };
    let mut notes = Vec::new();
    let mut i = 0;
    while i < steps.len() {
        let s = &steps[i];
        let report = s.tool.as_deref() == Some("fs_write");
        let reasoning = s.tool.is_none() && s.kind == StepKind::Reasoning;
        let path = s.args.get("path").and_then(|p| p.as_str()).map(String::from).or_else(|| path_tokens(&s.description).into_iter().next());
        let code_target = path.as_deref().is_some_and(|p| {
            matches!(p.rsplit('.').next().unwrap_or(""), "py" | "js" | "ts" | "rs" | "go" | "java" | "rb" | "sh" | "mjs" | "tsx" | "jsx")
        });
        let src = sources(steps, i);
        if !(report || reasoning) || code_target || src.is_empty() || !COMPUTES.is_match(&s.description) || s.description.to_lowercase().contains("script") {
            i += 1;
            continue;
        }
        let files = src.iter().map(|id| format!("{id}: {}", output_file(id))).collect::<Vec<_>>().join(", ");
        let how = format!(
            "with ONE python3 script run as `python3 - <<'EOF' … EOF` that reads the whole saved outputs ({files}; JSON, or .txt when not JSON) and \
             computes every number exactly from the records (none typed in; dates parsed, the current date from the system clock), showing \
             them for reading (2 decimals at most, no fractions)"
        );
        if report {
            let target = path.clone().unwrap_or_default();
            let s = &mut steps[i];
            s.tool = Some("shell".into());
            s.kind = StepKind::Tool;
            // the script's output is the evidence that the file was written: it says so, then shows it
            s.description = format!("{} — do it {how}, writes {target} and prints `wrote {target}` followed by what it wrote", s.description.trim_end_matches('.'));
            s.args = serde_json::json!({});
            s.brief = true;
            for d in &src {
                if !s.depends_on.contains(d) {
                    s.depends_on.push(d.clone());
                }
            }
            notes.push(format!("{} computes from fetched data: a script writes {target}", s.id));
            i += 1;
        } else {
            let id = format!("{}_calc", s.id);
            let mut calc = Step::tool(&id, "shell", &format!("Compute what this needs: {} — {how}, and prints the results", s.description.trim_end_matches('.')), serde_json::json!({}));
            calc.depends_on = s.depends_on.clone();
            for d in &src {
                if !calc.depends_on.contains(d) {
                    calc.depends_on.push(d.clone());
                }
            }
            calc.brief = true;
            let s = &mut steps[i];
            s.depends_on.push(id.clone());
            s.description = format!("{} — use the numbers {id} printed, as printed", s.description.trim_end_matches('.'));
            notes.push(format!("{} states numbers from fetched data: {id} computes them with a script first", s.id));
            steps.insert(i, calc);
            i += 2;
        }
    }
    notes
}

/// Drop dependencies on steps that do not exist (a model's slip, e.g. `after: ["r1_2"]` with no such step).
/// Data still flows only through `{{id}}` templates, which are checked when the step runs.
pub fn prune_unknown_deps(steps: &mut [Step]) -> Vec<String> {
    let ids: HashSet<String> = steps.iter().map(|s| s.id.clone()).collect();
    let mut dropped = Vec::new();
    for s in steps.iter_mut() {
        s.depends_on.retain(|d| {
            let known = ids.contains(d);
            if !known {
                dropped.push(format!("{} -> {d}", s.id));
            }
            known
        });
    }
    dropped
}

/// A request that changes something (create, write, delete…) must be planned with a tool that does.
/// `allowed` is what the planner was offered; the problem names the tools it should have used.
pub fn missing_effect(steps: &[Step], registry: &ToolRegistry, allowed: &[String]) -> Option<String> {
    let effect: Vec<&String> = allowed.iter().filter(|n| registry.meta(n).map(|m| m.side_effects).unwrap_or(false)).collect();
    // a shell step that only runs the tests, a build or a look around changes nothing
    let does = |s: &Step| {
        s.kind == StepKind::Agent
            || s.tool.as_ref().is_some_and(|t| {
                effect.contains(&t)
                    && !(t == "shell" && {
                        let cmd = s.args.get("command").and_then(|c| c.as_str()).unwrap_or("");
                        crate::implement::check_only(if cmd.is_empty() { &s.description } else { cmd })
                    })
            })
    };
    if effect.is_empty() || steps.iter().any(does) {
        return None;
    }
    // a thinking step that says it makes the change is the usual slip: it writes text, never files
    let pretend = steps.iter().find(|s| s.kind == StepKind::Reasoning && s.tool.is_none() && CHANGES_FILES.is_match(&s.description) && !path_tokens(&s.description).is_empty());
    let named = pretend.map(|s| format!("step {} (\"{}\") has no tool, and a step without a tool only writes text: ", s.id, s.description.chars().take(60).collect::<String>())).unwrap_or_default();
    Some(format!(
        "the request asks to change something but no step does it; {named}add a step using {} (one fs_write or fs_edit per file, or a shell step that runs a script)",
        effect.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" or ")
    ))
}

static CHANGES_FILES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:refactor|rewrite|write|create|add|edit|modify|move|rename|split|extract|implement|fix|update|replace|generate)\b").unwrap()
});

fn substitute_ids(v: &Value, rename: &dyn Fn(&str) -> String) -> Value {
    match v {
        Value::String(s) => Value::String(TEMPLATE.replace_all(s, |c: &regex::Captures| format!("{{{{{}}}}}", rename(&c[1]))).into_owned()),
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute_ids(x, rename)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), substitute_ids(x, rename))).collect()),
        other => other.clone(),
    }
}

/// Validate a full plan. Returns every problem found (so the repair prompt can
/// list them).
pub fn validate_plan(steps: &[Step], registry: &ToolRegistry, allowed: &[String], budget: &Budget) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    if steps.len() as u32 > budget.max_steps {
        errs.push(format!("plan has {} steps; the limit is {}", steps.len(), budget.max_steps));
    }
    // `budget.max_model_calls` is what is *left*: a plan that cannot be afforded is
    // rejected now, with the numbers, so the planner can shrink it — not discovered
    // half-way through execution after the tools have already run.
    let needed = crate::economy::plan_model_calls(steps);
    if needed > budget.max_model_calls {
        errs.push(format!("the plan needs about {needed} model calls but only {} remain; use fewer reasoning steps", budget.max_model_calls));
    }
    let agent_steps = steps.iter().filter(|s| s.kind == StepKind::Agent).count() as u32;
    if agent_steps > budget.max_children {
        errs.push(format!("plan delegates to {agent_steps} agents; the limit is {}", budget.max_children));
    }
    let tool_steps = steps.iter().filter(|s| s.kind == StepKind::Tool).count() as u32;
    if tool_steps > budget.max_tool_calls {
        errs.push(format!("plan has {tool_steps} tool steps; the limit is {}", budget.max_tool_calls));
    }
    let mut ids = HashSet::new();
    for s in steps {
        if !ids.insert(s.id.as_str()) {
            errs.push(format!("duplicate step id '{}'", s.id));
        }
    }
    for s in steps {
        for d in &s.depends_on {
            if !ids.contains(d.as_str()) {
                errs.push(format!("step {} depends on unknown step '{d}'", s.id));
            }
        }
        if s.kind == StepKind::Tool {
            let name = s.tool.as_deref().unwrap_or("");
            match registry.meta(name) {
                None => errs.push(format!("step {}: unknown tool '{name}'", s.id)),
                Some(m) => {
                    if !allowed.iter().any(|a| a == name) {
                        errs.push(format!("step {}: tool '{name}' is not available for this task; use only: {}", s.id, allowed.join(", ")));
                    }
                    let bad = malformed_placeholders(&s.args);
                    if !bad.is_empty() {
                        errs.push(format!(
                            "step {} ({name}): {} is not a reference the system can fill in; write the real text, or use {{{{<step id>}}}} for an earlier step's result",
                            s.id,
                            bad.join(", ")
                        ));
                    }
                    // arguments that contain templates are validated at run time; a brief step has none yet
                    let has_template = !template_refs(&s.args).is_empty();
                    if !has_template
                        && !s.brief
                        && let Err(e) = m.validate_args(&s.args)
                    {
                        errs.push(format!("step {} ({name}): {e}", s.id));
                    }
                }
            }
        }
    }
    if let Some(cycle) = find_cycle(steps) {
        errs.push(format!("dependency cycle involving {cycle}"));
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

/// Kahn's algorithm; returns an id on a cycle.
fn find_cycle(steps: &[Step]) -> Option<String> {
    let mut indeg: HashMap<&str, usize> = steps.iter().map(|s| (s.id.as_str(), 0)).collect();
    for s in steps {
        for d in &s.depends_on {
            if indeg.contains_key(d.as_str()) {
                *indeg.get_mut(s.id.as_str()).unwrap() += 1;
            }
        }
    }
    let mut queue: Vec<&str> = indeg.iter().filter(|(_, n)| **n == 0).map(|(k, _)| *k).collect();
    let mut seen = 0;
    while let Some(n) = queue.pop() {
        seen += 1;
        for s in steps {
            if s.depends_on.iter().any(|d| d == n) {
                let e = indeg.get_mut(s.id.as_str()).unwrap();
                *e -= 1;
                if *e == 0 {
                    queue.push(s.id.as_str());
                }
            }
        }
    }
    if seen == steps.len() { None } else { steps.iter().find(|s| indeg[s.id.as_str()] > 0).map(|s| s.id.clone()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dfae_memory::InMemoryStore;
    use dfae_tools::{PolicyConfig, PolicyEngine, register_native};
    use std::sync::Arc;

    fn registry() -> ToolRegistry {
        let policy = Arc::new(PolicyEngine::new(PolicyConfig::default(), std::env::temp_dir()));
        let mut r = ToolRegistry::new();
        register_native(&mut r, policy, Arc::new(InMemoryStore::new()));
        r
    }

    #[test]
    fn numbers_from_fetched_data_are_computed_by_a_script() {
        let r = registry();
        let allowed: Vec<String> = vec!["http_get".into(), "fs_write".into(), "shell".into()];
        let file = |id: &str| format!(".dfae/out/t1/{id}.json");
        let fetch = Step::tool("s1", "http_get", "download the issue list", json!({"url": "https://x.example/issues"}));
        let mut report = Step::tool("s2", "fs_write", "write reports/stats.md with the count of issues per assignee and the median days to completion", json!({}));
        report.depends_on = vec!["s1".into()];
        let mut answer = Step::reasoning("s3", "say which assignee has the most issues and how many");
        answer.depends_on = vec!["s2".into()];
        let mut plain = Step::reasoning("s4", "summarise the issue titles in one sentence");
        plain.depends_on = vec!["s1".into()];
        let mut steps = vec![fetch, report, answer, plain];
        let notes = compute_with_scripts(&mut steps, &r, &allowed, &file);
        assert_eq!(notes.len(), 2, "{notes:?}");
        let ids: Vec<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["s1", "s2", "s3_calc", "s3", "s4"]);
        assert_eq!(steps[1].tool.as_deref(), Some("shell"));
        assert!(steps[1].description.contains(".dfae/out/t1/s1.json") && steps[1].description.contains("writes reports/stats.md"), "{}", steps[1].description);
        assert!(steps[2].depends_on.contains(&"s1".to_string()) && steps[3].depends_on.contains(&"s3_calc".to_string()));
        assert!(steps[4].tool.is_none() && !steps[4].description.contains("script"), "a step that computes nothing stays as it is");
        // without the shell, nothing changes
        let mut again = vec![Step::tool("s1", "http_get", "download", json!({}))];
        assert!(compute_with_scripts(&mut again, &r, &["http_get".to_string()], &file).is_empty());
    }

    fn allowed(r: &ToolRegistry) -> Vec<String> {
        r.names()
    }

    #[test]
    fn a_one_file_step_that_names_several_files_becomes_one_step_per_file() {
        let r = registry();
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        for f in ["stats.py", "test_stats.py", "src/cart.js", "src/checkout.js"] {
            std::fs::write(ws.path().join(f), "x").unwrap();
        }
        let v = json!({"steps": [
            {"id": "s1", "tool": "fs_read", "do": "read `stats.py` and `test_stats.py`", "after": [], "expect": null, "planner": false},
            {"id": "s2", "tool": "fs_edit", "do": "rename calcTotal to computeTotal in src/cart.js and src/checkout.js", "after": ["s1"], "expect": "src/checkout.js contains computeTotal", "planner": false},
            {"id": "s3", "tool": "shell", "do": "run `node test.js`", "after": ["s2"], "expect": null, "planner": false},
            {"id": "s4", "tool": "fs_write", "do": "write wordcount.py that counts the words of sample.txt", "after": [], "expect": null, "planner": false}
        ]});
        let mut steps = parse_brief_plan(&v, "g", PlanSource::Planner, "", &r).unwrap();
        let notes = split_multi_file_steps(&mut steps, ws.path());
        assert_eq!(notes.len(), 1, "{notes:?}");
        let ids: Vec<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["s1_1", "s1_2", "s2", "s3", "s4"]);
        assert_eq!(steps[0].args["path"], "stats.py");
        assert_eq!(steps[1].args["path"], "test_stats.py");
        assert_eq!(steps[2].depends_on, vec!["s1_1", "s1_2"], "what waited for the step waits for every part");
        assert_eq!(steps[2].id, "s2", "an edit names files it only refers to: never split (it would edit the reference)");
        assert_eq!(steps[4].id, "s4", "a write names a file it reads, not two files to write: never split");
    }

    #[test]
    fn parses_and_validates_a_good_plan() {
        let r = registry();
        let v = json!({"steps": [
            {"id": "s1", "tool": "fs_read", "do": "read", "args": {"path": "a.txt"}, "check": ["nonempty"]},
            {"id": "s2", "tool": null, "do": "summarise", "after": ["s1"]},
            {"id": "s3", "tool": "calc", "args": {"expression": "{{s1}}"}}
        ]});
        let steps = parse_plan(&v, "g", PlanSource::Worker, "", &r).unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[1].kind, StepKind::Reasoning);
        assert_eq!(steps[2].depends_on, vec!["s1"], "template reference implies a dependency");
        assert_eq!(steps[0].checks, vec![Check::NonEmpty]);
        validate_plan(&steps, &r, &allowed(&r), &Budget::default()).unwrap();
    }

    #[test]
    fn a_patch_that_adds_steps_replaces_the_failed_one_it_does_not_mention() {
        use crate::plandoc::{PatchDoc, StepDoc};
        let r = registry();
        let v = json!({"steps": [
            {"id": "s1", "tool": "fs_mkdir", "do": "make a dir", "args": {"path": "site"}},
            {"id": "s2", "tool": "shell", "do": "serve it", "args": {"command": "true"}, "after": ["s1"]}
        ]});
        let mut steps = parse_plan(&v, "g", PlanSource::Worker, "", &r).unwrap();
        steps[0].status = StepStatus::Succeeded;
        steps[1].status = StepStatus::Failed;
        let replacement = StepDoc {
            id: "x".into(),
            tool: Some("shell".into()),
            intent: "serve it on another port".into(),
            after: vec!["s1".into()],
            expect: None,
            planner: false,
            agent: None,
            args: None,
        };
        let adds = PatchDoc { edit: vec![], add: vec![replacement.clone()], drop: vec![] };
        let merged = apply_patch(&steps, &adds, "r1_", &r).expect("the addition replaces the failed step");
        assert_eq!(merged.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["s1", "r1_1"]);
        // with nothing added, a failed step that nobody handles is still a problem to hand back to the planner
        let nothing = PatchDoc { edit: vec![], add: vec![], drop: vec![] };
        assert!(apply_patch(&steps, &nothing, "r1_", &r).unwrap_err()[0].contains("neither edited nor dropped"));
    }

    #[test]
    fn a_patch_that_would_close_a_cycle_keeps_the_edit_and_drops_the_back_edge() {
        use crate::plandoc::{PatchDoc, StepDoc};
        let r = registry();
        let v = json!({"steps": [
            {"id": "s1", "tool": "fs_edit", "do": "rename", "args": {"path": "src", "old_string": "a", "new_string": "b"}},
            {"id": "s3", "tool": "shell", "do": "run the tests", "args": {"command": "true"}, "after": ["s1"]}
        ]});
        let mut steps = parse_plan(&v, "g", PlanSource::Worker, "", &r).unwrap();
        steps[0].status = StepStatus::Failed;
        steps[1].status = StepStatus::Cancelled;
        let fix = StepDoc {
            id: "x".into(),
            tool: Some("fs_edit".into()),
            intent: "rename in src/cart.js".into(),
            after: vec!["s3".into()],
            expect: None,
            planner: false,
            agent: None,
            args: None,
        };
        let tests = StepDoc {
            id: "s3".into(),
            tool: Some("shell".into()),
            intent: "run the tests".into(),
            after: vec!["x".into()],
            expect: None,
            planner: false,
            agent: None,
            args: None,
        };
        let patch = PatchDoc { edit: vec![tests], add: vec![fix], drop: vec!["s1".into()] };
        let merged = apply_patch(&steps, &patch, "r1_", &r).expect("no cycle is left");
        let s3 = merged.iter().find(|s| s.id == "s3").unwrap();
        let new = merged.iter().find(|s| s.id == "r1_1").unwrap();
        assert_eq!(s3.depends_on, vec!["r1_1"], "the tests run after the fix, as the edit says");
        assert!(new.depends_on.is_empty(), "the fix no longer waits for the tests that wait for it");
        validate_plan(&merged, &r, &allowed(&r), &Budget::default()).expect("a valid plan");
    }

    #[test]
    fn a_patch_cannot_lose_the_work_it_does_not_replace() {
        use crate::plandoc::{PatchDoc, StepDoc};
        let r = registry();
        let v = json!({"steps": [
            {"id": "s1", "tool": "fs_mkdir", "do": "make", "args": {"path": "a"}},
            {"id": "s2", "tool": "shell", "do": "build the project", "args": {"command": "true"}, "after": ["s1"]},
            {"id": "s3", "tool": "shell", "do": "serve the project", "args": {"command": "true"}, "after": ["s2"]}
        ]});
        let mut steps = parse_plan(&v, "g", PlanSource::Worker, "", &r).unwrap();
        steps[0].status = StepStatus::Succeeded;
        steps[1].status = StepStatus::Failed;
        steps[2].status = StepStatus::Cancelled;
        let read = StepDoc {
            id: "x".into(),
            tool: Some("fs_read".into()),
            intent: "read the file".into(),
            after: vec![],
            expect: None,
            planner: false,
            agent: None,
            args: None,
        };
        // the planner adds a read, forgets the failed build, and drops the server step
        let patch = PatchDoc { edit: vec![], add: vec![read], drop: vec!["s3".into()] };
        let issues = apply_patch(&steps, &patch, "r1_", &r).unwrap_err();
        assert!(issues.iter().any(|i| i.contains("s3") && i.contains("still needed")), "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("s2 failed") && i.contains("neither edited nor dropped")), "{issues:?}");
    }

    #[test]
    fn steps_that_waited_for_the_edited_step_are_kept() {
        use crate::plandoc::{PatchDoc, StepDoc};
        let r = registry();
        let v = json!({"steps": [
            {"id": "s1", "tool": "fs_mkdir", "do": "make", "args": {"path": "a"}},
            {"id": "s2", "tool": "shell", "do": "build", "args": {"command": "true"}, "after": ["s1"]},
            {"id": "s3", "tool": "shell", "do": "serve", "args": {"command": "true"}, "after": ["s2"]}
        ]});
        let mut steps = parse_plan(&v, "g", PlanSource::Worker, "", &r).unwrap();
        steps[0].status = StepStatus::Succeeded;
        steps[1].status = StepStatus::Failed;
        steps[2].status = StepStatus::Cancelled;
        let edit = StepDoc {
            id: "s2".into(),
            tool: Some("shell".into()),
            intent: "build again".into(),
            after: vec!["x".into()],
            expect: None,
            planner: false,
            agent: None,
            args: None,
        };
        let fix = StepDoc {
            id: "x".into(),
            tool: Some("fs_mkdir".into()),
            intent: "fix".into(),
            after: vec!["s1".into()],
            expect: None,
            planner: false,
            agent: None,
            args: None,
        };
        let merged = apply_patch(&steps, &PatchDoc { edit: vec![edit], add: vec![fix], drop: vec![] }, "r1_", &r).unwrap();
        let ids: Vec<&str> = merged.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["s1", "s2", "s3", "r1_1"], "the serving step is still there, waiting for the build");
        assert_eq!(merged[2].status, StepStatus::Pending);
    }

    #[test]
    fn the_template_syntax_of_the_file_being_written_is_not_ours() {
        let jsx = json!({"content": "<div style={{ width: v }}>{{ title }} {{name}} {{s1}}</div>"});
        assert!(malformed_placeholders(&jsx).is_empty(), "JSX and Jinja/Vue variables are code");
        assert_eq!(template_refs(&jsx), vec!["s1"], "only a step id or a kept value is a reference");
        let out = substitute(&jsx, &|id| Some(format!("<{id}>")));
        assert_eq!(out["content"], "<div style={{ width: v }}>{{ title }} {{name}} <s1></div>");
        assert_eq!(malformed_placeholders(&json!({"a": "{{ENT.location}}"})), vec!["{{ENT.location}}"], "an invented dotted variable still is not a value");
    }

    #[test]
    fn rejects_bad_plans() {
        let r = registry();
        let bad = |v: Value| {
            let steps = parse_plan(&v, "g", PlanSource::Worker, "", &r).unwrap();
            validate_plan(&steps, &r, &["fs_read".to_string()], &Budget::default()).unwrap_err()
        };
        assert!(bad(json!({"steps": [{"id": "s1", "tool": "rm_rf", "args": {}}]})).iter().any(|e| e.contains("unknown tool")));
        assert!(bad(json!({"steps": [{"id": "s1", "tool": "calc", "args": {"expression": "1"}}]})).iter().any(|e| e.contains("not available")));
        assert!(bad(json!({"steps": [{"id": "s1", "tool": "fs_read", "args": {}}]})).iter().any(|e| e.contains("missing required")));
        assert!(
            bad(json!({"steps": [{"id": "s1", "tool": null, "after": ["s2"]}, {"id": "s2", "tool": null, "after": ["s1"]}]}))
                .iter()
                .any(|e| e.contains("cycle"))
        );
        assert!(bad(json!({"steps": [{"id": "s1", "tool": null, "after": ["zzz"]}]})).iter().any(|e| e.contains("unknown step")));
    }

    #[test]
    fn replan_prefixes_new_ids_but_keeps_done_refs() {
        let r = registry();
        let v = json!({"steps": [
            {"id": "s1", "tool": "fs_list", "args": {"path": "."}},
            {"id": "s2", "tool": null, "after": ["s1", "s9"]}
        ]});
        let steps = parse_plan(&v, "g", PlanSource::Replan, "r1_", &r).unwrap();
        assert_eq!(steps[0].id, "r1_1");
        assert_eq!(steps[1].depends_on, vec!["r1_1", "s9"]);
    }

    #[test]
    fn a_step_that_uses_what_another_writes_waits_for_it() {
        // the container's shell: a full bash, which can change anything
        let policy = Arc::new(PolicyEngine::new(PolicyConfig::from_toml("[shell]\nmode = \"sandbox\"\n").unwrap(), std::env::temp_dir()));
        let mut r = ToolRegistry::new();
        register_native(&mut r, policy, Arc::new(InMemoryStore::new()));
        // the screenshot case: write the page, then serve its directory — the model forgot the "after"
        let v = json!({"steps": [
            {"id": "s1", "tool": "fs_write", "args": {"path": "public/earth.html", "content": "<html></html>"}},
            {"id": "s2", "tool": "shell", "args": {"command": "python3 -m http.server 8000", "cwd": "public"}},
            {"id": "s3", "tool": "fs_read", "args": {"path": "other.txt"}},
            {"id": "s4", "tool": "fs_read", "args": {"path": "./public/earth.html"}}
        ]});
        let mut steps = parse_plan(&v, "g", PlanSource::Worker, "", &r).unwrap();
        let notes = infer_dependencies(&mut steps, &r);
        let deps = |id: &str| steps.iter().find(|s| s.id == id).unwrap().depends_on.clone();
        assert_eq!(deps("s2"), vec!["s1"], "{notes:?}");
        assert!(deps("s3").is_empty(), "an unrelated read stays parallel");
        assert_eq!(deps("s4"), vec!["s1"], "a read of the written file waits for the write");
        assert!(notes.iter().any(|n| n.starts_with("s2 now waits for s1")));
        // idempotent, and never a cycle
        assert!(infer_dependencies(&mut steps, &r).is_empty());
        validate_plan(&steps, &r, &allowed(&r), &Budget::default()).unwrap();
        // changes happen one after another in plan order
        let mut two = parse_plan(&json!({"steps": [{"id": "a", "tool": "fs_write", "args": {"path": "x.txt", "content": "1"}}, {"id": "b", "tool": "fs_write", "args": {"path": "y.txt", "content": "2"}}]}), "g", PlanSource::Worker, "", &r).unwrap();
        infer_dependencies(&mut two, &r);
        assert_eq!(two[1].depends_on, vec!["a"]);
        // an intent that has no arguments yet is judged by its sentence
        let mut brief = parse_brief_plan(&json!({"steps": [{"id": "s1", "do": "write the page to public/index.html", "tool": "fs_write"}, {"id": "s2", "do": "serve the public directory", "tool": "shell"}]}), "g", PlanSource::Planner, "", &r).unwrap();
        infer_dependencies(&mut brief, &r);
        assert_eq!(brief[1].depends_on, vec!["s1"]);
        // a model's own dependency that would make a cycle is left alone
        let mut cyc = parse_plan(&json!({"steps": [{"id": "a", "tool": "fs_write", "args": {"path": "x.txt", "content": "1"}, "after": ["b"]}, {"id": "b", "tool": "fs_write", "args": {"path": "x.txt", "content": "2"}}]}), "g", PlanSource::Worker, "", &r).unwrap();
        infer_dependencies(&mut cyc, &r);
        assert!(find_cycle(&cyc).is_none());
    }

    #[test]
    fn invented_placeholders_are_rejected_not_written_into_files() {
        let r = registry();
        let steps = parse_plan(
            &json!({"steps": [{"id": "s1", "tool": "fs_write", "args": {"path": "a.html", "content": "<p>{{ENT.location}} and {{ENT.person}}</p>"}}]}),
            "g",
            PlanSource::Worker,
            "",
            &r,
        )
        .unwrap();
        let errs = validate_plan(&steps, &r, &allowed(&r), &Budget::default()).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("{{ENT.location}}") && e.contains("real text")), "{errs:?}");
        // real references are fine
        assert!(malformed_placeholders(&json!({"a": "{{s1}} and {{ prev_code }}", "b": ["no braces"]})).is_empty());
        assert_eq!(malformed_placeholders(&json!({"a": "{{}}"})), vec!["{{}}"]);
    }

    #[test]
    fn a_replan_with_repeated_or_mixed_ids_never_has_duplicates() {
        let r = registry();
        // the screenshot case: the model wrote both `r1_s2` and `s2`, twice over
        let v = json!({"steps": [
            {"id": "r1_s1", "tool": "fs_write", "args": {"path": "a.html", "content": "x"}},
            {"id": "r1_s2", "tool": "fs_list", "args": {"path": "."}, "after": ["r1_s1"]},
            {"id": "s2", "tool": null, "do": "report", "after": ["r1_s2"]},
            {"id": "r1_s2", "tool": null, "do": "again", "after": ["s2"]}
        ]});
        let steps = parse_plan(&v, "g", PlanSource::Replan, "r1_", &r).unwrap();
        let ids: Vec<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["r1_1", "r1_2", "r1_3", "r1_4"]);
        validate_plan(&steps, &r, &allowed(&r), &Budget::default()).unwrap();
        assert_eq!(steps[2].depends_on, vec!["r1_2"]);
    }

    #[test]
    fn replan_ids_that_already_carry_the_prefix_are_not_prefixed_twice() {
        let r = registry();
        let v = json!({"steps": [
            {"id": "r1_1", "tool": "fs_list", "args": {"path": "."}},
            {"id": "r1_2", "tool": null, "after": ["r1_1", "r1_9"], "args": {}}
        ]});
        let mut steps = parse_plan(&v, "g", PlanSource::Replan, "r1_", &r).unwrap();
        assert_eq!((steps[0].id.as_str(), steps[1].id.as_str()), ("r1_1", "r1_2"));
        assert_eq!(steps[1].depends_on, vec!["r1_1", "r1_9"]);
        assert_eq!(prune_unknown_deps(&mut steps), vec!["r1_2 -> r1_9"]);
        assert_eq!(steps[1].depends_on, vec!["r1_1"]);
        validate_plan(&steps, &r, &allowed(&r), &Budget::default()).unwrap();
    }

    #[test]
    fn a_changing_request_needs_a_changing_step() {
        let r = registry();
        let allowed = vec!["fs_write".to_string(), "fs_list".to_string()];
        let list = parse_plan(&json!({"steps": [{"id": "s1", "tool": "fs_list", "args": {"path": "."}}]}), "g", PlanSource::Worker, "", &r).unwrap();
        assert!(missing_effect(&list, &r, &allowed).unwrap().contains("fs_write"));
        let write =
            parse_plan(&json!({"steps": [{"id": "s1", "tool": "fs_write", "args": {"path": "a", "content": "b"}}]}), "g", PlanSource::Worker, "", &r).unwrap();
        assert!(missing_effect(&write, &r, &allowed).is_none());
        assert!(missing_effect(&list, &r, &["fs_list".to_string()]).is_none(), "nothing offered could change anything");
    }

    #[test]
    fn substitutes_templates() {
        let v = json!({"a": "x {{s1}} y", "b": ["{{s2}}"]});
        let out = substitute(&v, &|id| Some(format!("<{id}>")));
        assert_eq!(out, json!({"a": "x <s1> y", "b": ["<s2>"]}));
    }
}

#[cfg(test)]
mod expect_tests {
    use super::*;

    #[test]
    fn conditions_code_understands_become_checks() {
        let (c, all) = expect_checks("site/index.html exists");
        assert_eq!((c, all), (vec![Check::FileExists { path: "site/index.html".into() }], true));
        let (c, all) = expect_checks("the file config.toml now contains \"port = 9090\"");
        assert_eq!((c, all), (vec![Check::FileContains { path: "config.toml".into(), value: "port = 9090".into() }], true));
        let (c, all) = expect_checks("the command exits 0");
        assert_eq!((c, all), (vec![Check::ExitOk], true));
        let (c, all) = expect_checks("the output lists `index.html`");
        assert_eq!((c, all), (vec![Check::Contains { value: "index.html".into() }], true));
        let (c, all) = expect_checks("backup/config.toml exists and the command exits 0");
        assert_eq!(c.len(), 2);
        assert!(all);
    }

    #[test]
    fn a_served_address_becomes_a_check_that_asks_it() {
        let (c, all) = expect_checks("http://localhost:8001 serves \"Acme Analytics\"");
        assert_eq!((c, all), (vec![Check::UrlServes { url: "http://localhost:8001".into(), value: Some("Acme Analytics".into()) }], true));
        let (c, all) = expect_checks("the page at http://localhost:8002/docs responds with `Welcome`");
        assert_eq!((c, all), (vec![Check::UrlServes { url: "http://localhost:8002/docs".into(), value: Some("Welcome".into()) }], true));
        let (c, all) = expect_checks("http://127.0.0.1:8000 is up");
        assert_eq!((c, all), (vec![Check::UrlServes { url: "http://127.0.0.1:8000".into(), value: None }], true));
        // an address that is not this machine's is not asked
        let (c, all) = expect_checks("https://example.com serves \"Example\"");
        assert!(c.is_empty() && !all);
    }

    #[test]
    fn what_code_cannot_read_is_left_to_the_decision_model() {
        let (c, all) = expect_checks("shows the server port");
        assert!(c.is_empty() && !all);
        let (c, all) = expect_checks("site/index.html exists and the page looks professional");
        assert_eq!(c.len(), 1);
        assert!(!all, "one clause was not understood, so the model still judges");
    }

    #[test]
    fn a_described_value_is_not_a_quotation() {
        let (c, all) = expect_checks("site/index.html contains the title Moon Landing");
        assert!(c.is_empty() && !all, "{c:?}: the decision model judges what code cannot read");
        let (c, all) = expect_checks("config.toml contains port=9090");
        assert_eq!((c, all), (vec![Check::FileContains { path: "config.toml".into(), value: "port=9090".into() }], true));
    }

    #[test]
    fn a_quoted_value_may_contain_and() {
        let (c, all) = expect_checks("notes.txt contains \"salt and pepper\"");
        assert_eq!((c, all), (vec![Check::FileContains { path: "notes.txt".into(), value: "salt and pepper".into() }], true));
    }
}
