//! Read-only candidate assessment. Issue text is data, never authorization.
use super::{contains_secret, get, project};
use crate::EXIT_DEVICE;
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) async fn read(repo: &str, number: u64) -> Result<Value, (i32, &'static str)> {
    let root = get(repo, number, "", ".").await?;
    let mut result = project(&root, repo, number).map_err(|e| (EXIT_DEVICE, e))?;
    let mut reasons = Vec::new();
    let body = root["body"].as_str().unwrap_or_default();
    let acceptance: Vec<_> = body
        .lines()
        .map(str::trim)
        .skip_while(|s| *s != "## 验收标准")
        .skip(1)
        .take_while(|s| !s.starts_with("## "))
        .filter(|s| s.starts_with("- [ ] ") || s.starts_with("- [x] ") || s.starts_with("- [X] "))
        .collect();
    if acceptance.iter().any(|s| contains_secret(s)) {
        return Err((EXIT_DEVICE, "invalid_response"));
    }
    if acceptance.is_empty() {
        reasons.push("missing_acceptance");
    }
    result["acceptance"] = json!(acceptance);
    availability(&result, &mut reasons);
    let claim = comments(repo, number, &root).await;
    result["comments_complete"] = json!(claim.is_some());
    match &claim {
        None => reasons.push("comments_incomplete"),
        Some(value) if !value.is_null() => reasons.push("claim_found"),
        _ => {}
    }
    result["latest_claim"] = json!(claim);
    let parent = read_parent(repo, number, &root, body, &mut reasons).await;
    result["parent"] = json!(parent);
    let deps = dependencies(repo, number, &root, body, &mut reasons).await;
    result["dependencies_complete"] = json!(deps.is_some());
    if let Some(items) = &deps {
        if items.iter().any(|item| item["state"] == "open") {
            reasons.push("open_dependency");
        }
        // Closing an issue does not establish delivery on main.
        if items.iter().any(|item| item["state"] == "closed") {
            reasons.push("merge_unverified");
        }
    } else {
        reasons.push("dependencies_incomplete");
    }
    result["dependencies"] = json!(deps);
    result["candidate"] = json!(reasons.is_empty());
    result["reasons"] = json!(reasons);
    Ok(result)
}

fn availability(issue: &Value, reasons: &mut Vec<&'static str>) {
    if issue["state"] == "closed" {
        reasons.push("closed");
    }
    if issue["assignees"] != json!([]) {
        reasons.push("assigned");
    }
    let labels = issue["labels"].as_array().expect("projected labels");
    let has = |label: &str| labels.iter().any(|l| l == label);
    if !has("type:ticket") {
        reasons.push("missing_ticket_label");
    }
    if !has("ready-for-agent") {
        reasons.push("missing_ready_label");
    }
    if [
        "needs-triage",
        "needs-info",
        "blocked",
        "ready-for-human",
        "in-progress",
        "wontfix",
        "type:spec",
        "type:bug",
    ]
    .into_iter()
    .any(has)
    {
        reasons.push("conflicting_labels");
    }
}

// Use one bounded page. A full page cannot prove that there is no next page.
async fn page(repo: &str, number: u64, path: &str, count: &Value) -> Option<Vec<Value>> {
    let mut data = get(repo, number, path, ".").await.ok()?;
    let items = data.as_array_mut()?;
    (items.len() < 100 && Some(items.len() as u64) == count.as_u64()).then(|| std::mem::take(items))
}

async fn comments(repo: &str, number: u64, root: &Value) -> Option<Value> {
    let items = page(repo, number, "/comments?per_page=100", &root["comments"]).await?;
    let mut seen = BTreeSet::new();
    let mut latest = Value::Null;
    for item in items {
        let id = item["id"].as_u64()?;
        if id == 0 || !seen.insert(id) || item["issue_url"] != root["url"] {
            return None;
        }
        if item["body"]
            .as_str()?
            .lines()
            .any(|line| line.trim_start().to_ascii_lowercase().starts_with("agent:"))
        {
            let author = super::text(&item["user"]["login"]).ok()?;
            let created = super::text(&item["created_at"]).ok()?;
            latest = json!({"id":id, "author":author, "created_at":created});
        }
    }
    Some(latest)
}

fn number(raw: &str) -> Option<u64> {
    raw.parse()
        .ok()
        .filter(|n: &u64| *n > 0 && n.to_string() == raw)
}

