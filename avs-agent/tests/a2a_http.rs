use agentverse::{Config, LlmRunner, PromptRegistry, RunStrategy, StrategyOutcome};
use agentverse_agent::{A2aConfig, A2aOutputValidator, A2aSkill, Agent};
use agentverse_hitl::InterruptKind;
use agentverse_memory::a2a_task::{A2aMessage, A2aTaskStore, DecisionClaim, SqliteA2aTaskStore};
use agentverse_session::SqliteSessionMemory;
use agentverse_session::{InterruptedState, SessionMemory};
use agentverse_skill::{SkillConfig, SkillMode};
use agentverse_tools::ToolRegistry;
use async_trait::async_trait;
use axum::{body::Body, http::Request};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tower::ServiceExt;

struct InterruptTwice {
    calls: AtomicUsize,
    kind: InterruptKind,
}
#[async_trait]
impl RunStrategy for InterruptTwice {
    async fn run(
        &self,
        messages: Vec<agentverse::memory::Message>,
    ) -> Result<StrategyOutcome, agentverse::AgentError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < 2 {
            Ok(StrategyOutcome::Interrupted(
                agentverse::hitl::HitlInterrupt {
                    approval_id: uuid::Uuid::new_v4(),
                    kind_json: serde_json::to_string(&self.kind).unwrap(),
                    history: messages,
                    pending_calls: vec![],
                    active_tool_names: vec![],
                },
            ))
        } else {
            Ok(StrategyOutcome::Done("done after second approval".into()))
        }
    }
}

