use super::{store_error, A2aState, RpcError};
use crate::AgentOutput;
use agentverse_hitl::{ApprovalDecision, InterruptKind};
use agentverse_memory::a2a_task::{A2aTask, TaskUpdate};
use agentverse_memory::session::{with_a2a_execution, A2aExecutionContext, InterruptedState};
use serde_json::{json, Value};
use uuid::Uuid;

pub(super) async fn run_task(
    state: &A2aState,
    principal: &str,
    task_id: &str,
    context_id: &str,
    session_id: &str,
    input: String,
    decision: Option<(Uuid, ApprovalDecision)>,
) -> Result<(), RpcError> {
    let sid = Uuid::parse_str(session_id)
        .map_err(|_| RpcError::new(-32603, "Invalid native session ID"))?;
    let claim_id = Uuid::new_v4().to_string();
    if !state
        .service
        .store
        .claim_execution(principal, task_id, &claim_id)
        .await
        .map_err(store_error)?
        .is_claimed()
    {
        return Ok(());
    }
    let output = with_a2a_execution(
        A2aExecutionContext {
            session_id: sid,
            principal: principal.to_owned(),
            task_id: task_id.to_owned(),
            claim_id: claim_id.clone(),
            decision_ttl_seconds: state.service.config.decision_ttl_seconds,
        },
        async {
            let output = match decision {
                Some((request, decision)) => {
                    state.agent.resume(principal, sid, request, decision).await
                }
                None => state.agent.invoke(principal, sid, &input).await,
            };
            match output {
                Ok(AgentOutput::Done(text)) => {
                    match state.agent.advance_phase(principal, sid, &text).await {
                        Ok(Some(crate::PhaseAdvanceResult::Pending { approval_id })) => {
                            let transition = crate::parse_phase_transition(&text)
                                .expect("a pending phase gate must have a parsed transition");
                            let from_skill =
                                state.agent.active_skill_id(sid).await?.unwrap_or_default();
                            Ok(AgentOutput::Interrupted {
                                approval_id,
                                kind: InterruptKind::PhaseGate {
                                    from_skill,
                                    to_skill: transition.next_skill,
                                    deliverable: transition.deliverable,
                                },
                            })
                        }
                        Ok(_) => Ok(AgentOutput::Done(text)),
                        Err(error) => Err(error),
                    }
                }
                other => other,
            }
        },
    )
    .await;
    let (next_state, pending, checkpoint, artifacts, checkpoint_id) = match output {
        Err(error) => (
            "failed",
            None,
            Some(json!({"error":error.to_string()})),
            Vec::new(),
            None,
        ),
        Ok(AgentOutput::Done(text)) => {
            if let Some(validator) = state.service.config.output_validator.as_ref() {
                match serde_json::from_str::<Value>(&text) {
                    Ok(data) => match (validator.validate)(&data) {
                        Ok(()) => (
                            "completed",
                            None,
                            None,
                            vec![
                                json!({"artifactId":Uuid::new_v4().to_string(),"parts":[{"data":data,"mediaType":validator.media_type}]}),
                            ],
                            None,
                        ),
                        Err(error) => (
                            "failed",
                            None,
                            Some(
                                json!({"error":format!("structured output validation failed: {error}")}),
                            ),
                            Vec::new(),
                            None,
                        ),
                    },
                    Err(error) => (
                        "failed",
                        None,
                        Some(
                            json!({"error":format!("structured output was not valid JSON: {error}")}),
                        ),
                        Vec::new(),
                        None,
                    ),
                }
            } else {
                (
                    "completed",
                    None,
                    None,
                    vec![json!({"artifactId":Uuid::new_v4().to_string(),"parts":[{"text":text}]})],
                    None,
                )
            }
        }
        Ok(AgentOutput::CheckpointResolved {
            payload, narrative, ..
        }) => (
            "completed",
            None,
            None,
            vec![
                json!({"artifactId":Uuid::new_v4().to_string(),"parts":[{"data":payload,"mediaType":"application/json"},{"text":narrative}]}),
            ],
            None,
        ),
        Ok(AgentOutput::Interrupted { approval_id, kind }) => {
            let native_claim = state
                .agent
                .a2a_interrupted_state(sid)
                .await
                .ok()
                .flatten()
                .and_then(|native| {
                    let (claim_principal, claim_task_id, native_claim_id, expires_at, _) =
                        native.a2a_execution_claim()?;
                    (claim_principal == principal
                        && claim_task_id == task_id
                        && native_claim_id == claim_id)
                        .then(|| expires_at.map(str::to_owned))
                });
            let expires_at = match native_claim {
                Some(expires_at) => expires_at,
                None => state.service.config.decision_ttl_seconds.map(|ttl| {
                    let expiry = chrono::Utc::now()
                        + chrono::Duration::seconds(ttl.min(i64::MAX as u64) as i64);
                    expiry.to_rfc3339()
                }),
            };
            let update = pending_approval_update(approval_id, &kind, expires_at.as_deref());
            (
                "input_required",
                update.pending_request,
                update.checkpoint,
                update.artifacts.unwrap_or_default(),
                update.checkpoint_id,
            )
        }
    };
    let final_update = TaskUpdate {
        state: Some(next_state.into()),
        checkpoint_id,
        checkpoint,
        pending_request: pending,
        artifacts: Some(artifacts),
        ..Default::default()
    };
    let updated = state
        .service
        .store
        .update(
            principal,
            task_id,
            Some("running"),
            None,
            final_update.clone(),
        )
        .await
        .map_err(store_error)?;
    if !updated {
        let current = state
            .service
            .store
            .get(principal, task_id)
            .await
            .map_err(store_error)?;
        if current
            .as_ref()
            .is_some_and(|task| task.state == "cancel_requested")
        {
            let committed = state
                .service
                .store
                .update(
                    principal,
                    task_id,
                    Some("cancel_requested"),
                    None,
                    final_update,
                )
                .await
                .map_err(store_error)?;
            if committed {
                return Ok(());
            }
        }
        return Err(RpcError::new(
            -32006,
            "Task changed while execution was in progress",
        ));
    }
    let _ = context_id;
    Ok(())
}

