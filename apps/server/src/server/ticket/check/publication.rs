//! Owner-approved evidence for an existing draft in the isolated publishing sandbox.
use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    bound_request: String,
    check_request: String,
    original: Option<String>,
    images: Option<Vec<String>>,
}

impl Trial {
    pub(super) async fn publication_command(
        &self,
        state: &AppState,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        generation: u64,
        operation: &str,
        check_request: &str,
    ) -> Option<Value> {
        let owner = self.registration.account_id;
        let db = state.store.development_tasks();
        let draft = db.draft(owner, task).ok()??;
        let pull = draft.report?;
        let receipt = self.get(format!("drafts/{}", draft.request_id)).await?;
        let (source, current) = self
            .draft_state(state, task, p, generation, &draft.request_id)
            .await?;
        if draft::verified(&draft.intent, &receipt, &current, &source["target"])? != pull {
            return None;
        }
        let b = &task.target.binding;
        let check = db.checks(owner, task).ok()?.pop()?;
        let report = check.report?;
        if check.request_id != check_request
            || check.head != b.head
            || check.tree != b.tree
            || check.manifest != b.manifest
            || !report.valid()
            || report.result != clowder_protocol::CheckResult::Finished
            || report.exit_code != Some(0)
        {
            return None;
        }
        let checked = db.by_request(owner, check_request).ok()??;
        let (saved, proof) = db.proof(owner, &checked).ok()??;
        if checked.target != task.target
            || proof["digest"] != source["ticket_digest"]
            || proof["complete"] != true
            || proof["owner"] != self.registration.username
            || proof["branch"] != b.branch
            || proof["base"] != b.base
            || proof["check"]
                != json!({"request_id":check_request,"head":b.head,"tree":b.tree,"manifest":b.manifest,"report":report})
        {
            return None;
        }
        let (body, files) = proof::publication(&self.registration.repo, &proof, operation, &saved)?;
        Some(
            json!({"operation":operation,"task_id":task.task_id,"attempt_id":task.attempt_id,
            "claim_request":source["claim_request"],"push_request":source["push_request"],"draft_request":draft.request_id,
            "target":source["target"],"ticket_digest":source["ticket_digest"],"actor":source["actor"],"actor_id":source["actor_id"],
            "pull":pull,"check_request":check_request,"proof_request":saved,"body":body,"files":files}),
        )
    }

