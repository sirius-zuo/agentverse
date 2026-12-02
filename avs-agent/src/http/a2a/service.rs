use super::wire::{state_name, Artifact, Message, Part};
use crate::{Agent, AgentOutput};
use agentverse_hitl::{ApprovalDecision, InterruptKind};
use agentverse_memory::a2a_task::{
    A2aMessage, A2aTask, A2aTaskStore, A2aTaskStoreError, ClaimResult, DecisionClaim,
    TaskListQuery, TaskUpdate,
};
use agentverse_memory::session::{with_a2a_execution, A2aExecutionContext, InterruptedState};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

pub type A2aOutputValidation = dyn Fn(&Value) -> Result<(), String> + Send + Sync;

pub struct A2aOutputValidator {
    pub media_type: String,
    pub validate: Arc<A2aOutputValidation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct A2aSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_modes: Vec<String>,
}

pub struct A2aConfig {
    pub name: String,
    pub description: String,
    pub version: String,
    pub endpoint: String,
    pub public_skills: Vec<A2aSkill>,
    pub default_input_modes: Vec<String>,
    pub default_output_modes: Vec<String>,
    /// Stable service identity. It is never derived from the bearer secret.
    pub principal: String,
    pub output_validator: Option<A2aOutputValidator>,
    /// Fallback expiry for A2A gate requests when the native runtime provides
    /// no expiry in its interrupt result.
    pub decision_ttl_seconds: Option<u64>,
}

#[derive(Clone)]
pub struct A2aService {
    pub config: Arc<A2aConfig>,
    pub store: Arc<dyn A2aTaskStore>,
}

#[derive(Clone)]
struct A2aState {
    agent: Arc<Agent>,
    service: A2aService,
}

#[derive(Deserialize)]
struct RpcRequest {
    jsonrpc: String,
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

fn bearer_security_declarations() -> (Value, Value) {
    (
        json!({"BearerAuth":{"httpAuthSecurityScheme":{"scheme":"Bearer"}}}),
        json!([{"schemes":{"BearerAuth":{"list":[]}}}]),
    )
}

async fn a2a_card(State(state): State<A2aState>) -> impl IntoResponse {
    let c = &state.service.config;
    let bearer = std::env::var("API_KEY")
        .map(|k| !k.trim().is_empty())
        .unwrap_or(false);
    let mut card = json!({
        "name": c.name,
        "description": c.description,
        "version": c.version,
        "supportedInterfaces": [{"url":c.endpoint,"protocolBinding":"JSONRPC","protocolVersion":"1.0"}],
        "capabilities": {"streaming":false,"pushNotifications":false},
        "defaultInputModes": c.default_input_modes,
        "defaultOutputModes": c.default_output_modes,
        "skills": c.public_skills,
    });
    if bearer {
        let (schemes, requirements) = bearer_security_declarations();
        card["securitySchemes"] = schemes;
        card["securityRequirements"] = requirements;
    }
    (StatusCode::OK, Json(card))
}

async fn a2a_rpc(
    State(state): State<A2aState>,
    headers: HeaderMap,
    Json(request): Json<RpcRequest>,
) -> impl IntoResponse {
    if request.jsonrpc != "2.0" {
        return rpc_error(request.id, -32600, "Invalid Request", None);
    }
    if headers.get("A2A-Version").and_then(|v| v.to_str().ok()) != Some("1.0") {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"jsonrpc":"2.0","id":request.id,"error":{"code":-32009,"message":"Unsupported A2A version; supported version is 1.0"}}),
            ),
        );
    }
    let principal = if std::env::var("API_KEY")
        .map(|k| !k.trim().is_empty())
        .unwrap_or(false)
    {
        state.service.config.principal.clone()
    } else {
        "local".to_owned()
    };
    let result = match request.method.as_str() {
        "SendMessage" => send_message(&state, &principal, request.params).await,
        "GetTask" => get_task(&state, &principal, request.params).await,
        "ListTasks" => list_tasks(&state, &principal, request.params).await,
        "CancelTask" => cancel_task(&state, &principal, request.params).await,
        "SendStreamingMessage"
        | "SubscribeToTask"
        | "CreateTaskPushNotificationConfig"
        | "GetTaskPushNotificationConfig"
        | "ListTaskPushNotificationConfigs"
        | "DeleteTaskPushNotificationConfig"
        | "GetExtendedAgentCard" => Err(RpcError::new(-32004, "Unsupported operation")),
        _ => Err(RpcError::new(-32601, "Method not found")),
    };
    match result {
        Ok(value) => (
            StatusCode::OK,
            Json(json!({"jsonrpc":"2.0","id":request.id,"result":value})),
        ),
        Err(error) => (
            StatusCode::OK,
            Json(json!({"jsonrpc":"2.0","id":request.id,"error":error.json()})),
        ),
    }
}

