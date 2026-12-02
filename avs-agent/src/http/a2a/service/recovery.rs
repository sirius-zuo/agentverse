use super::super::wire::Message;
use super::dispatch::translate_input;
use super::execution::{pending_approval_update, recovered_native_approval, run_task};
use super::A2aState;
use agentverse_hitl::ApprovalDecision;
use agentverse_memory::a2a_task::{TaskListQuery, TaskUpdate};
use serde_json::json;
use uuid::Uuid;

pub(super) async fn recover_tasks(state: A2aState, started_at: i64) {
    let mut principals = vec!["local".to_owned()];
    if !principals.contains(&state.service.config.principal) {
        principals.push(state.service.config.principal.clone());
    }
    for principal in principals {
        let mut before = None;
        loop {
            let page = match state
                .service
                .store
                .list(
                    &principal,
                    TaskListQuery {
                        limit: 100,
                        before,
                        context_id: None,
                        state: None,
                    },
                )
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    tracing::error!(%error, "A2A task recovery listing failed");
                    break;
                }
            };
            let next = page.next.clone();
            for task in page.tasks {
                if task.created_at >= started_at {
                    continue;
                }
                if task.state == "running" && task.execution_claim_id.is_some() {
                    let recovery = async {
                        let session_id = task
                            .session_id
                            .as_deref()
                            .ok_or("claimed A2A task has no native session ID")?;
                        let session_id = Uuid::parse_str(session_id)
                            .map_err(|_| "claimed A2A task has an invalid native session ID")?;
                        let native = state
                            .agent
                            .a2a_interrupted_state(session_id)
                            .await
                            .map_err(|_| "native approval checkpoint could not be read")?
                            .ok_or("no correlated native approval checkpoint")?;
                        let from_skill = state
                            .agent
                            .active_skill_id(session_id)
                            .await
                            .map_err(|_| "native phase context could not be read")?
                            .unwrap_or_default();
                        recovered_native_approval(&task, &native, &from_skill)
                    }
                    .await;
                    let update = match recovery {
                        Ok((approval_id, kind, expires_at)) => {
                            pending_approval_update(approval_id, &kind, expires_at.as_deref())
                        }
                        Err(reason) => TaskUpdate {
                            state: Some("failed".into()),
                            checkpoint: Some(json!({
                                "uncertain": true,
                                "error": format!("worker stopped after execution was claimed; native effects may have occurred, so automatic replay was suppressed ({reason})"),
                                "reason": reason,
                            })),
                            clear_pending_request: true,
                            ..Default::default()
                        },
                    };
                    if let Err(error) = state
                        .service
                        .store
                        .update(&principal, &task.task_id, Some("running"), None, update)
                        .await
                    {
                        tracing::error!(%error, task_id = %task.task_id, "Could not persist A2A execution recovery state");
                    }
                    continue;
                }
                if task.state != "submitted" || task.execution_claim_id.is_some() {
                    continue;
                }
                let message: Message = match serde_json::from_value(task.immutable_input.clone()) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::error!(%error, task_id = %task.task_id, "Cannot decode unclaimed A2A task input during recovery");
                        continue;
                    }
                };
                let input = match translate_input(&message.parts) {
                    Ok(input) => input,
                    Err(error) => {
                        let _ = state
                            .service
                            .store
                            .update(
                                &principal,
                                &task.task_id,
                                Some("submitted"),
                                None,
                                TaskUpdate {
                                    state: Some("failed".into()),
                                    checkpoint: Some(json!({"error":error.message})),
                                    ..Default::default()
                                },
                            )
                            .await;
                        continue;
                    }
                };
                let decision_record = task
                    .messages
                    .last()
                    .filter(|value| value.get("approvalResponse").is_some());
                let decision = decision_record.and_then(|record| {
                    let approval = record.get("approvalResponse")?;
                    let id = approval.get("requestId")?.as_str()?.parse().ok()?;
                    let decision =
                        serde_json::from_value::<ApprovalDecision>(record.get("decision")?.clone())
                            .ok()?;
                    Some((id, decision))
                });
                if decision_record.is_some() && decision.is_none() {
                    let _ = state.service.store.update(&principal, &task.task_id, Some("submitted"), None, TaskUpdate {
                        state: Some("failed".into()), checkpoint: Some(json!({"uncertain":true,"reason":"committed approval receipt could not be reconstructed; automatic replay was suppressed"})), ..Default::default()
                    }).await;
                    continue;
                }
                let session_id = if let Some(session_id) = task.session_id.clone() {
                    session_id
                } else {
                    let Ok(session_id) = state.agent.create_session(&principal).await else {
                        continue;
                    };
                    let session_id = session_id.to_string();
                    match state
                        .service
                        .store
                        .update(
                            &principal,
                            &task.task_id,
                            Some("submitted"),
                            None,
                            TaskUpdate {
                                session_id: Some(session_id.clone()),
                                ..Default::default()
                            },
                        )
                        .await
                    {
                        Ok(true) => session_id,
                        _ => continue,
                    }
                };
                if let Err(error) = run_task(
                    &state,
                    &principal,
                    &task.task_id,
                    &task.context_id,
                    &session_id,
                    input,
                    decision,
                )
                .await
                {
                    tracing::error!(message = %error.message, task_id = %task.task_id, "A2A unclaimed task recovery failed");
                }
            }
            let Some(next) = next else { break };
            before = Some(next);
        }
    }
}