    pub(super) async fn publish_proof(
        &self,
        state: &AppState,
        login: i64,
        input: &super::Input,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        evidence: &Input,
    ) -> Option<Value> {
        let owner = self.registration.account_id;
        let db = state.store.development_tasks();
        let b = &task.target.binding;
        let claim = task.claim.as_ref()?;
        let sandbox = self.registration.claim_sandbox.as_ref()?;
        if !task.check_ready()
            || claim.repo != input.repo
            || sandbox.actor != claim.actor
            || sandbox.actor_id != claim.actor_id
            || sandbox.number != input.number
            || sandbox.issue_id != task.target.ticket.ticket_id
            || claim.bound_request != evidence.bound_request
            || (input.action == Action::Confirm) != evidence.images.is_some()
            || (input.action != Action::History && evidence.original.is_some())
        {
            return None;
        }
        let valid = || {
            db.check_root(owner, p).ok()?;
            (state
                .store
                .is_login_session_valid(login, auth::now_unix_secs())
                .ok()?
                && db.current(owner, &task.task_id).ok()?? == *task)
                .then_some(())
        };
        let mut view = json!({"request_id":input.request_id,"repo":input.repo,"number":input.number,
            "task_id":task.task_id,"revision":input.revision,"bound_request":claim.bound_request});
        let generation = state.presence.current_generation(&p.environment_id)?;
        let (record, reply) = if input.action == Action::History {
            let Some(record) = db
                .publication(owner, task, evidence.original.as_deref())
                .ok()?
            else {
                if evidence.original.is_some() {
                    return None;
                }
                valid()?;
                view["empty"] = json!(true);
                return Some(view);
            };
            (record, None)
        } else {
            let preview = if let Some(key) = &input.confirmation {
                Some(self.drafts.lock().ok()?.remove(key)?)
            } else {
                None
            };
            if self.authority != b.authority_revision
                || generation != b.generation
                || db.by_request(owner, &input.request_id).ok()?.is_some()
            {
                return None;
            }
            let command = self
                .publication_command(
                    state,
                    task,
                    p,
                    generation,
                    &input.request_id,
                    &evidence.check_request,
                )
                .await?;
            valid()?;
            let Some(preview) = preview else {
                if db.publication(owner, task, None).ok()?.is_some_and(|r| {
                    r.receipt.is_none()
                        || r.publication["proof_request"] == command["proof_request"]
                }) || !state
                    .targets
                    .is_generation_current(&p.environment_id, generation)
                {
                    return None;
                }
                view["command"] = command.clone();
                view["confirmation"] = json!(self.preview_draft_action(login, task, command)?);
                return Some(view);
            };
            let images = evidence.images.as_ref()?;
            let files = command["files"].as_array()?;
            if preview.login != login
                || preview.task != *task
                || preview.command != command
                || files.len() != images.len()
                || !files
                    .iter()
                    .zip(images)
                    .all(|(f, image)| matches_png(f, image))
            {
                return None;
            }
            let record =
                state
                    .targets
                    .with_generation_current(&p.environment_id, generation, || {
                        if preview.expires <= Instant::now() {
                            return None;
                        }
                        db.begin_publication(owner, login, task, &command).ok()
                    })??;
            let reply = Self::read_json(
                self.client
                    .post("http://trial.invalid/publications")
                    .json(&json!({"command":command,"images":images})),
            )
            .await;
            (record, Some(reply.unwrap_or(Value::Null)))
        };
        let command = &record.publication;
        let operation = command["operation"].as_str()?;
        view["command"] = command.clone();
        let historical = input.action == Action::History && command["target"]["head"] != b.head;
        if historical {
            view["historical"] = json!(true);
        }
        // Never infer completion from the write response. Fetch both the
        // persistent ledger and the actual comment, then recheck the draft.
        let observed = async {
            let ledger = self.get(format!("publications/{operation}")).await?;
            if reply.is_some_and(|r| r != ledger) {
                return None;
            }
            view["uploaded"] = json!(uploaded(command, &ledger)?);
            let id = ledger["comment_id"].as_u64()?;
            let comment = self
                .get(format!("repos/{}/issues/comments/{id}", input.repo))
                .await?;
            let Some(result) = verified(command, &ledger, &comment) else {
                view["attachment_issues"] = attachment_issues(command, &ledger, &comment);
                return None;
            };
            if historical {
                // Old evidence is read-only. Never settle or reissue a write
                // for a different candidate, even if the comment still exists.
                let draft = db.draft(owner, task).ok()??;
                if record.receipt.as_ref()? != &result
                    || command["draft_request"] != draft.request_id
                    || command["pull"] != draft.report?
                    || command["check_request"] != evidence.check_request
                        && db.checks(owner, task).ok()?.last()?.request_id != evidence.check_request
                {
                    return None;
                }
                return state.targets.with_generation_current(
                    &p.environment_id,
                    generation,
                    || result,
                );
            }
            if input.action == Action::History
                && let Some(ready) = db.ready(owner, task).ok()?
            {
                let verdict = &ready["verdict"];
                if verdict["publication"] != operation
                    || verdict["check_request"] != evidence.check_request
                    || verdict["comment"] != comment
                    || record.receipt.as_ref()? != &result
                {
                    return None;
                }
                self.confirmed_transition(state, login, task, p, generation, &ready)
                    .await?;
                return Some(result);
            }
            if self
                .publication_command(
                    state,
                    task,
                    p,
                    generation,
                    operation,
                    &evidence.check_request,
                )
                .await?
                != *command
            {
                return None;
            }
            state
                .targets
                .with_generation_current(&p.environment_id, generation, || {
                    db.confirm_publication(owner, login, task, &record, &result)
                        .ok()?;
                    Some(result)
                })?
        }
        .await;
        valid()?;
        if let Some(result) = observed {
            view["receipt"] = result;
        } else if view["attachment_issues"].is_null() {
            view["attachment_issues"] = unverified(command);
        }
        Some(view)
    }
}

fn matches_png(file: &Value, text: &str) -> bool {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let Ok(raw) = STANDARD.decode(text) else {
        return false;
    };
    if raw.len() > 5 * 1024 * 1024
        || !raw.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        || !raw.ends_with(b"\0\0\0\0IEND\xaeB`\x82")
        || raw.len() < 45
    {
        return false;
    }
    let size = |i| u32::from_be_bytes(raw[i..i + 4].try_into().unwrap()) as u64;
    let pixels = size(16) * size(20);
    if !(1..=40_000_000).contains(&pixels)
        || file["sha256"] != format!("{:x}", Sha256::digest(&raw))
    {
        return false;
    }
    // Reject textual metadata, additional frames, concatenated payloads and
    // unknown chunks even when a supplied digest happens to match.
    let mut chunks = &raw[33..];
    let mut data = false;
    while chunks.len() >= 12 {
        let length = u32::from_be_bytes(chunks[..4].try_into().unwrap()) as usize;
        if length > chunks.len() - 12 {
            return false;
        }
        match &chunks[4..8] {
            b"IDAT" => data |= length > 0,
            b"IEND" => return data && chunks.len() == 12 && length == 0,
            b"PLTE" | b"tRNS" | b"sRGB" | b"gAMA" | b"cHRM" | b"pHYs" | b"sBIT" | b"bKGD"
                if !data => {}
            _ => return false,
        }
        chunks = &chunks[12 + length..];
    }
    false
}