#[derive(Debug)]
struct RpcError {
    code: i32,
    message: String,
    data: Option<Value>,
}
impl RpcError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
    fn json(self) -> Value {
        let mut e = json!({"code":self.code,"message":self.message});
        if let Some(data) = self.data {
            e["data"] = data;
        }
        e
    }
}
fn rpc_error(
    id: Value,
    code: i32,
    message: &str,
    data: Option<Value>,
) -> (StatusCode, Json<Value>) {
    let mut error = json!({"code":code,"message":message});
    if let Some(data) = data {
        error["data"] = data;
    }
    (
        StatusCode::OK,
        Json(json!({"jsonrpc":"2.0","id":id,"error":error})),
    )
}
fn store_error(error: A2aTaskStoreError) -> RpcError {
    match error {
        A2aTaskStoreError::NotFound => RpcError::new(-32001, "Task not found"),
        A2aTaskStoreError::MessageConflict | A2aTaskStoreError::ClaimConflict => {
            RpcError::new(-32602, "Message or decision conflicts with a prior request")
        }
        A2aTaskStoreError::PreconditionFailed => {
            RpcError::new(-32004, "Task is not in a state that accepts this operation")
        }
        A2aTaskStoreError::Database(_) => RpcError::new(-32603, "Internal error"),
    }
}
fn bad_params(message: &str) -> RpcError {
    RpcError::new(-32602, message)
}

