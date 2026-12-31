//! Optional evidence for native predecessors in the anonymous, read-only trial.
use super::*;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

// Issues and PRs share a number space. The ID on a PR's issue record is
// distinct from the pull ID returned by the pull and associated-pulls APIs.
#[derive(Default)]
struct Identities {
    numbers: HashSet<u64>,
    ids: HashSet<u64>,
    pull_ids: HashSet<u64>,
    closure_ids: HashSet<u64>,
    heads: HashSet<String>,
    merges: HashSet<String>,
    main_distances: HashMap<String, u64>,
}

impl Identities {
    // Only accept a linear set of single-parent squash commits. A merge can
    // be another PR's base, but both observations must agree on its position.
    fn on_main(&mut self, commit: &str, distance: u64) -> Option<()> {
        if self.heads.contains(commit)
            || self
                .main_distances
                .iter()
                .any(|(sha, depth)| (sha == commit) != (*depth == distance))
        {
            return None;
        }
        self.main_distances.insert(commit.to_owned(), distance);
        Some(())
    }

    fn record(&mut self, item: &Value) -> Option<()> {
        let n = item["number"].as_u64()?;
        let id = item["id"].as_u64()?;
        ((1..=9_007_199_254_740_991).contains(&n)
            && id > 0
            && self.numbers.insert(n)
            && self.ids.insert(id))
        .then_some(())
    }
}

fn sha(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        s.len() == 40
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && s.bytes().any(|b| b != b'0')
    })
}

fn seconds(value: &Value) -> Option<i64> {
    Some(
        OffsetDateTime::parse(value.as_str()?, &Rfc3339)
            .ok()?
            .unix_timestamp(),
    )
}

// GitHub can emit a closure with no commit ID and record the issue change and
// event a few seconds apart. Ignore later references, never a second closure.
fn closing_source<'a>(
    timeline: &'a Value,
    prior: &Value,
    identities: &mut Identities,
) -> Option<&'a Value> {
    let events = timeline.as_array()?;
    if events.len() >= 100 {
        return None;
    }
    let mut source = None;
    let mut closed = false;
    for event in events {
        match event["event"].as_str()? {
            "closed" => {
                let issue_time = seconds(&prior["closed_at"])?;
                let event_time = seconds(&event["created_at"])?;
                let pull: &Value = source?;
                let merge_time = seconds(&pull["pull_request"]["merged_at"])?;
                let id = event["id"].as_u64()?;
                if closed
                    || id == 0
                    || !identities.closure_ids.insert(id)
                    || (!event["state_reason"].is_null() && event["state_reason"] != "completed")
                    || event.get("commit_id")? != &Value::Null
                    || event.get("commit_url")? != &Value::Null
                    || !(merge_time..=merge_time + 5).contains(&issue_time)
                    || !(issue_time..=merge_time + 5).contains(&event_time)
                {
                    return None;
                }
                closed = true;
            }
            "reopened" => return None,
            "cross-referenced" if !closed => {
                let item = &event["source"]["issue"];
                if event["source"]["type"] != "issue" || !item.is_object() {
                    return None;
                }
                if item.get("pull_request").is_some() && source.replace(item).is_some() {
                    return None;
                }
            }
            _ => {}
        }
    }
    if closed { source } else { None }
}

fn closes(body: &str, number: u64) -> bool {
    let marker = format!("- Closes #{number}");
    let mut related = false;
    let mut found = false;
    for line in body.lines() {
        if line.contains("<!--")
            || line.trim_start().starts_with('<')
            || line.trim_start().starts_with("```")
            || line.trim_start().starts_with("~~~")
        {
            return false;
        }
        if line.starts_with("## ") {
            related = line == "## 关联 spec / ticket";
        }
        if line.starts_with("- Closes ") {
            if !related || found || line != marker {
                return false;
            }
            found = true;
        }
    }
    found
}

