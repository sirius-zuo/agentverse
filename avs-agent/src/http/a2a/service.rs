mod dispatch;
mod execution;
mod recovery;

use self::{dispatch::send_message, recovery::recover_tasks};
use super::wire::{state_name, Artifact, Message};
use crate::Agent;
use agentverse_memory::a2a_task::{A2aTask, A2aTaskStore, A2aTaskStoreError, TaskListQuery};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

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