struct Deterministic;
#[async_trait]
impl RunStrategy for Deterministic {
    async fn run(
        &self,
        messages: Vec<agentverse::memory::Message>,
    ) -> Result<StrategyOutcome, agentverse::AgentError> {
        let text = messages
            .last()
            .map(|m| {
                format!(
                    "reply: {}",
                    m.content
                        .iter()
                        .map(|b| format!("{b:?}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            })
            .unwrap_or_default();
        Ok(StrategyOutcome::Done(text))
    }
}

struct InterruptOnce {
    calls: AtomicUsize,
    kind: InterruptKind,
}
#[async_trait]
impl RunStrategy for InterruptOnce {
    async fn run(
        &self,
        messages: Vec<agentverse::memory::Message>,
    ) -> Result<StrategyOutcome, agentverse::AgentError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let approval_id = uuid::Uuid::new_v4();
            Ok(StrategyOutcome::Interrupted(
                agentverse::hitl::HitlInterrupt {
                    approval_id,
                    kind_json: serde_json::to_string(&self.kind).unwrap(),
                    history: messages,
                    pending_calls: vec![],
                    active_tool_names: vec![],
                },
            ))
        } else {
            Ok(StrategyOutcome::Done("resumed after approval".into()))
        }
    }
}

struct CountingDone(Arc<AtomicUsize>);
#[async_trait]
impl RunStrategy for CountingDone {
    async fn run(
        &self,
        _messages: Vec<agentverse::memory::Message>,
    ) -> Result<StrategyOutcome, agentverse::AgentError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(StrategyOutcome::Done("resumed once".into()))
    }
}

fn tool_gate_strategy() -> Arc<dyn RunStrategy> {
    Arc::new(InterruptOnce {
        calls: AtomicUsize::new(0),
        kind: InterruptKind::ToolApproval {
            tool_name: "demo_tool".into(),
            args: json!({"path":"report.txt"}),
        },
    })
}

fn checkpoint_gate_strategy() -> Arc<dyn RunStrategy> {
    Arc::new(InterruptOnce {
        calls: AtomicUsize::new(0),
        kind: InterruptKind::SkillCheckpoint {
            checkpoint_name: "before_publish".into(),
            payload: json!({"recordId":"rec-7","approved":true}),
        },
    })
}

async fn app() -> axum::Router {
    app_with(
        "sqlite::memory:",
        "sqlite::memory:",
        Arc::new(Deterministic),
        None,
    )
    .await
}

async fn app_with(
    tasks_url: &str,
    sessions_url: &str,
    strategy: Arc<dyn RunStrategy>,
    decision_ttl_seconds: Option<u64>,
) -> axum::Router {
    let runner = Arc::new(
        LlmRunner::from_config(Config {
            provider: agentverse::ProviderConfig::openai(
                "test",
                "test",
                Some("http://127.0.0.1:1/v1".into()),
            ),
            max_messages: 10,
            tools: vec![],
            prompts_dir: None,
            system_prompt: None,
        })
        .unwrap(),
    );
    let tools = ToolRegistry::new();
    let prompts = Arc::new(PromptRegistry::new());
    let sessions = Arc::new(SqliteSessionMemory::new(sessions_url).await.unwrap());
    let tasks = Arc::new(SqliteA2aTaskStore::new(tasks_url).await.unwrap());
    let config = A2aConfig {
        name: "Test agent".into(),
        description: "deterministic test agent".into(),
        version: "1.0.0".into(),
        endpoint: "http://localhost/a2a".into(),
        public_skills: vec![A2aSkill {
            id: "echo".into(),
            name: "Echo".into(),
            description: "Echoes input".into(),
            tags: vec!["test".into()],
            input_modes: vec![],
            output_modes: vec![],
        }],
        default_input_modes: vec!["text/plain".into(), "application/json".into()],
        default_output_modes: vec!["text/plain".into(), "application/json".into()],
        principal: "deployment".into(),
        output_validator: None,
        decision_ttl_seconds,
    };
    let agent = Agent::builder(runner, tools, prompts, sessions, strategy)
        .with_a2a(config, tasks)
        .build();
    agentverse_agent::http::build_router(agent)
}

async fn app_with_phase_gated_skills(skill_dir: &std::path::Path) -> axum::Router {
    let runner = Arc::new(
        LlmRunner::from_config(Config {
            provider: agentverse::ProviderConfig::openai(
                "test",
                "test",
                Some("http://127.0.0.1:1/v1".into()),
            ),
            max_messages: 10,
            tools: vec![],
            prompts_dir: None,
            system_prompt: None,
        })
        .unwrap(),
    );
    let tools = ToolRegistry::new();
    let prompts = Arc::new(PromptRegistry::new());
    let sessions = Arc::new(SqliteSessionMemory::new("sqlite::memory:").await.unwrap());
    let tasks = Arc::new(SqliteA2aTaskStore::new("sqlite::memory:").await.unwrap());
    let strategy = Arc::new(PhaseTransitionStrategy) as Arc<dyn RunStrategy>;
    let skills = SkillConfig::load(skill_dir, SkillMode::Open).unwrap();
    let config = A2aConfig {
        name: "Phase gate agent".into(),
        description: "phase gate test".into(),
        version: "1.0.0".into(),
        endpoint: "http://localhost/a2a".into(),
        public_skills: vec![],
        default_input_modes: vec!["text/plain".into()],
        default_output_modes: vec!["text/plain".into()],
        principal: "deployment".into(),
        output_validator: None,
        decision_ttl_seconds: None,
    };
    let agent = Agent::builder(runner, tools, prompts, sessions, strategy)
        .with_skills(skills)
        .with_a2a(config, tasks)
        .build();
    agentverse_agent::http::build_router(agent)
}

struct PhaseTransitionStrategy;
#[async_trait]
impl RunStrategy for PhaseTransitionStrategy {
    async fn run(
        &self,
        _messages: Vec<agentverse::memory::Message>,
    ) -> Result<StrategyOutcome, agentverse::AgentError> {
        Ok(StrategyOutcome::Done(
            "Extracted data.\n\nNEXT_SKILL: skill-b\nSUMMARY: Found the required records.".into(),
        ))
    }
}

struct JsonOutputStrategy;
#[async_trait]
impl RunStrategy for JsonOutputStrategy {
    async fn run(
        &self,
        _messages: Vec<agentverse::memory::Message>,
    ) -> Result<StrategyOutcome, agentverse::AgentError> {
        Ok(StrategyOutcome::Done(r#"{"answer":"structured"}"#.into()))
    }
}

async fn app_with_structured_output() -> axum::Router {
    let runner = Arc::new(
        LlmRunner::from_config(Config {
            provider: agentverse::ProviderConfig::openai(
                "test",
                "test",
                Some("http://127.0.0.1:1/v1".into()),
            ),
            max_messages: 10,
            tools: vec![],
            prompts_dir: None,
            system_prompt: None,
        })
        .unwrap(),
    );
    let tools = ToolRegistry::new();
    let prompts = Arc::new(PromptRegistry::new());
    let sessions = Arc::new(SqliteSessionMemory::new("sqlite::memory:").await.unwrap());
    let tasks = Arc::new(SqliteA2aTaskStore::new("sqlite::memory:").await.unwrap());
    let config = A2aConfig {
        name: "Structured agent".into(),
        description: "structured output test".into(),
        version: "1.0.0".into(),
        endpoint: "http://localhost/a2a".into(),
        public_skills: vec![],
        default_input_modes: vec!["text/plain".into()],
        default_output_modes: vec!["application/json".into()],
        principal: "deployment".into(),
        decision_ttl_seconds: None,
        output_validator: Some(A2aOutputValidator {
            media_type: "application/json".into(),
            validate: Arc::new(|value| {
                if value.get("answer").and_then(Value::as_str) == Some("structured") {
                    Ok(())
                } else {
                    Err("answer must be structured".into())
                }
            }),
        }),
    };
    let agent = Agent::builder(
        runner,
        tools,
        prompts,
        sessions,
        Arc::new(JsonOutputStrategy),
    )
    .with_a2a(config, tasks)
    .build();
    agentverse_agent::http::build_router(agent)
}

async fn call(
    app: axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    version: Option<&str>,
) -> (axum::http::StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(v) = version {
        req = req.header("A2A-Version", v);
    }
    let req = if let Some(body) = body {
        req = req.header("content-type", "application/json");
        req.body(Body::from(body.to_string())).unwrap()
    } else {
        req.body(Body::empty()).unwrap()
    };
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1_000_000)
        .await
        .unwrap();
    (
        status,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        },
    )
}

fn rpc(id: i32, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

#[tokio::test]
async fn card_and_sync_send_use_a2a_10_json_rpc() {
    let app = app().await;
    let (status, card) = call(
        app.clone(),
        "GET",
        "/.well-known/agent-card.json",
        None,
        None,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(card["name"], "Test agent");
    assert_eq!(card["supportedInterfaces"][0]["protocolBinding"], "JSONRPC");
    assert_eq!(card["supportedInterfaces"][0]["protocolVersion"], "1.0");
    let request = rpc(
        1,
        "SendMessage",
        json!({"message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hello"}]},"configuration":{"returnImmediately":false}}),
    );
    let (status, response) = call(app, "POST", "/a2a", Some(request), Some("1.0")).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert!(response["result"]["task"].is_object(), "{response}");
    assert_eq!(
        response["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    assert!(
        response["result"]["task"]["artifacts"][0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("hello")
    );
}

#[tokio::test]
async fn application_validated_json_output_uses_a2a_data_part() {
    let app = app_with_structured_output().await;
    let (_,response)=call(app,"POST","/a2a",Some(rpc(50,"SendMessage",json!({"message":{"messageId":"structured","role":"ROLE_USER","parts":[{"text":"return structured data"}]}}))),Some("1.0")).await;
    assert_eq!(
        response["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    assert_eq!(
        response["result"]["task"]["artifacts"][0]["parts"][0]["data"],
        json!({"answer":"structured"})
    );
    assert_eq!(
        response["result"]["task"]["artifacts"][0]["parts"][0]["mediaType"],
        "application/json"
    );
}

#[tokio::test]
async fn early_return_can_be_polled_and_task_lists_are_scoped() {
    let app = app().await;
    let request = rpc(
        2,
        "SendMessage",
        json!({"message":{"messageId":"m2","role":"ROLE_USER","parts":[{"text":"hello"}]},"configuration":{"returnImmediately":true}}),
    );
    let (_, response) = call(app.clone(), "POST", "/a2a", Some(request), Some("1.0")).await;
    let task = response["result"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut response = Value::Null;
    for i in 0..100 {
        let (status, current) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(3, "GetTask", json!({"id":task}))),
            Some("1.0"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        response = current;
        if response["result"]["status"]["state"] == "TASK_STATE_COMPLETED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
        assert!(i < 99, "early return did not settle: {response}");
    }
    assert_eq!(
        response["result"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let (_, listed) = call(
        app,
        "POST",
        "/a2a",
        Some(rpc(4, "ListTasks", json!({}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(listed["result"]["tasks"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn protocol_errors_duplicate_receipts_and_unknown_task_ownership() {
    let app = app().await;
    for path in [
        "/aether/invoke",
        "/aether/resume",
        "/v1/aether/invoke",
        "/v1/aether/resume",
    ] {
        let (status, _) = call(app.clone(), "POST", path, Some(json!({})), None).await;
        assert_eq!(
            status,
            axum::http::StatusCode::NOT_FOUND,
            "legacy route still served: {path}"
        );
    }
    let (version_status, wrong_version) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(5, "GetTask", json!({"id":"missing"}))),
        Some("0.3"),
    )
    .await;
    assert_eq!(wrong_version["error"]["code"], -32009);
    assert_eq!(version_status, axum::http::StatusCode::BAD_REQUEST);
    let (_, unsupported) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(6, "SubscribeToTask", json!({"id":"missing"}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(unsupported["error"]["code"], -32004);
    let request = rpc(
        7,
        "SendMessage",
        json!({"message":{"messageId":"same-id","role":"ROLE_USER","parts":[{"text":"same body"}]}}),
    );
    let (_, first) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(request.clone()),
        Some("1.0"),
    )
    .await;
    let (_, duplicate) = call(app.clone(), "POST", "/a2a", Some(request), Some("1.0")).await;
    assert_eq!(
        first["result"]["task"]["id"],
        duplicate["result"]["task"]["id"]
    );
    let task_id = first["result"]["task"]["id"].as_str().unwrap();
    let (_, foreign) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(
            8,
            "GetTask",
            json!({"id":format!("{task_id}-other-principal")}),
        )),
        Some("1.0"),
    )
    .await;
    assert_eq!(foreign["error"]["code"], -32001);
    let (_, terminal_cancel) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(13, "CancelTask", json!({"id":task_id}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(terminal_cancel["error"]["code"], -32002);
    let malformed = rpc(
        9,
        "SendMessage",
        json!({"message":{"messageId":"bad-decision","taskId":task_id,"contextId":first["result"]["task"]["contextId"],"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"optionId":"allow_once"}}]}}),
    );
    let (_, malformed) = call(app, "POST", "/a2a", Some(malformed), Some("1.0")).await;
    assert_eq!(malformed["error"]["code"], -32602);
}

#[tokio::test]
async fn typed_approval_is_request_scoped_and_replayed_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let app = app_with(&tasks, &sessions, tool_gate_strategy(), Some(3600)).await;
    let (_,waiting)=call(app.clone(),"POST","/a2a",Some(rpc(10,"SendMessage",json!({"message":{"messageId":"gate-start","role":"ROLE_USER","parts":[{"text":"perform gated action"}]}}))),Some("1.0")).await;
    let task = waiting["result"]["task"]["id"].as_str().unwrap().to_owned();
    let request = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(
        waiting["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    assert_eq!(request["type"], "approval.request");
    assert_eq!(request["requestId"].as_str().unwrap().len(), 36);
    assert_eq!(request["action"], "tool_approval");
    assert!(request["options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["id"] == "allow_once"));
    assert!(request["options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["id"] == "modify"));
    let persisted_task = SqliteA2aTaskStore::new(&tasks)
        .await
        .unwrap()
        .get("local", &task)
        .await
        .unwrap()
        .unwrap();
    let session_id = uuid::Uuid::parse_str(persisted_task.session_id.as_deref().unwrap()).unwrap();
    let sessions_store = SqliteSessionMemory::new(&sessions).await.unwrap();
    let native_json = sessions_store
        .get_interrupted_state(session_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !sessions_store
            .set_interrupted_state_if_empty(session_id, "replacement")
            .await
            .unwrap(),
        "a pending native approval cannot be replaced by another A2A claim"
    );
    assert_eq!(
        sessions_store
            .get_interrupted_state(session_id)
            .await
            .unwrap()
            .as_deref(),
        Some(native_json.as_str()),
    );
    let native: InterruptedState = serde_json::from_str(&native_json).unwrap();
    let (claim_principal, claim_task_id, claim_id, claim_expiry, _) = native
        .a2a_execution_claim()
        .expect("native prompt is claim-bound");
    assert_eq!(claim_principal, persisted_task.principal);
    assert_eq!(claim_task_id, persisted_task.task_id);
    assert!(uuid::Uuid::parse_str(claim_id).is_ok());
    assert_eq!(persisted_task.state, "input_required");
    assert_eq!(
        native.approval_id_str(),
        request["requestId"].as_str().unwrap()
    );
    assert_eq!(claim_expiry, request["expiresAt"].as_str());
    let context = waiting["result"]["task"]["contextId"].clone();
    let request_id = request["requestId"].clone();
    let bad_context = rpc(
        111,
        "SendMessage",
        json!({"message":{"messageId":"bad-context","taskId":task,"contextId":"other-context","role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request_id,"optionId":"allow_once"}}]}}),
    );
    let (_, bad_context) = call(app.clone(), "POST", "/a2a", Some(bad_context), Some("1.0")).await;
    assert_eq!(bad_context["error"]["code"], -32602);
    let bad_version = rpc(
        112,
        "SendMessage",
        json!({"message":{"messageId":"bad-version","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":2,"requestId":request_id,"optionId":"allow_once"}}]}}),
    );
    let (_, bad_version) = call(app.clone(), "POST", "/a2a", Some(bad_version), Some("1.0")).await;
    assert_eq!(bad_version["error"]["code"], -32602);
    drop(app);
    let app = app_with(&tasks, &sessions, Arc::new(Deterministic), None).await;
    let decision = rpc(
        11,
        "SendMessage",
        json!({"message":{"messageId":"decision-1","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request_id,"optionId":"allow_once"}}]}}),
    );
    let (_, completed) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(decision.clone()),
        Some("1.0"),
    )
    .await;
    assert_eq!(
        completed["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let (_, replayed) = call(app.clone(), "POST", "/a2a", Some(decision), Some("1.0")).await;
    assert_eq!(replayed["result"]["task"]["id"], task);
    let stale = rpc(
        12,
        "SendMessage",
        json!({"message":{"messageId":"stale-decision","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":"stale-request","optionId":"allow_once"}}]}}),
    );
    let (_, stale) = call(app, "POST", "/a2a", Some(stale), Some("1.0")).await;
    assert_eq!(stale["error"]["code"], -32602);
}

#[tokio::test]
async fn expired_gate_is_rejected_after_store_restart() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let app = app_with(&tasks, &sessions, tool_gate_strategy(), Some(0)).await;
    let (_,waiting)=call(app.clone(),"POST","/a2a",Some(rpc(20,"SendMessage",json!({"message":{"messageId":"exp-start","role":"ROLE_USER","parts":[{"text":"gated"}]}}))),Some("1.0")).await;
    let task = waiting["result"]["task"]["id"].as_str().unwrap().to_owned();
    let context = waiting["result"]["task"]["contextId"].clone();
    let request_id =
        waiting["result"]["task"]["status"]["message"]["parts"][1]["data"]["requestId"].clone();
    drop(app);
    let app = app_with(&tasks, &sessions, Arc::new(Deterministic), Some(0)).await;
    let expired = rpc(
        21,
        "SendMessage",
        json!({"message":{"messageId":"expired-decision","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request_id,"optionId":"allow_once"}}]}}),
    );
    let (_, response) = call(app.clone(), "POST", "/a2a", Some(expired), Some("1.0")).await;
    assert_eq!(response["error"]["message"], "Decision request has expired");
    let (_, current) = call(
        app,
        "POST",
        "/a2a",
        Some(rpc(22, "GetTask", json!({"id":task}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(current["result"]["status"]["state"], "TASK_STATE_FAILED");
}

#[tokio::test]
async fn phase_gate_uses_native_phase_checkpoint_and_typed_decision() {
    let dir = tempfile::tempdir().unwrap();
    for (name, phase_gate) in [("skill-a", true), ("skill-b", false)] {
        let path = dir.path().join("system").join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name}\nagentverse:\n  tools: []\n  phase_gate: {phase_gate}\n---\nTest skill.\n"),
        ).unwrap();
    }
    let app = app_with_phase_gated_skills(dir.path()).await;
    let (_, waiting) = call(app.clone(), "POST", "/a2a", Some(rpc(30,"SendMessage",json!({"message":{"messageId":"phase-start","role":"ROLE_USER","parts":[{"text":"skill-a"}]}}))), Some("1.0")).await;
    assert_eq!(
        waiting["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    let task = waiting["result"]["task"]["id"].clone();
    let context = waiting["result"]["task"]["contextId"].clone();
    let request = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(request["action"], "phase_gate");
    assert_eq!(request["details"]["fromSkill"], "skill-a");
    assert_eq!(request["details"]["toSkill"], "skill-b");
    assert!(request["options"]
        .as_array()
        .unwrap()
        .iter()
        .all(|o| o["id"] != "modify"));
    let decision = rpc(
        31,
        "SendMessage",
        json!({"message":{"messageId":"phase-allow","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request["requestId"],"optionId":"allow_once"}}]}}),
    );
    let (_, completed) = call(app, "POST", "/a2a", Some(decision), Some("1.0")).await;
    assert_eq!(
        completed["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
}

#[tokio::test]
async fn checkpoint_payload_is_published_and_tool_rejection_or_modification_resumes() {
    let app = app_with(
        "sqlite::memory:",
        "sqlite::memory:",
        checkpoint_gate_strategy(),
        None,
    )
    .await;
    let (_,waiting)=call(app.clone(),"POST","/a2a",Some(rpc(40,"SendMessage",json!({"message":{"messageId":"checkpoint-start","role":"ROLE_USER","parts":[{"text":"checkpoint"}]}}))),Some("1.0")).await;
    let task = waiting["result"]["task"]["id"].clone();
    let context = waiting["result"]["task"]["contextId"].clone();
    let request = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(request["action"], "skill_checkpoint");
    let decision = rpc(
        41,
        "SendMessage",
        json!({"message":{"messageId":"checkpoint-allow","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request["requestId"],"optionId":"allow_once"}}]}}),
    );
    let (_, completed) = call(app, "POST", "/a2a", Some(decision), Some("1.0")).await;
    assert_eq!(
        completed["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    assert_eq!(
        completed["result"]["task"]["artifacts"][0]["parts"][0]["data"],
        json!({"recordId":"rec-7","approved":true})
    );

    for (option, extra) in [
        ("reject", json!({"reason":"deny this action"})),
        ("modify", json!({"value":{"path":"safe.txt"}})),
    ] {
        let app = app_with(
            "sqlite::memory:",
            "sqlite::memory:",
            tool_gate_strategy(),
            None,
        )
        .await;
        let (_,waiting)=call(app.clone(),"POST","/a2a",Some(rpc(42,"SendMessage",json!({"message":{"messageId":format!("tool-start-{option}"),"role":"ROLE_USER","parts":[{"text":"run action"}]}}))),Some("1.0")).await;
        let task = waiting["result"]["task"]["id"].clone();
        let context = waiting["result"]["task"]["contextId"].clone();
        let request = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
        let mut response = json!({"type":"approval.response","version":1,"requestId":request["requestId"],"optionId":option});
        if let Some(object) = extra.as_object() {
            for (key, value) in object {
                response[key] = value.clone();
            }
        }
        let decision = rpc(
            43,
            "SendMessage",
            json!({"message":{"messageId":format!("tool-decision-{option}"),"taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":response}]}}),
        );
        let (_, resolved) = call(app, "POST", "/a2a", Some(decision), Some("1.0")).await;
        assert_eq!(
            resolved["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
            "option {option}: {resolved}"
        );
    }
}

#[tokio::test]
async fn list_tasks_filters_context_and_state_and_omits_artifacts_by_default() {
    let app = app().await;
    for (id, context) in [("list-a", "ctx-a"), ("list-b", "ctx-b")] {
        let (_, response) = call(app.clone(), "POST", "/a2a", Some(rpc(70, "SendMessage", json!({"message":{"messageId":id,"contextId":context,"role":"ROLE_USER","parts":[{"text":"list me"}]}}))), Some("1.0")).await;
        assert_eq!(
            response["result"]["task"]["status"]["state"],
            "TASK_STATE_COMPLETED"
        );
    }
    let (_, all) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(71, "ListTasks", json!({"pageSize":1}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(all["result"]["totalSize"], 2);
    assert!(all["result"]["nextPageToken"].as_str().is_some());
    assert!(all["result"]["tasks"][0].get("artifacts").is_none());
    let token = all["result"]["nextPageToken"].as_str().unwrap();
    let (_, last) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(
            72,
            "ListTasks",
            json!({"pageSize":1,"pageToken":token}),
        )),
        Some("1.0"),
    )
    .await;
    assert_eq!(last["result"]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(last["result"]["nextPageToken"], "");

    let (_, filtered) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(
            73,
            "ListTasks",
            json!({"contextId":"ctx-a","status":"TASK_STATE_COMPLETED","includeArtifacts":true}),
        )),
        Some("1.0"),
    )
    .await;
    assert_eq!(filtered["result"]["totalSize"], 1);
    assert_eq!(filtered["result"]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(
        filtered["result"]["tasks"][0]["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn cancel_input_required_task_returns_canceled_task() {
    let app = app_with(
        "sqlite::memory:",
        "sqlite::memory:",
        tool_gate_strategy(),
        None,
    )
    .await;
    let (_, waiting) = call(app.clone(), "POST", "/a2a", Some(rpc(74, "SendMessage", json!({"message":{"messageId":"cancel-gate","role":"ROLE_USER","parts":[{"text":"perform gated action"}]}}))), Some("1.0")).await;
    assert_eq!(
        waiting["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    let id = waiting["result"]["task"]["id"].clone();
    let (_, canceled) = call(
        app,
        "POST",
        "/a2a",
        Some(rpc(75, "CancelTask", json!({"id":id}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(canceled["result"]["status"]["state"], "TASK_STATE_CANCELED");
}

#[tokio::test]
async fn startup_recovers_unclaimed_submission_and_surfaces_claimed_uncertainty() {
    let dir = tempfile::tempdir().unwrap();
    let tasks_url = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions_url = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let store = SqliteA2aTaskStore::new(&tasks_url).await.unwrap();
    let message = json!({"messageId":"recover-message","role":"ROLE_USER","contextId":"recover-context","parts":[{"text":"recover me"}]});
    store
        .accept(A2aMessage {
            principal: "local".into(),
            message_id: "recover-message".into(),
            payload_identity: "recover-body".into(),
            task_id: "recover-task".into(),
            context_id: "recover-context".into(),
            session_id: None,
            input: message,
        })
        .await
        .unwrap();
    let claimed = store.accept(A2aMessage { principal: "local".into(), message_id: "claimed-message".into(), payload_identity: "claimed-body".into(), task_id: "claimed-task".into(), context_id: "claimed-context".into(), session_id: Some(uuid::Uuid::new_v4().to_string()), input: json!({"messageId":"claimed-message","role":"ROLE_USER","parts":[{"text":"possibly ran"}]}) }).await.unwrap();
    store
        .claim_execution("local", &claimed.task().task_id, "worker-crashed")
        .await
        .unwrap();
    drop(store);

    let app = app_with(&tasks_url, &sessions_url, Arc::new(Deterministic), None).await;
    let mut recovered = Value::Null;
    let mut uncertain = Value::Null;
    for _ in 0..100 {
        let (_, r) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(76, "GetTask", json!({"id":"recover-task"}))),
            Some("1.0"),
        )
        .await;
        recovered = r;
        let (_, u) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(77, "GetTask", json!({"id":"claimed-task"}))),
            Some("1.0"),
        )
        .await;
        uncertain = u;
        if recovered["result"]["status"]["state"] == "TASK_STATE_COMPLETED"
            && uncertain["result"]["status"]["state"] == "TASK_STATE_FAILED"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        recovered["result"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{recovered}"
    );
    assert_eq!(
        uncertain["result"]["status"]["state"], "TASK_STATE_FAILED",
        "{uncertain}"
    );
    assert!(uncertain["result"]["status"]["message"]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("automatic replay was suppressed"));
}

#[tokio::test]
async fn startup_recovers_native_interrupt_only_for_matching_execution_claim() {
    let dir = tempfile::tempdir().unwrap();
    let tasks_url = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions_url = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let sessions = SqliteSessionMemory::new(&sessions_url).await.unwrap();
    let session = sessions.create("local").await.unwrap();
    let phase_session = sessions.create("local").await.unwrap();
    let tasks = SqliteA2aTaskStore::new(&tasks_url).await.unwrap();
    let kind = InterruptKind::ToolApproval {
        tool_name: "demo_tool".into(),
        args: json!({"path":"report.txt"}),
    };
    let approval_id = uuid::Uuid::new_v4();
    let exact_claim = "claim-for-this-task";
    let unrelated_claim = "claim-for-another-task";
    let interrupted = |claim_id: &str, task_id: &str| {
        serde_json::to_string(&json!({
            "A2aExecution": {
                "claim_id": claim_id,
                "principal": "local",
                "task_id": task_id,
                "decision_ttl_seconds": null,
                "expires_at": "2030-01-01T00:00:00+00:00",
                "interrupt": {
                    "PendingToolCall": {
                        "approval_id": approval_id.to_string(),
                        "kind_json": serde_json::to_string(&kind).unwrap(),
                        "history_json": "[]",
                        "pending_calls_json": "[]",
                        "active_tool_names": [],
                        "skill_context_json": null,
                    },
                },
            },
        }))
        .unwrap()
    };
    sessions
        .set_interrupted_state(
            session.id,
            Some(&interrupted(exact_claim, "checkpoint-task")),
        )
        .await
        .unwrap();
    let phase_claim = "claim-for-phase-task";
    let phase_approval_id = uuid::Uuid::new_v4();
    let phase_state = json!({
        "A2aExecution": {
            "principal": "local",
            "task_id": "phase-task",
            "claim_id": phase_claim,
            "decision_ttl_seconds": null,
            "expires_at": "2030-01-02T00:00:00+00:00",
            "interrupt": {
                "PendingPhaseGate": {
                    "approval_id": phase_approval_id.to_string(),
                    "transition_json": serde_json::to_string(&json!({
                        "next_skill": "skill-b",
                        "summary": "phase summary",
                        "deliverable": "phase deliverable",
                    })).unwrap(),
                },
            },
        },
    });
    sessions
        .set_interrupted_state(phase_session.id, Some(&phase_state.to_string()))
        .await
        .unwrap();

    let make_task = |task_id: &str, context_id: &str, session_id: Option<String>| A2aMessage {
        principal: "local".into(),
        message_id: format!("message-{task_id}"),
        payload_identity: format!("body-{task_id}"),
        task_id: task_id.into(),
        context_id: context_id.into(),
        session_id,
        input: json!({"messageId":format!("message-{task_id}"),"role":"ROLE_USER","parts":[{"text":"run gated action"}]}),
    };
    let exact = tasks
        .accept(make_task(
            "checkpoint-task",
            "checkpoint-context",
            Some(session.id.to_string()),
        ))
        .await
        .unwrap();
    tasks
        .claim_execution("local", &exact.task().task_id, exact_claim)
        .await
        .unwrap();
    let unrelated = tasks
        .accept(make_task(
            "unrelated-task",
            "unrelated-context",
            Some(session.id.to_string()),
        ))
        .await
        .unwrap();
    tasks
        .claim_execution("local", &unrelated.task().task_id, unrelated_claim)
        .await
        .unwrap();
    let missing = tasks
        .accept(make_task("missing-task", "missing-context", None))
        .await
        .unwrap();
    tasks
        .claim_execution("local", &missing.task().task_id, "missing-claim")
        .await
        .unwrap();
    let phase = tasks
        .accept(make_task(
            "phase-task",
            "phase-context",
            Some(phase_session.id.to_string()),
        ))
        .await
        .unwrap();
    tasks
        .claim_execution("local", &phase.task().task_id, phase_claim)
        .await
        .unwrap();
    drop(sessions);
    drop(tasks);

    let resume_calls = Arc::new(AtomicUsize::new(0));
    let app = app_with(
        &tasks_url,
        &sessions_url,
        Arc::new(CountingDone(resume_calls.clone())),
        None,
    )
    .await;
    let mut recovered = Value::Null;
    for _ in 0..100 {
        let (_, response) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(760, "GetTask", json!({"id":"checkpoint-task"}))),
            Some("1.0"),
        )
        .await;
        recovered = response;
        if recovered["result"]["status"]["state"] == "TASK_STATE_INPUT_REQUIRED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        recovered["result"]["status"]["state"], "TASK_STATE_INPUT_REQUIRED",
        "{recovered}"
    );
    let gate = recovered["result"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(gate["action"], "tool_approval");
    assert_eq!(gate["prompt"], "Approve tool action: demo_tool");
    assert_eq!(
        gate["details"],
        json!({"toolName":"demo_tool","arguments":{"path":"report.txt"}})
    );
    assert_eq!(gate["options"][0]["id"], "allow_once");
    assert_eq!(gate["options"][1]["id"], "reject");
    assert_eq!(gate["options"][2]["id"], "modify");
    assert_eq!(gate["expiresAt"], "2030-01-01T00:00:00+00:00");
    let context = recovered["result"]["contextId"].as_str().unwrap();
    let decision = rpc(
        761,
        "SendMessage",
        json!({"message":{"messageId":"resume-checkpoint","taskId":"checkpoint-task","contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":gate["requestId"],"optionId":"allow_once"}}]}}),
    );
    let (_, completed) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(decision.clone()),
        Some("1.0"),
    )
    .await;
    assert_eq!(
        completed["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{completed}"
    );
    let (_, replayed) = call(app.clone(), "POST", "/a2a", Some(decision), Some("1.0")).await;
    assert_eq!(
        replayed["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{replayed}"
    );
    assert_eq!(
        resume_calls.load(Ordering::SeqCst),
        1,
        "receipt replay must not resume twice"
    );
    let (_, phase_response) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(763, "GetTask", json!({"id":"phase-task"}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(
        phase_response["result"]["status"]["state"], "TASK_STATE_INPUT_REQUIRED",
        "{phase_response}"
    );
    let phase_gate = phase_response["result"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(phase_gate["action"], "phase_gate");
    assert_eq!(phase_gate["prompt"], "Approve transition to skill skill-b?");
    assert_eq!(phase_gate["details"]["toSkill"], "skill-b");
    assert_eq!(phase_gate["options"][0]["id"], "allow_once");
    assert_eq!(phase_gate["options"][1]["id"], "reject");
    assert_eq!(phase_gate["expiresAt"], "2030-01-02T00:00:00+00:00");

    for (task_id, reason) in [
        ("unrelated-task", "execution claim does not match"),
        ("missing-task", "no native session ID"),
    ] {
        let (_, response) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(762, "GetTask", json!({"id":task_id}))),
            Some("1.0"),
        )
        .await;
        assert_eq!(
            response["result"]["status"]["state"], "TASK_STATE_FAILED",
            "{response}"
        );
        assert!(
            response["result"]["status"]["message"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains(reason),
            "{response}"
        );
    }
}

#[tokio::test]
async fn exact_approval_retry_is_acknowledged_after_a_later_gate_opens() {
    let app = app_with(
        "sqlite::memory:",
        "sqlite::memory:",
        Arc::new(InterruptTwice {
            calls: AtomicUsize::new(0),
            kind: InterruptKind::SkillCheckpoint {
                checkpoint_name: "confirm".into(),
                payload: json!({"x":1}),
            },
        }),
        None,
    )
    .await;
    let (_, first) = call(app.clone(), "POST", "/a2a", Some(rpc(80, "SendMessage", json!({"message":{"messageId":"twice-start","role":"ROLE_USER","parts":[{"text":"begin"}]}}))), Some("1.0")).await;
    let task = first["result"]["task"]["id"].as_str().unwrap().to_owned();
    let context = first["result"]["task"]["contextId"].clone();
    let first_request = first["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
    let original = rpc(
        81,
        "SendMessage",
        json!({"message":{"messageId":"twice-decision","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":first_request["requestId"],"optionId":"allow_once"}}]}}),
    );
    let (_, second) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(original.clone()),
        Some("1.0"),
    )
    .await;
    assert_eq!(
        second["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    let second_request_id =
        second["result"]["task"]["status"]["message"]["parts"][1]["data"]["requestId"].clone();
    assert_ne!(second_request_id, first_request["requestId"]);
    let (_, replay) = call(app, "POST", "/a2a", Some(original), Some("1.0")).await;
    assert_eq!(
        replay["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    assert_eq!(
        replay["result"]["task"]["status"]["message"]["parts"][1]["data"]["requestId"],
        second_request_id
    );
}

#[tokio::test]
async fn startup_resumes_a_committed_approval_receipt_before_scheduling() {
    let dir = tempfile::tempdir().unwrap();
    let tasks_url = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions_url = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let app = app_with(&tasks_url, &sessions_url, tool_gate_strategy(), None).await;
    let (_, waiting) = call(app.clone(), "POST", "/a2a", Some(rpc(82, "SendMessage", json!({"message":{"messageId":"receipt-start","role":"ROLE_USER","parts":[{"text":"begin gated work"}]}}))), Some("1.0")).await;
    let task_id = waiting["result"]["task"]["id"].as_str().unwrap().to_owned();
    let context_id = waiting["result"]["task"]["contextId"].clone();
    let request_id = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"]
        ["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    drop(app);
    let store = SqliteA2aTaskStore::new(&tasks_url).await.unwrap();
    let response = json!({"type":"approval.response","version":1,"requestId":request_id,"optionId":"allow_once"});
    let claim = DecisionClaim {
        principal: "local".into(),
        task_id: task_id.clone(),
        request_id,
        message_id: "committed-before-schedule".into(),
        payload_identity: "canonical-test-payload".into(),
        decision: json!({"message":{"messageId":"committed-before-schedule","taskId":task_id,"contextId":context_id,"role":"ROLE_USER","parts":[{"data":response}]},"approvalResponse":response,"decision":{"Approved":null}}),
    };
    assert!(store.claim_decision(claim).await.unwrap().is_claimed());
    drop(store);
    let app = app_with(&tasks_url, &sessions_url, Arc::new(Deterministic), None).await;
    let mut task = Value::Null;
    for _ in 0..100 {
        let (_, response) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(83, "GetTask", json!({"id":task_id}))),
            Some("1.0"),
        )
        .await;
        task = response;
        if task["result"]["status"]["state"] == "TASK_STATE_COMPLETED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        task["result"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{task}"
    );
}