async fn verify<F: Future<Output = Option<Value>>>(
    registration: &Registration,
    prior: &Value,
    identities: &mut Identities,
    main: &str,
    get: &impl Fn(String) -> F,
) -> Option<Value> {
    let repo = &registration.repo;
    let api = format!("https://api.github.com/repos/{repo}");
    let html = format!("https://github.com/{repo}");
    let n = prior["number"].as_u64()?;
    // Bind the list entry to the exact issue whose timeline we are reading.
    let issue = get(format!("repos/{repo}/issues/{n}")).await?;
    if public_issue_id(repo, &issue)? != prior["id"].as_u64()?
        || clowder_github::project(&issue, repo, n).ok()?
            != clowder_github::project(prior, repo, n).ok()?
        || issue["state"] != "closed"
        || issue["state_reason"] != "completed"
        || ["closed_at", "state_reason", "updated_at", "body"]
            .iter()
            .any(|key| prior.get(*key).is_some_and(|v| v != &issue[*key]))
    {
        return None;
    }
    let timeline_path = format!("repos/{repo}/issues/{n}/timeline?per_page=100");
    let timeline = get(timeline_path.clone()).await?;
    let source = closing_source(&timeline, &issue, identities)?;
    let number = source["number"].as_u64()?;
    let locator = &source["pull_request"];
    identities.record(source)?;
    if source["state"] != "closed"
        || source["repository_url"] != api
        || source["url"] != format!("{api}/issues/{number}")
        || source["html_url"] != format!("{html}/pull/{number}")
        || locator["url"] != format!("{api}/pulls/{number}")
        || locator["html_url"] != source["html_url"]
    {
        return None;
    }
    let pull = get(format!("repos/{repo}/pulls/{number}")).await?;
    let merge = sha(&pull["merge_commit_sha"])?;
    let base = sha(&pull["base"]["sha"])?;
    let head = sha(&pull["head"]["sha"])?;
    let body = pull["body"].as_str()?;
    let title = pull["title"].as_str()?;
    let id = pull["id"].as_u64()?;
    if id == 0
        || !identities.pull_ids.insert(id)
        || !identities.merges.insert(merge.to_owned())
        || !identities.heads.insert(head.to_owned())
        || identities.main_distances.contains_key(head)
        || pull["number"] != number
        || pull["url"] != locator["url"]
        || pull["html_url"] != locator["html_url"]
        || pull["issue_url"] != source["url"]
        || pull["state"] != "closed"
        || pull["merged"] != true
        || pull["merged_at"] != locator["merged_at"]
        || pull["base"]["ref"] != "main"
        || base == merge
        || head == merge
        || head == base
        || base == main
        || ["base", "head"].iter().any(|side| {
            let target = &pull[*side]["repo"];
            target["id"] != registration.repo_id
                || target["full_name"] != *repo
                || target["private"] != false
        })
        || source["body"] != body
        || source["title"] != title
        || !closes(body, n)
    {
        return None;
    }
    let commit = get(format!("repos/{repo}/git/commits/{merge}")).await?;
    let [parent] = commit["parents"].as_array()?.as_slice() else {
        return None;
    };
    if commit["sha"] != merge
        || commit["url"] != format!("{api}/git/commits/{merge}")
        || commit["html_url"] != format!("{html}/commit/{merge}")
        || parent["sha"] != base
        || commit["message"].as_str()?.replace("\r\n", "\n").trim_end()
            != format!("{title}\n\n{body}")
                .replace("\r\n", "\n")
                .trim_end()
    {
        return None;
    }
    let links = get(format!("repos/{repo}/commits/{merge}/pulls?per_page=100")).await?;
    let [link] = links.as_array()?.as_slice() else {
        return None;
    };
    if link.get("merged").is_some_and(|merged| merged != true)
        || [
            "id",
            "number",
            "url",
            "html_url",
            "issue_url",
            "state",
            "merged_at",
            "merge_commit_sha",
            "head",
            "base",
            "body",
            "title",
        ]
        .iter()
        .any(|key| link[*key] != pull[*key])
    {
        return None;
    }
    let distance = if main == merge {
        0
    } else {
        // Page one includes unbounded file patches. Only the comparison summary
        // is used; both ends in its canonical URL are immutable full hashes.
        let path = format!("compare/{merge}...{main}");
        let cmp = get(format!("repos/{repo}/{path}?per_page=1&page=2")).await?;
        let distance = cmp["ahead_by"].as_u64()?;
        if cmp["url"] != format!("{api}/{path}")
            || cmp["html_url"] != format!("{html}/{path}")
            || cmp["base_commit"]["sha"] != merge
            || cmp["merge_base_commit"]["sha"] != merge
            || cmp["status"] != "ahead"
            || cmp["behind_by"] != 0
            || distance == 0
            || cmp["total_commits"] != cmp["ahead_by"]
        {
            return None;
        }
        distance
    };
    identities.on_main(merge, distance)?;
    identities.on_main(base, distance.checked_add(1)?)?;
    let again = get(timeline_path).await?;
    (timeline == again).then(|| json!({"pull":number,"merge":merge,"main":main}))
}