// Only canonical sandbox asset addresses can appear in the generated Markdown.
fn asset(url: &str) -> bool {
    let Some(id) = url.strip_prefix("https://github.com/user-attachments/assets/") else {
        return false;
    };
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
            }
        })
}

fn uploaded(command: &Value, ledger: &Value) -> Option<usize> {
    if ledger["command"] != *command {
        return None;
    }
    let files = command["files"].as_array()?;
    let attachments = ledger["attachments"].as_array()?;
    let mut seen = std::collections::HashSet::new();
    for (i, item) in attachments.iter().enumerate() {
        let mut expected = files.get(i)?.clone();
        let url = item["url"].as_str()?;
        expected["url"] = json!(url);
        if *item != expected || !asset(url) || !seen.insert(url) {
            return None;
        }
    }
    Some(attachments.len())
}

fn expected_comment(command: &Value, ledger: &Value) -> Option<Value> {
    let attachments = &ledger["attachments"];
    let id = ledger["comment_id"].as_u64()?;
    if id == 0
        || uploaded(command, ledger)? != command["files"].as_array()?.len()
        || ledger != &json!({"command":command,"comment_id":id,"attachments":attachments})
    {
        return None;
    }
    let pull = &command["pull"];
    let url = format!("{}#issuecomment-{id}", pull["url"].as_str()?);
    let mut body = command["body"].as_str()?.to_owned();
    for item in attachments.as_array()? {
        body.push_str(&format!(
            "\n\n![{}]({})",
            item["role"].as_str()?,
            item["url"].as_str()?
        ));
    }
    Some(
        json!({"id":id,"url":url,"operation":command["operation"],"actor":command["actor"],
        "actor_id":command["actor_id"],"pull":pull,"body":body,"attachments":attachments}),
    )
}

pub(super) fn verified(command: &Value, ledger: &Value, comment: &Value) -> Option<Value> {
    let expected = expected_comment(command, ledger)?;
    (expected == *comment)
        .then(|| json!({"url":expected["url"],"attachments":expected["attachments"]}))
}

fn unverified(command: &Value) -> Value {
    let mut issues = json!({});
    for item in command["files"].as_array().into_iter().flatten() {
        if let Some(role) = item["role"].as_str() {
            issues[role] = json!("unverified");
        }
    }
    issues
}

// Diagnostics cannot authorize delivery. Match roles, not positions: deleting
// the first asset must not shift the second into its place.
fn attachment_issues(command: &Value, ledger: &Value, comment: &Value) -> Value {
    let mut issues = unverified(command);
    let (Some(expected), Some(actual), Some(body)) = (
        expected_comment(command, ledger),
        comment["attachments"].as_array(),
        comment["body"].as_str(),
    ) else {
        return issues;
    };
    if ["id", "url", "operation", "actor", "actor_id", "pull"]
        .iter()
        .any(|key| expected[key] != comment[key])
    {
        return issues;
    }
    for file in expected["attachments"].as_array().into_iter().flatten() {
        let Some(role) = file["role"].as_str() else {
            continue;
        };
        let mut matches = actual.iter().filter(|a| a["role"] == role);
        let Some(found) = matches.next() else {
            issues[role] = json!("missing");
            continue;
        };
        if matches.next().is_some() || found["url"] != file["url"] {
            continue;
        }
        let Some(url) = file["url"].as_str() else {
            continue;
        };
        if !body.contains(&format!("![{role}]({url})")) {
            issues[role] = json!("missing");
        } else if found["sha256"]
            .as_str()
            .is_some_and(clowder_protocol::is_valid_sha256_hex)
            && found["sha256"] != file["sha256"]
        {
            issues[role] = json!("mismatch");
        } else if found == file {
            issues.as_object_mut().unwrap().remove(role);
        }
    }
    issues
}

