//! Pages of an outside service's lists, followed by code rather than planned as steps.
//!
//! A service returns a list a page at a time (`{"issues": [...], "cursor": "…", "hasNextPage": true}`). A planner that writes "if there is
//! another page, fetch the remaining pages with the returned cursor" as a step gets a step that runs whatever the first page said (seen:
//! `list_issues({})` after a complete page, re-listing the first 50) and that can fetch one page at most, never "until there are no more".
//! So: a call whose step wants the whole list follows the cursor itself, up to a bound, and returns one merged result; a planned step that
//! only continues a listing is given the cursor the earlier call returned, or skipped when that call was the last page.

use dfae_core::ToolMetadata;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// Pages one call follows at most, besides its first.
pub const MAX_MORE_PAGES: usize = 9;
/// Characters a merged result may reach before no further page is fetched.
pub const MAX_CHARS: usize = 400_000;

const CURSOR_PARAMS: &[&str] = &[
    "cursor", "after", "next_cursor", "nextcursor", "page_token", "pagetoken", "next_page_token", "nextpagetoken", "starting_after",
    "continuation", "continuation_token", "continuationtoken",
];

/// The parameter a tool takes the next page's cursor in, if it pages that way.
pub fn cursor_param(meta: &ToolMetadata) -> Option<String> {
    meta.params.iter().find(|p| !p.required && CURSOR_PARAMS.contains(&p.name.to_lowercase().as_str())).map(|p| p.name.clone())
}

/// The cursor of the next page, when the result says there is one: a "more" flag that is true (`hasNextPage`, `has_more`, in the result
/// or its `pageInfo`) with a cursor, or a cursor whose very name says it is the next page's (`nextCursor`, `next_page_token`).
pub fn next_cursor(output: &str) -> Option<String> {
    let v: Value = serde_json::from_str(output.trim()).ok()?;
    let m = v.as_object()?;
    let flag = |m: &Map<String, Value>| {
        ["hasNextPage", "has_next_page", "hasMore", "has_more", "more", "moreResults"].iter().find_map(|k| m.get(*k).and_then(|b| b.as_bool()))
    };
    let info = m.get("pageInfo").or(m.get("page_info")).and_then(|p| p.as_object());
    let more = flag(m).or_else(|| info.and_then(flag));
    if more == Some(false) {
        return None;
    }
    const NEXT: &[&str] = &["nextCursor", "next_cursor", "nextPageToken", "next_page_token"];
    const ANY: &[&str] = &["nextCursor", "next_cursor", "nextPageToken", "next_page_token", "cursor", "endCursor", "end_cursor", "continuation", "continuationToken"];
    let find = |m: &Map<String, Value>, keys: &[&str]| keys.iter().find_map(|k| m.get(*k).and_then(|c| c.as_str()).filter(|c| !c.is_empty()).map(String::from));
    if more == Some(true) {
        return find(m, ANY).or_else(|| info.and_then(|i| find(i, ANY)));
    }
    find(m, NEXT).or_else(|| info.and_then(|i| find(i, NEXT)))
}

/// Pages as one result: their lists concatenated, the other fields (cursor, `hasNextPage`) the last page's. `None` when a page is not a
/// JSON object.
pub fn merge(pages: &[String]) -> Option<String> {
    let mut out: Map<String, Value> = serde_json::from_str::<Value>(pages.first()?.trim()).ok()?.as_object()?.clone();
    for p in &pages[1..] {
        let Value::Object(m) = serde_json::from_str::<Value>(p.trim()).ok()? else { return None };
        for (k, v) in m {
            match (out.get_mut(&k), v) {
                (Some(Value::Array(a)), Value::Array(b)) => a.extend(b),
                (_, v) => {
                    out.insert(k, v);
                }
            }
        }
    }
    // the next page's cursor of the last page fetched: absent when that was the last
    if next_cursor(pages.last()?).is_none() {
        for k in ["cursor", "nextCursor", "next_cursor", "nextPageToken", "next_page_token"] {
            out.remove(k);
        }
    }
    Some(Value::Object(out).to_string())
}

/// The step (or the request) wants the whole list, not its first page: every record, a count, a statistic, a report over them.
pub fn wants_all(text: &str) -> bool {
    static ALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:all|every|each|entire|whole|complete|total|count|counts|how many|median|average|mean|statistics?|stats|analy[sz]e|analysis|remaining pages|until (?:there are )?no more)\b").unwrap()
    });
    ALL.is_match(text)
}

/// A step that only continues a listing begun by an earlier step ("retrieve the next page", "fetch the remaining pages using the returned
/// cursor").
pub fn continues(text: &str) -> bool {
    static NEXT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:next page|remaining pages?|more pages|another page|further pages?|subsequent pages?|following pages?|returned cursor|next cursor|hasnextpage)\b").unwrap()
    });
    NEXT.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dfae_core::{ParamSpec, ParamType};
    use serde_json::json;

    #[test]
    fn the_next_page_is_read_from_what_the_service_says() {
        assert_eq!(next_cursor(r#"{"issues":[{"id":"A"}],"cursor":"c1","hasNextPage":true}"#).as_deref(), Some("c1"));
        assert_eq!(next_cursor(r#"{"issues":[],"cursor":"c1","hasNextPage":false}"#), None, "the last page");
        assert_eq!(next_cursor(r#"{"data":[],"pageInfo":{"hasNextPage":true,"endCursor":"e9"}}"#).as_deref(), Some("e9"));
        assert_eq!(next_cursor(r#"{"results":[],"next_cursor":"n2"}"#).as_deref(), Some("n2"));
        assert_eq!(next_cursor(r#"{"results":[],"cursor":"c"}"#), None, "a bare cursor with no flag may be this page's own");
        assert_eq!(next_cursor("not json"), None);
    }

    #[test]
    fn pages_merge_into_one_list() {
        let a = r#"{"issues":[{"id":"A"}],"cursor":"c1","hasNextPage":true}"#.to_string();
        let b = r#"{"issues":[{"id":"B"},{"id":"C"}],"hasNextPage":false}"#.to_string();
        let m: Value = serde_json::from_str(&merge(&[a, b]).unwrap()).unwrap();
        assert_eq!(m["issues"].as_array().unwrap().len(), 3);
        assert_eq!(m["hasNextPage"], json!(false));
        assert!(m.get("cursor").is_none(), "no cursor is left pointing past the end");
    }

    #[test]
    fn what_a_step_wants_is_read_from_its_words() {
        assert!(wants_all("count issues by assignee and status"));
        assert!(wants_all("List all issues in the workspace"));
        assert!(!wants_all("list the issues assigned to me that are in review"));
        assert!(continues("If the results indicate another page, retrieve each remaining page using its returned cursor"));
        assert!(!continues("List issues of the Decillion team"));
        let meta = |names: &[&str]| dfae_core::ToolMetadata {
            name: "mcp__x__list".into(),
            description: String::new(),
            category: "mcp".into(),
            risk: dfae_core::Risk::Low,
            requires_approval: false,
            side_effects: false,
            reversible: true,
            cost_class: "medium".into(),
            params: names.iter().map(|n| ParamSpec::new(n, ParamType::String, false, "")).collect(),
            keywords: vec![],
            direct_patterns: vec![],
            cacheable: true,
            contract: vec![],
        };
        assert_eq!(cursor_param(&meta(&["limit", "cursor"])).as_deref(), Some("cursor"));
        assert_eq!(cursor_param(&meta(&["limit", "query"])), None);
    }
}