pub(super) fn pending_approval_update(
    approval_id: Uuid,
    kind: &InterruptKind,
    expires_at: Option<&str>,
) -> TaskUpdate {
    let (action, details, options, prompt) = interrupt_info(kind);
    let mut request = json!({"type":"approval.request","version":1,"requestId":approval_id.to_string(),"kind":action,"action":action,"prompt":prompt,"details":details,"options":options});
    if let Some(expires_at) = expires_at {
        request["expiresAt"] = json!(expires_at);
    }
    TaskUpdate {
        state: Some("input_required".into()),
        checkpoint_id: Some(approval_id.to_string()),
        checkpoint: Some(json!({"approvalId":approval_id,"kind":kind})),
        pending_request: Some(request),
        artifacts: Some(Vec::new()),
        ..Default::default()
    }
}

pub(super) fn recovered_native_approval(
    task: &A2aTask,
    state: &InterruptedState,
    from_skill: &str,
) -> Result<(Uuid, InterruptKind, Option<String>), &'static str> {
    let Some(expected_claim_id) = task.execution_claim_id.as_deref() else {
        return Err("task has no durable execution claim");
    };
    let Some((principal, task_id, claim_id, expires_at, _ttl_seconds)) =
        state.a2a_execution_claim()
    else {
        return Err("native approval checkpoint has no A2A execution identity");
    };
    if principal != task.principal || task_id != task.task_id || claim_id != expected_claim_id {
        return Err("native approval execution claim does not match the A2A task");
    }
    let expires_at = expires_at.map(str::to_owned);
    let native = state.clone().into_native_interrupt();
    let approval_id = Uuid::parse_str(native.approval_id_str())
        .map_err(|_| "native approval checkpoint has an invalid approval ID")?;
    let kind = match native {
        InterruptedState::PendingToolCall { kind_json, .. }
        | InterruptedState::PendingCheckpoint { kind_json, .. } => serde_json::from_str(&kind_json)
            .map_err(|_| "native approval checkpoint has an invalid interrupt kind")?,
        InterruptedState::PendingPhaseGate {
            transition_json, ..
        } => {
            let transition: crate::PhaseTransition = serde_json::from_str(&transition_json)
                .map_err(|_| "native phase gate has an invalid transition")?;
            InterruptKind::PhaseGate {
                from_skill: from_skill.to_owned(),
                to_skill: transition.next_skill,
                deliverable: transition.deliverable,
            }
        }
        InterruptedState::A2aExecution { .. } => unreachable!(),
    };
    Ok((approval_id, kind, expires_at))
}

fn interrupt_info(kind: &InterruptKind) -> (&'static str, Value, Vec<Value>, String) {
    match kind {
        InterruptKind::ToolApproval { tool_name, args } => (
            "tool_approval",
            json!({"toolName":tool_name,"arguments":args}),
            vec![
                json!({"id":"allow_once","label":"Allow once"}),
                json!({"id":"reject","label":"Reject"}),
                json!({"id":"modify","label":"Modify arguments","input":{"type":"object"}}),
            ],
            format!("Approve tool action: {tool_name}"),
        ),
        InterruptKind::PhaseGate {
            from_skill,
            to_skill,
            deliverable,
        } => (
            "phase_gate",
            json!({"fromSkill":from_skill,"toSkill":to_skill,"deliverable":deliverable}),
            vec![
                json!({"id":"allow_once","label":"Allow once"}),
                json!({"id":"reject","label":"Reject"}),
            ],
            format!("Approve transition to skill {to_skill}?"),
        ),
        InterruptKind::SkillCheckpoint {
            checkpoint_name,
            payload,
        } => (
            "skill_checkpoint",
            json!({"checkpointName":checkpoint_name,"payload":payload}),
            vec![
                json!({"id":"allow_once","label":"Allow once"}),
                json!({"id":"reject","label":"Reject"}),
            ],
            format!("Approve checkpoint {checkpoint_name}?"),
        ),
    }
}