#[test]
fn proof_publication_requires_the_actual_comment_and_all_original_attachments() {
    let pull = json!({"id":19,"number":73,"url":"https://github.com/demo/client/pull/73"});
    let url = "https://github.com/user-attachments/assets/ddd3aeaf-3f44-4a43-ab1d-35d388ec9536";
    let file = json!({"role":"candidate","sha256":"a".repeat(64)});
    let command = json!({"operation":"first","actor":"one","actor_id":3,"pull":pull,"files":[file],"body":"报告"});
    let attachment = json!({"role":"candidate","sha256":file["sha256"],"url":url});
    let ledger = json!({"command":command,"attachments":[attachment],"comment_id":71});
    let comment = json!({"id":71,"url":"https://github.com/demo/client/pull/73#issuecomment-71",
        "operation":"first","actor":"one","actor_id":3,"pull":pull,
        "body":format!("报告\n\n![candidate]({url})"),"attachments":[attachment]});
    assert_eq!(
        verified(&command, &ledger, &comment).unwrap()["url"],
        comment["url"]
    );
    for key in [
        "pull",
        "url",
        "actor_id",
        "operation",
        "body",
        "attachments",
    ] {
        let mut changed = comment.clone();
        changed[key] = Value::Null;
        assert!(verified(&command, &ledger, &changed).is_none(), "{key}");
    }
    for key in ["command", "comment_id", "attachments"] {
        let mut changed = ledger.clone();
        changed[key] = Value::Null;
        assert!(verified(&command, &changed, &comment).is_none(), "{key}");
    }
    for bad in [
        "https://github.com.example/user-attachments/assets/1",
        "https://github.com/user-attachments/assets/../secret",
    ] {
        let mut observed = comment.clone();
        let mut record = ledger.clone();
        observed["body"] = json!(format!("报告\n\n![candidate]({bad})"));
        observed["attachments"][0]["url"] = json!(bad);
        record["attachments"] = observed["attachments"].clone();
        assert!(verified(&command, &record, &observed).is_none());
    }
}

#[test]
fn proof_publication_reports_actual_attachment_gaps_by_role_without_trusting_ledger_counts() {
    let pull = json!({"id":19,"number":73,"url":"https://github.com/demo/client/pull/73"});
    let baseline = json!({"role":"baseline","sha256":"a".repeat(64),"url":"https://github.com/user-attachments/assets/ddd3aeaf-3f44-4a43-ab1d-35d388ec9536"});
    let candidate = json!({"role":"candidate","sha256":"b".repeat(64),"url":"https://github.com/user-attachments/assets/b0913267-64e7-4499-bd37-f915a779fd8b"});
    let command = json!({"operation":"first","actor":"one","actor_id":3,"pull":pull,
        "files":[{"role":"baseline","sha256":baseline["sha256"]},{"role":"candidate","sha256":candidate["sha256"]}],"body":"报告"});
    let ledger = json!({"command":command,"attachments":[baseline,candidate],"comment_id":71});
    let mut comment = json!({"id":71,"url":"https://github.com/demo/client/pull/73#issuecomment-71",
        "operation":"first","actor":"one","actor_id":3,"pull":pull,
        "body":format!("报告\n\n![baseline]({})\n\n![candidate]({})",baseline["url"].as_str().unwrap(),candidate["url"].as_str().unwrap()),"attachments":[candidate]});
    assert_eq!(uploaded(&command, &ledger), Some(2));
    assert!(verified(&command, &ledger, &comment).is_none());
    assert_eq!(
        attachment_issues(&command, &ledger, &comment),
        json!({"baseline":"missing"})
    );
    comment["attachments"] = json!([baseline, candidate]);
    comment["attachments"][0]["sha256"] = json!("c".repeat(64));
    assert!(verified(&command, &ledger, &comment).is_none());
    assert_eq!(
        attachment_issues(&command, &ledger, &comment),
        json!({"baseline":"mismatch"})
    );
    comment["actor_id"] = json!(33);
    assert_eq!(
        attachment_issues(&command, &ledger, &comment),
        json!({"baseline":"unverified","candidate":"unverified"})
    );
}

#[test]
fn proof_publication_checks_selected_png_content_and_rejects_embedded_notes() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let image = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=").unwrap();
    let selected = |data: &[u8]| json!({"sha256":format!("{:x}",Sha256::digest(data))});
    let approved = selected(&image);
    assert!(matches_png(&approved, &STANDARD.encode(&image)));
    let mut annotated = image.clone();
    annotated.splice(
        33..33,
        b"\0\0\0\x06tEXtinfo\0x\x1c\x28\x5d\xe5".iter().copied(),
    );
    assert!(!matches_png(&approved, &STANDARD.encode(&annotated)));
    assert!(!matches_png(
        &selected(&annotated),
        &STANDARD.encode(&annotated)
    ));
}
