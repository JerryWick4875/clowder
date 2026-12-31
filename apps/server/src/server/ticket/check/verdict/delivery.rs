//! Only the saved round can supply content. A lookup can never grant a turn.
use super::*;
use clowder_protocol::{DeliveryAction, DeliveryRequest, ReviewDelivery, ReviewRequest};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::server::ticket::check) struct Selection {
    original: Option<String>,
    selected: Option<Vec<usize>>,
}

impl Round<'_> {
    async fn exchange(
        &self,
        action: DeliveryAction,
        delivery: &ReviewDelivery,
        generation: u64,
    ) -> Option<()> {
        self.state
            .targets
            .delivery(DeliveryRequest {
                action,
                delivery: delivery.clone(),
                probe: WorktreeProbe {
                    permit: self.permit.clone(),
                    generation,
                    request_id: auth::generate_token(),
                },
            })
            .await
    }

    pub(super) async fn deliver(
        &self,
        input: &super::super::Input,
        selection: &Selection,
        request: &ReviewRequest,
        assessment: &Assessment,
        mut view: Value,
    ) -> Option<Value> {
        let t = self.trial;
        let owner = t.registration.account_id;
        let origin = t.registration.review_delivery_v1.as_ref()?;
        let db = self.state.store.development_tasks();
        let task = self.task;
        let b = &task.target.binding;
        let target = &request.probe.target;
        let original = self.prior["operation"].as_str()?;
        let saved = || {
            db.delivery_record(owner, self.login, task, target, original)
                .ok()
        };
        let targets = &self.state.targets;
        let history = input.action == Action::History;
        let preview = if let Some(key) = &input.confirmation {
            Some(t.drafts.lock().ok()?.remove(key)?)
        } else {
            None
        };
        let (command, delivered) = if history {
            let (command, delivered) = saved()??;
            if selection.selected.is_some()
                || command["operation"] != *selection.original.as_ref()?
            {
                return None;
            }
            (command, delivered)
        } else {
            if selection.original.is_some()
                || saved()?.is_some()
                || db.by_request(owner, &input.request_id).ok()?.is_some()
                || db.ready(owner, task).ok()?.is_some()
                || view["current_check"] != self.prior["check"]
            {
                return None;
            }
            let verdict = db.verdict(owner, task).ok()??;
            let rows = serde_json::from_value::<Vec<Disposition>>(verdict["rows"].clone()).ok()?;
            if self
                .command(request, assessment, &rows, verdict["operation"].as_str()?)
                .await?
                != verdict
            {
                return None;
            }
            let round = self.prior["round"].as_u64()?;
            let selected = selection.selected.as_ref()?;
            let text = assessment.message(round, selected)?;
            let message = ReviewDelivery {
                origin: origin.clone(),
                task_id: task.task_id.clone(),
                attempt_id: task.attempt_id.clone(),
                revision: task.revision,
                authority: t.authority,
                generation: b.generation,
                review: original.into(),
                round,
                version: request.probe.version.clone(),
                submit: ReviewDelivery::continuation(self.permit, &input.request_id, &text),
            };
            (
                json!({"operation":input.request_id,"message":message,"selected":selected,"verdict":verdict}),
                false,
            )
        };
        let message: ReviewDelivery = serde_json::from_value(command["message"].clone()).ok()?;
        let submit = &message.submit;
        if message.origin != *origin
            || message.review != original
            || message.attempt_id != task.attempt_id
            || message.task_id != task.task_id
            || message.version != request.probe.version
            || submit
                != &ReviewDelivery::continuation(
                    self.permit,
                    command["operation"].as_str()?,
                    &submit.text,
                )
        {
            return None;
        }
        view["delivery"] = json!({"operation":submit.request_id,"session_id":submit.session_id,
            "attempt_id":message.attempt_id,"environment_id":submit.environment_id,
            "instance_id":submit.instance_id,"selected":command["selected"],"text":submit.text});
        view["status"] = json!("unknown");
        if delivered {
            view["status"] = json!("delivered");
            return Some(view);
        }
        let generation = if history {
            let Some(current) = self.state.presence.current_generation(&b.environment_id) else {
                return Some(view);
            };
            current
        } else {
            self.exchange(DeliveryAction::Inspect, &message, b.generation)
                .await?;
            targets.with_generation_gate(|| {
                if !targets.is_generation_current_locked(&b.environment_id, b.generation)
                    || !targets.is_generation_current_locked(
                        &target.environment_id,
                        request.probe.generation,
                    )
                {
                    return None;
                }
                if let Some(p) = preview {
                    if p.task != *task
                        || p.login != self.login
                        || p.command != command
                        || p.expires <= Instant::now()
                    {
                        return None;
                    }
                    db.reserve_review_write(owner, self.login, task, target, &command)
                        .ok()?;
                } else {
                    if saved()?.is_some() {
                        return None;
                    }
                    view["confirmation"] =
                        json!(t.preview_draft_action(self.login, task, command.clone())?);
                    view["status"] = json!("preview");
                }
                Some(())
            })?;
            if input.action == Action::Inspect {
                return Some(view);
            }
            b.generation
        };
        let action = if history {
            DeliveryAction::Lookup
        } else {
            DeliveryAction::Send
        };
        if self.exchange(action, &message, generation).await.is_some()
            && message.authority == t.authority
            && message.revision == task.revision
            && matches!(
                targets.with_generation_current(&b.environment_id, generation, || {
                    if !history
                        && !targets.is_generation_current_locked(
                            &target.environment_id,
                            request.probe.generation,
                        )
                    {
                        return None;
                    }
                    db.confirm_review_write(owner, self.login, task, target, &command)
                        .ok()
                }),
                Some(Some(()))
            )
        {
            view["status"] = json!("delivered");
        }
        saved()??;
        Some(view)
    }
}
