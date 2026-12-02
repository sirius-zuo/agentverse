use super::super::wire::{Message, Part};
use super::execution::run_task;
use super::{bad_params, store_error, task_value, A2aState, RpcError};
use agentverse_hitl::ApprovalDecision;
use agentverse_memory::a2a_task::{A2aMessage, ClaimResult, DecisionClaim, TaskUpdate};
use serde_json::{json, Value};
use uuid::Uuid;

pub(super) async fn send_message(
    state: &A2aState,
    principal: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let message_value = params
        .get("message")
        .cloned()
        .ok_or_else(|| bad_params("message is required"))?;
    let message: Message = serde_json::from_value(message_value.clone())
        .map_err(|_| bad_params("message must contain role and parts"))?;
    if message.role != "ROLE_USER" {
        return Err(bad_params("message role must be ROLE_USER"));
    }
    if message.parts.is_empty() {
        return Err(bad_params("message parts must not be empty"));
    }
    let msg_id = message
        .message_id
        .clone()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_params("message.messageId is required"))?;
    let body_identity =
        serde_json::to_string(&message_value).map_err(|_| bad_params("invalid message"))?;
    let supplied_task_id = message.task_id.clone().filter(|v| !v.is_empty());
    let context_id = message
        .context_id
        .clone()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let input = translate_input(&message.parts)?;
    let is_early = params
        .get("configuration")
        .and_then(|c| c.get("returnImmediately"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let is_replay;
    let accepted = if let Some(task_id) = supplied_task_id.as_ref() {
        let prior = state
            .service
            .store
            .get(principal, task_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| RpcError::new(-32001, "Task not found"))?;
        if message
            .context_id
            .as_deref()
            .is_some_and(|context| context != prior.context_id)
        {
            return Err(bad_params("message contextId does not match the task"));
        }
        let approval_reply = message
            .parts
            .iter()
            .find_map(|p| p.data.as_ref())
            .filter(|v| v.get("type").and_then(Value::as_str) == Some("approval.response"));
        if approval_reply.is_none()
            && prior
                .pending_request
                .as_ref()
                .is_some_and(|v| v.get("type").and_then(Value::as_str) == Some("approval.request"))
        {
            return Err(bad_params(
                "the task requires a typed approval.response for its pending request",
            ));
        }
        if let Some(reply) = approval_reply {
            let request_id = reply
                .get("requestId")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_params("approval.response.requestId is required"))?;
            let option_id = reply
                .get("optionId")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_params("approval.response.optionId is required"))?;
            let replay = state
                .service
                .store
                .lookup_applied_decision(principal, task_id, request_id, &msg_id, &body_identity)
                .await
                .map_err(store_error)?;
            if let Some(task) = replay {
                return Ok(json!({"task":task_value(&task, true)}));
            }
            let Some(pending) = prior.pending_request.as_ref() else {
                return Err(RpcError::new(
                    -32602,
                    "Decision request is stale or has not been applied",
                ));
            };
            if pending.get("requestId").and_then(Value::as_str) != Some(request_id) {
                return Err(RpcError::new(-32602, "Decision request is stale"));
            }
            if let Some(expires_at) = pending.get("expiresAt").and_then(Value::as_str) {
                let expired = chrono::DateTime::parse_from_rfc3339(expires_at)
                    .map(|expiry| expiry <= chrono::Utc::now())
                    .unwrap_or(true);
                if expired {
                    state
                        .service
                        .store
                        .update(
                            principal,
                            task_id,
                            Some("input_required"),
                            None,
                            TaskUpdate {
                                state: Some("failed".into()),
                                clear_pending_request: true,
                                ..Default::default()
                            },
                        )
                        .await
                        .map_err(store_error)?;
                    return Err(RpcError::new(-32602, "Decision request has expired"));
                }
            }
            let options = pending
                .get("options")
                .and_then(Value::as_array)
                .ok_or_else(|| bad_params("pending decision has no options"))?;
            if !options
                .iter()
                .any(|o| o.get("id").and_then(Value::as_str) == Some(option_id))
            {
                return Err(bad_params("optionId is not permitted for this request"));
            }
            if reply.get("version").and_then(Value::as_u64)
                != pending.get("version").and_then(Value::as_u64)
            {
                return Err(bad_params(
                    "approval.response version does not match the request",
                ));
            }
            if reply.as_object().is_some_and(|fields| {
                fields.keys().any(|key| {
                    ![
                        "type",
                        "version",
                        "requestId",
                        "optionId",
                        "value",
                        "reason",
                    ]
                    .contains(&key.as_str())
                })
            }) {
                return Err(bad_params("approval.response contains unsupported fields"));
            }
            if option_id == "modify" {
                let advertised = options.iter().any(|option| {
                    option.get("id").and_then(Value::as_str) == Some("modify")
                        && option.get("input").is_some()
                });
                let value = reply.get("value");
                if !advertised || !value.is_some_and(Value::is_object) {
                    return Err(bad_params(
                        "modify value does not match the advertised input",
                    ));
                }
            }
            let decision = approval_decision(
                option_id,
                reply.get("value").cloned(),
                reply.get("reason").and_then(Value::as_str),
            )?;
            let claim = DecisionClaim {
                principal: principal.to_owned(),
                task_id: task_id.clone(),
                request_id: request_id.to_owned(),
                message_id: msg_id.clone(),
                payload_identity: body_identity.clone(),
                decision: json!({"message":message_value,"approvalResponse":reply,"decision":decision}),
            };
            match state
                .service
                .store
                .claim_decision(claim)
                .await
                .map_err(store_error)?
            {
                ClaimResult::AlreadyApplied(_) => {
                    return Ok(
                        json!({"task":task_value(&state.service.store.get(principal,task_id).await.map_err(store_error)?.ok_or_else(||RpcError::new(-32001,"Task not found"))?, true)}),
                    )
                }
                ClaimResult::Claimed => {}
            }
            let task = state
                .service
                .store
                .get(principal, task_id)
                .await
                .map_err(store_error)?
                .ok_or_else(|| RpcError::new(-32001, "Task not found"))?;
            let session_id = task
                .session_id
                .clone()
                .ok_or_else(|| RpcError::new(-32603, "Task has no native session"))?;
            run_task(
                state,
                principal,
                task_id,
                &task.context_id,
                &session_id,
                input,
                Some((
                    Uuid::parse_str(request_id)
                        .map_err(|_| bad_params("requestId is not a UUID"))?,
                    decision,
                )),
            )
            .await?;
            return state
                .service
                .store
                .get(principal, task_id)
                .await
                .map_err(store_error)?
                .map(|t| json!({"task":task_value(&t, true)}))
                .ok_or_else(|| RpcError::new(-32001, "Task not found"));
        }
        let prior_message_count = prior.messages.len();
        let m = A2aMessage {
            principal: principal.to_owned(),
            message_id: msg_id,
            payload_identity: body_identity,
            task_id: task_id.clone(),
            context_id: context_id.clone(),
            session_id: prior.session_id.clone(),
            input: message_value,
        };
        let accepted = state.service.store.accept(m).await.map_err(store_error)?;
        is_replay = !accepted.is_new() && accepted.task().messages.len() == prior_message_count;
        accepted
    } else {
        let task_id = Uuid::new_v4().to_string();
        let m = A2aMessage {
            principal: principal.to_owned(),
            message_id: msg_id,
            payload_identity: body_identity,
            task_id,
            context_id: context_id.clone(),
            session_id: None,
            input: message_value,
        };
        let accepted = state.service.store.accept(m).await.map_err(store_error)?;
        is_replay = !accepted.is_new();
        accepted
    };
    let is_new = accepted.is_new();
    let task = accepted.task().clone();
    if is_replay {
        return Ok(json!({"task":task_value(&task, true)}));
    }
    if !is_new && task.state != "submitted" {
        return Ok(json!({"task":task_value(&task, true)}));
    }
    let session_id = if let Some(id) = task.session_id.clone() {
        id
    } else {
        let id = state
            .agent
            .create_session(principal)
            .await
            .map_err(|_| RpcError::new(-32603, "Could not create runtime session"))?
            .to_string();
        if !state
            .service
            .store
            .update(
                principal,
                &task.task_id,
                Some("submitted"),
                None,
                TaskUpdate {
                    session_id: Some(id.clone()),
                    ..Default::default()
                },
            )
            .await
            .map_err(store_error)?
        {
            return Err(RpcError::new(-32006, "Could not attach runtime session"));
        }
        id
    };
    if is_early {
        let spawned_state = state.clone();
        let spawned_principal = principal.to_owned();
        let tid = task.task_id.clone();
        let ctx = task.context_id.clone();
        let sid = session_id.clone();
        tokio::spawn(async move {
            let _ = run_task(
                &spawned_state,
                &spawned_principal,
                &tid,
                &ctx,
                &sid,
                input,
                None,
            )
            .await;
        });
        return state
            .service
            .store
            .get(principal, &task.task_id)
            .await
            .map_err(store_error)?
            .map(|t| json!({"task":task_value(&t, true)}))
            .ok_or_else(|| RpcError::new(-32001, "Task not found"));
    }
    run_task(
        state,
        principal,
        &task.task_id,
        &task.context_id,
        &session_id,
        input,
        None,
    )
    .await?;
    state
        .service
        .store
        .get(principal, &task.task_id)
        .await
        .map_err(store_error)?
        .map(|t| json!({"task":task_value(&t, true)}))
        .ok_or_else(|| RpcError::new(-32001, "Task not found"))
}