fn task_value(task: &A2aTask, include_artifacts: bool) -> Value {
    let status_message = task.pending_request.as_ref().map(|request| {
        let text = request.get("prompt").and_then(Value::as_str).unwrap_or("Input required");
        json!({"messageId":task.checkpoint_id,"role":"ROLE_AGENT","parts":[{"text":text},{"data":request,"mediaType":"application/json"}],"taskId":task.task_id,"contextId":task.context_id})
    });
    let mut status = json!({"state":state_name(&task.state),"timestamp":chrono::DateTime::from_timestamp_micros(task.updated_at).unwrap_or_else(chrono::Utc::now).to_rfc3339()});
    if let Some(message) = status_message {
        status["message"] = message;
    }
    let artifacts = if include_artifacts {
        task.artifacts
            .iter()
            .filter_map(|v| serde_json::from_value::<Artifact>(v.clone()).ok())
            .map(|a| serde_json::to_value(a).unwrap_or(Value::Null))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let history = task
        .messages
        .iter()
        .filter_map(|v| serde_json::from_value::<Message>(v.clone()).ok())
        .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
        .collect::<Vec<_>>();
    let mut output =
        json!({"id":task.task_id,"contextId":task.context_id,"status":status,"history":history});
    if include_artifacts {
        output["artifacts"] = json!(artifacts);
    }
    if task.state == "cancel_requested" {
        output["metadata"] = json!({"cancellationRequested":true});
    }
    if task.state == "failed" {
        if let Some(error) = task.checkpoint.as_ref().and_then(|c| c.get("error")) {
            output["status"]["message"] = json!({"role":"ROLE_AGENT","parts":[{"text":error.as_str().unwrap_or("Task failed")}],"taskId":task.task_id,"contextId":task.context_id});
        }
    }
    output
}

async fn send_message(state: &A2aState, principal: &str, params: Value) -> Result<Value, RpcError> {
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

fn translate_input(parts: &[Part]) -> Result<String, RpcError> {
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

async fn run_task(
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

fn pending_approval_update(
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

fn recovered_native_approval(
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

async fn get_task(state: &A2aState, principal: &str, params: Value) -> Result<Value, RpcError> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_params("id is required"))?;
    state
        .service
        .store
        .get(principal, id)
        .await
        .map_err(store_error)?
        .map(|t| task_value(&t, true))
        .ok_or_else(|| RpcError::new(-32001, "Task not found"))
}

fn parse_task_state(value: &str) -> Result<String, RpcError> {
    match value {
        "TASK_STATE_SUBMITTED" => Ok("submitted".into()),
        "TASK_STATE_WORKING" => Ok("running".into()),
        "TASK_STATE_INPUT_REQUIRED" => Ok("input_required".into()),
        "TASK_STATE_COMPLETED" => Ok("completed".into()),
        "TASK_STATE_CANCELED" => Ok("canceled".into()),
        "TASK_STATE_FAILED" => Ok("failed".into()),
        "TASK_STATE_REJECTED" => Ok("rejected".into()),
        "TASK_STATE_AUTH_REQUIRED" => Ok("auth_required".into()),
        _ => Err(bad_params("status is not a recognized task state")),
    }
}

async fn list_tasks(state: &A2aState, principal: &str, params: Value) -> Result<Value, RpcError> {
    let limit = params
        .get("pageSize")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100) as u32;
    let context_id = params
        .get("contextId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let task_state = params
        .get("status")
        .and_then(Value::as_str)
        .map(parse_task_state)
        .transpose()?;
    let include_artifacts = params
        .get("includeArtifacts")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let before = params
        .get("pageToken")
        .and_then(Value::as_str)
        .map(|token| {
            let (ts, id) = token
                .split_once('|')
                .ok_or_else(|| bad_params("invalid pageToken"))?;
            Ok((
                ts.parse().map_err(|_| bad_params("invalid pageToken"))?,
                id.to_owned(),
            ))
        })
        .transpose()?;
    let page = state
        .service
        .store
        .list(
            principal,
            TaskListQuery {
                limit,
                before,
                context_id,
                state: task_state,
            },
        )
        .await
        .map_err(store_error)?;
    let tasks = page
        .tasks
        .iter()
        .map(|task| task_value(task, include_artifacts))
        .collect::<Vec<_>>();
    let token = page.next.map(|(ts, id)| format!("{ts}|{id}"));
    let response = json!({"tasks":tasks,"totalSize":page.total_size,"pageSize":limit,"nextPageToken":token.unwrap_or_default()});
    Ok(response)
}
async fn cancel_task(state: &A2aState, principal: &str, params: Value) -> Result<Value, RpcError> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_params("id is required"))?;
    let prior = state
        .service
        .store
        .get(principal, id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| RpcError::new(-32001, "Task not found"))?;
    if matches!(
        prior.state.as_str(),
        "completed" | "failed" | "canceled" | "rejected"
    ) {
        return Err(RpcError::new(
            -32002,
            "Task is terminal and cannot be canceled",
        ));
    }
    let task = state
        .service
        .store
        .cancel(principal, id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| RpcError::new(-32001, "Task not found"))?;
    if !matches!(task.state.as_str(), "canceled" | "cancel_requested") {
        return Err(RpcError::new(
            -32002,
            "Task is terminal and cannot be canceled",
        ));
    }
    Ok(task_value(&task, true))
}

async fn recover_tasks(state: A2aState, started_at: i64) {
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

pub(crate) fn rpc_router(agent: Arc<Agent>, service: A2aService) -> axum::Router {
    let state = A2aState { agent, service };
    let started_at = chrono::Utc::now().timestamp_micros();
    tokio::spawn(recover_tasks(state.clone(), started_at));
    axum::Router::new()
        .route("/.well-known/agent-card.json", axum::routing::get(a2a_card))
        .route("/a2a", axum::routing::post(a2a_rpc))
        .with_state(state)
}

#[cfg(test)]
mod a2a_wire_shape_tests {
    use super::bearer_security_declarations;
    use serde_json::json;

    #[test]
    fn bearer_card_uses_a2a_security_scheme_oneof_and_requirement_shape() {
        let (schemes, requirements) = bearer_security_declarations();
        assert_eq!(
            schemes,
            json!({"BearerAuth":{"httpAuthSecurityScheme":{"scheme":"Bearer"}}})
        );
        assert_eq!(
            requirements,
            json!([{"schemes":{"BearerAuth":{"list":[]}}}])
        );
    }
}
