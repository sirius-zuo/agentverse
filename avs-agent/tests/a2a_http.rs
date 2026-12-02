#[path = "a2a_http/approvals.rs"]
mod approvals;
#[path = "a2a_http/protocol.rs"]
mod protocol;
#[path = "a2a_http/recovery.rs"]
mod recovery;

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