async fn proofs<F: Future<Output = Option<Value>>>(
    registration: &Registration,
    identities: &mut Identities,
    dependencies: &[Value],
    get: &impl Fn(String) -> F,
) -> Option<Vec<(usize, Value)>> {
    let repo = &registration.repo;
    let path = format!("repos/{repo}/git/ref/heads/main");
    let reference = get(path.clone()).await?;
    let main = sha(&reference["object"]["sha"])?;
    let api = format!("https://api.github.com/repos/{repo}/git");
    if reference["ref"] != "refs/heads/main"
        || reference["url"] != format!("{api}/refs/heads/main")
        || reference["object"]["type"] != "commit"
        || reference["object"]["url"] != format!("{api}/commits/{main}")
    {
        return None;
    }
    identities.on_main(main, 0)?;
    let mut delivery = Vec::new();
    for (index, prior) in dependencies.iter().enumerate() {
        if prior["state"] == "closed" {
            // A later conflict can invalidate an earlier attribution. Publish
            // the closed set only after every member agrees.
            let proof = verify(registration, prior, identities, main, get).await?;
            delivery.push((index, proof));
        }
    }
    (get(path).await? == reference).then_some(delivery)
}

pub(super) async fn inspect<F: Future<Output = Option<Value>>>(
    registration: &Registration,
    ticket: &mut Value,
    root: &Value,
    parent: &Value,
    dependencies: &[Value],
    get: &impl Fn(String) -> F,
) -> Option<()> {
    let repo = &registration.repo;
    let mut identities = Identities::default();
    for item in [root, parent].into_iter().chain(dependencies) {
        public_issue_id(repo, item)?;
        identities.record(item)?;
    }
    for (index, item) in dependencies.iter().enumerate() {
        ticket["dependencies"][index]["issue_id"] = json!(item["id"].to_string());
    }

    // A body-only reference is not a native edge. Bound extra reads even when
    // an untrusted ticket has a long list of real predecessors.
    if root["issue_dependencies_summary"]["total_blocked_by"] == 0
        || dependencies.len() > 3
        || !dependencies.iter().any(|item| item["state"] == "closed")
    {
        return Some(());
    }

    let delivery = proofs(registration, &mut identities, dependencies, get)
        .await
        .unwrap_or_default();
    let (current, parent_now, dependencies_now) = clowder_github::read_with_dependencies(
        repo,
        root["number"].as_u64()?,
        root,
        |id, suffix| get(format!("repos/{repo}/issues/{id}{suffix}")),
    )
    .await
    .ok()?;
    if parent_now.as_ref() != Some(parent)
        || dependencies_now.as_deref() != Some(dependencies)
        || current["comments_complete"] != true
        || current["latest_claim"] != ticket["latest_claim"]
    {
        return None;
    }

    for (index, proof) in delivery {
        ticket["dependencies"][index]["delivery"] = proof;
    }
    if ticket["dependencies"]
        .as_array()?
        .iter()
        .all(|item| item["state"] == "open" || item.get("delivery").is_some())
    {
        let reasons = ticket["reasons"].as_array_mut()?;
        reasons.retain(|r| r != "merge_unverified");
        ticket["candidate"] = json!(reasons.is_empty());
    }
    Some(())
}
