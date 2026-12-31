//! Verify split notices and delivered child tickets against their original ledgers.
use super::*;

impl Trial {
    pub(super) async fn split_comment(&self, issue: &Value, child: &Child) -> Option<Value> {
        let r = &self.registration;
        let actor = r.claim_sandbox.as_ref()?;
        let path = format!(
            "repos/{}/issues/{}/comments?per_page=100",
            r.repo, child.number
        );
        let comments = self.get(path).await?;
        let items = comments.as_array()?;
        let refs = child
            .replacements
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join("、");
        let url = issue["html_url"].as_str()?;
        let mut notes = items
            .iter()
            .filter(|c| c["body"].as_str().is_some_and(|s| s.contains("已拆分")));
        let note = notes.next()?;
        let id = note["id"].as_u64()?;
        (notes.next().is_none()
            && id > 0
            && items.len() < 100
            && issue["comments"] == items.len()
            && note["body"] == format!("已拆分，替代票 {refs}")
            && note["issue_url"] == issue["url"]
            && note["user"]["login"] == actor.actor
            && note["user"]["id"] == actor.actor_id)
            .then(|| json!(format!("{url}#issuecomment-{id}")))
    }

    pub(super) async fn child_delivery(
        &self,
        parent: &Value,
        issue: &Value,
        child: &Child,
        anchor: &Value,
    ) -> Option<(Value, String)> {
        let r = &self.registration;
        let actor = r.claim_sandbox.as_ref()?;
        let repo = &r.repo;
        let number = child.number;
        let current = self
            .get(format!("repos/{repo}/draft-target/{number}"))
            .await?;
        let pull = &current["pulls"][0];
        let merge = &pull["merge"];
        let op = squash::operation(&merge["operation"])?;
        let record = self.get(format!("squashes/{op}")).await?;
        let command = &record["command"];
        let target = &command["ready"]["verdict"]["target"];
        let base = target["base_sha"].as_str()?;
        let branch = target["branch"].as_str()?;
        let head = target["head"].as_str()?;
        let tree = target["tree"].as_str()?;
        if target
            != &json!({"repo":repo,"repo_id":r.repo_id,"number":number,"issue_id":child.issue_id,
            "base":"main","base_sha":base,"branch":branch,"parents":[base],"head":head,"tree":tree})
            || record != json!({"command":command,"sha":merge["sha"]})
            || command["operation"] != op
            || (number == actor.number as u64 && record != *anchor)
            || !squash::allowed(&command["rules"], &command["ready"]["verdict"])
            || clowder_github::contains_secret(branch)
            || branch.is_empty()
        {
            return None;
        }
        let (ready, draft, ci, _) = self
            .merged_ticket(
                &current,
                target,
                squash::operation(&pull["task_id"])?,
                squash::operation(&pull["attempt_id"])?,
                false,
            )
            .await?;
        let verdict = &ready["verdict"];
        let review = verdict::archived_pass(verdict, &draft)?;
        let release = squash::operation(&merge["release"])?;
        let receipt = self.get(format!("acceptance/{release}")).await?;
        let previous = command["previous"].as_array()?;
        if command["ready"] != ready
            || previous.len() != 3
            || previous[2] != release
            || receipt["command"]["previous"] != json!(&previous[..2])
            || receipt["command"]["plan"] != command["plan"]
            || receipt["comment_id"] != command["comment_id"]
            || draft["parent"] != parent["number"]
            || draft["parent_id"].as_str()? != parent["id"].as_u64()?.to_string()
            || draft["ticket_digest"] != verdict["ticket_digest"]
        {
            return None;
        }
        let probe: clowder_protocol::ReviewProbe =
            serde_json::from_value(verdict["source"].clone()).ok()?;
        let version = probe.version;
        if !probe.target.valid()
            || probe.repo != *repo
            || probe.repo_id as u64 != r.repo_id
            || probe.branch != branch
            || !version.valid()
            || version.head != head
            || version.tree != tree
            || !squash::object_id(&target["base_sha"], target)
            || draft["body"]
                != draft::body(
                    number as i64,
                    parent["number"].as_u64()?,
                    draft["target"]["head"].as_str()?,
                    command["plan"]["criteria"].as_array()?.len(),
                )?
        {
            return None;
        }
        let preview = r
            .read_issue(number, Some(child.issue_id), |path| async move {
                if path == format!("repos/{repo}/issues/{number}") {
                    Some(issue.clone())
                } else if path == format!("repos/{repo}/issues/{}", parent["number"]) {
                    Some(parent.clone())
                } else {
                    self.get(path).await
                }
            })
            .await?;
        // A removed label and ticking the original rows are the only expected
        // differences in the claimed ticket. The archive verifies those effects.
        let mut delivery = self
            .release_archive(&ready, release, preview, &version, None)
            .await?;
        delivery["sha"] = merge["sha"].clone();
        delivery["tree"] = json!(tree);
        delivery["ci"] = ci;
        delivery["merge"] = json!(op);
        delivery["main"] = current["target"]["base_sha"].clone();
        delivery["record"] = json!(binding::digest(&record));
        Some((delivery, review.to_owned()))
    }
}