// Only the relationship declarations carry numbers. Later prose can mention
// unrelated tickets or quote the parent specification.
fn declared(body: &str, heading: &str, marker: &str) -> Result<Option<BTreeSet<u64>>, ()> {
    // Inspect every line before the section parser consumes a following line
    // or discards prose. Only a standalone declaration can establish a link.
    let (keyword, section) = if marker == "Part of " {
        ("partof", "##父spec")
    } else {
        ("blockedby", "##依赖")
    };
    for line in body.lines().map(str::trim).filter(|s| *s != heading) {
        let rest = line.strip_prefix(marker).unwrap_or(line);
        let compact = rest
            .split_whitespace()
            .collect::<String>()
            .to_ascii_lowercase();
        if compact.contains(section)
            || (compact.contains(keyword) && compact.contains(['#', ':', '：']))
        {
            return Err(());
        }
    }
    let mut refs = None;
    let mut in_section = false;
    let mut lines = body.lines().map(str::trim).filter(|line| !line.is_empty());
    while let Some(line) = lines.next() {
        let declaration = if line == heading {
            in_section = true;
            lines.next().ok_or(())?
        } else if let Some(rest) = line.strip_prefix(marker) {
            in_section = true;
            rest.trim()
        } else {
            if ["## ", "Part of ", "Blocked by:"]
                .into_iter()
                .any(|prefix| line.starts_with(prefix))
            {
                in_section = false;
            } else if in_section && line.contains('#') {
                return Err(());
            }
            continue;
        };
        let (list, prose) = declaration.split_once('。').unwrap_or((declaration, ""));
        let (list, note) = list.split_once(['（', '(']).unwrap_or((list, ""));
        let list = list.trim();
        // A second reference must not disappear behind a parenthetical note.
        let parent_ac = marker == "Part of "
            && note.starts_with(&format!("对应 {list} AC"))
            && note.matches('#').count() == 1;
        if (note.contains('#') && !parent_ac) || prose.trim_start().starts_with('#') {
            return Err(());
        }
        let mut ids = BTreeSet::new();
        if matches!(list, "None" | "N/A") {
            // A cross-reference to the other relation is checked by its own pass.
            let other = if marker == "Part of " {
                "Blocked by:"
            } else {
                "Part of "
            };
            if prose.contains('#') && !prose.trim_start().starts_with(other) {
                return Err(());
            }
        } else {
            for token in list.split(['、', ',', '，', ' ']).filter(|s| !s.is_empty()) {
                let id = token.strip_prefix('#').and_then(number).ok_or(())?;
                ids.insert(id);
            }
            if ids.is_empty() {
                return Err(());
            }
        }
        if refs.as_ref().is_some_and(|prior| prior != &ids) {
            return Err(());
        }
        refs = Some(ids);
    }
    Ok(refs)
}

async fn read_parent(
    repo: &str,
    current: u64,
    root: &Value,
    body: &str,
    reasons: &mut Vec<&'static str>,
) -> Option<Value> {
    let declared = declared(body, "## 父 spec", "Part of ");
    let id = if let Some(url) = root.get("parent_issue_url") {
        let prefix = format!("{}/issues/", root["repository_url"].as_str()?);
        let native = url
            .as_str()
            .and_then(|s| s.strip_prefix(&prefix))
            .and_then(number);
        match declared {
            Err(()) => reasons.push("parent_unverified"),
            Ok(Some(ids)) if ids != BTreeSet::from_iter(native) => reasons.push("parent_conflict"),
            _ => {}
        }
        native
    } else {
        match declared {
            Ok(None) => return None,
            Ok(Some(ids)) if ids.is_empty() => return None,
            Ok(Some(ids)) if ids.len() == 1 => ids.first().copied(),
            _ => None,
        }
    };
    let Some(id) = id.filter(|&id| id != current) else {
        reasons.push("parent_unverified");
        return None;
    };
    match super::get_issue(repo, id).await {
        Ok(parent)
            if parent["labels"]
                .as_array()?
                .iter()
                .any(|v| v == "type:spec") =>
        {
            Some(json!({"number":id,"title":parent["title"],"state":parent["state"]}))
        }
        _ => {
            reasons.push("parent_unverified");
            None
        }
    }
}

async fn dependencies(
    repo: &str,
    current: u64,
    root: &Value,
    body: &str,
    reasons: &mut Vec<&'static str>,
) -> Option<Vec<Value>> {
    let summary = &root["issue_dependencies_summary"];
    let items = page(
        repo,
        current,
        "/dependencies/blocked_by?per_page=100",
        &summary["total_blocked_by"],
    )
    .await?;
    let mut ids = BTreeSet::new();
    let mut deps = Vec::new();
    for item in items {
        let id = item["number"].as_u64()?;
        if id == 0 || id == current || !ids.insert(id) {
            return None;
        }
        project(&item, repo, id).ok()?;
        deps.push(json!({"number":id,"state":item["state"]}));
    }
    let open = deps.iter().filter(|item| item["state"] == "open").count();
    if summary["blocked_by"] != open {
        return None;
    }
    if let Some(expected) = declared(body, "## 依赖（Blocked by）", "Blocked by:").ok()? {
        if ids.is_empty() {
            // Cap additional GETs induced by untrusted text, even for valid numbers.
            if expected.len() > 8 || expected.contains(&current) {
                return None;
            }
            for id in expected {
                let issue = super::get_issue(repo, id).await.ok()?;
                deps.push(json!({"number":id,"state":issue["state"]}));
            }
        } else if expected != ids {
            reasons.push("dependency_conflict");
        }
    }
    Some(deps)
}