pub(super) fn translate_input(parts: &[Part]) -> Result<String, RpcError> {
    let mut chunks = Vec::new();
    for part in parts {
        if let Some(text) = &part.text {
            if part
                .media_type
                .as_deref()
                .is_some_and(|media| media != "text/plain")
            {
                return Err(RpcError::new(
                    -32005,
                    "The text media type is not supported",
                ));
            }
            chunks.push(text.clone());
        } else if let Some(data) = &part.data {
            if part
                .media_type
                .as_deref()
                .is_some_and(|media| media != "application/json")
            {
                return Err(RpcError::new(
                    -32005,
                    "The data media type is not supported",
                ));
            }
            chunks.push(
                serde_json::to_string(data)
                    .map_err(|_| bad_params("data part could not be serialized"))?,
            );
        } else if part.file.is_some() {
            return Err(RpcError::new(
                -32005,
                "File parts are not supported by this agent",
            ));
        }
    }
    if chunks.is_empty() {
        return Err(bad_params("message must contain text or data parts"));
    }
    Ok(chunks.join("\n"))
}

fn approval_decision(
    option: &str,
    value: Option<Value>,
    reason: Option<&str>,
) -> Result<ApprovalDecision, RpcError> {
    match option {
        "allow_once" => Ok(ApprovalDecision::Approved),
        "reject" => Ok(ApprovalDecision::Rejected {
            reason: reason.unwrap_or("Rejected by caller").to_owned(),
        }),
        "modify" => Ok(ApprovalDecision::Modified {
            new_args: value.ok_or_else(|| bad_params("modify requires a JSON value"))?,
        }),
        _ => Err(bad_params("unsupported decision option")),
    }
}
