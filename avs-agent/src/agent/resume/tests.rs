use super::*;
use agentverse::{Config, LlmRunner, PromptRegistry};
use agentverse_strategy::{build, StrategyKind};
use agentverse_tools::ToolRegistry;
use std::sync::Arc;

async fn make_agent() -> Arc<Agent> {
    let runner = Arc::new(
        LlmRunner::from_config(Config {
            provider: agentverse::ProviderConfig::openai(
                "test".to_string(),
                "sk-test".to_string(),
                Some("http://127.0.0.1:1/v1".to_string()),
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
    let strategy = build(
        StrategyKind::React,
        Arc::clone(&runner),
        Arc::clone(&prompts),
        Arc::clone(&tools),
        3,
    );
    let session_memory = Arc::new(
        agentverse_session::SqliteSessionMemory::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    Agent::builder(runner, tools, prompts, session_memory, strategy).build()
}

// Directly exercises handle_tool_interrupt with a hand-constructed
// HitlInterrupt (no strategy round-trip) — this is what the design spec
// calls "resume.rs tests assert direct enum consumption": the function
// must consume the typed enum's fields as-is, not via a serialized wire
// format.
#[tokio::test]
async fn handle_tool_interrupt_persists_state_and_returns_interrupted_output() {
    let agent = make_agent().await;
    let session_id = agent.create_session("alice").await.unwrap();

    let approval_id = Uuid::new_v4();
    let interrupt = agentverse::hitl::HitlInterrupt {
        approval_id,
        kind_json: serde_json::json!({
            "ToolApproval": {"tool_name": "echo", "args": {"text": "hi"}}
        })
        .to_string(),
        history: vec![agentverse::memory::Message::text(
            agentverse::memory::MessageRole::User,
            "please call echo",
        )],
        pending_calls: vec![agentverse::ToolCall {
            id: "call_1".to_string(),
            name: "echo".to_string(),
            args: serde_json::json!({"text": "hi"}),
        }],
        active_tool_names: vec!["echo".to_string()],
    };

    let output = agent
        .handle_tool_interrupt("alice", session_id, interrupt, &None)
        .await
        .unwrap();

    match output {
        AgentOutput::Interrupted {
            approval_id: got_id,
            kind,
        } => {
            assert_eq!(got_id, approval_id);
            assert!(matches!(kind, InterruptKind::ToolApproval { .. }));
        }
        other => panic!("expected Interrupted, got {other:?}"),
    }

    let state_json = agent
        .sessions
        .get_interrupted_state(session_id)
        .await
        .unwrap()
        .expect("interrupted state must be persisted");
    let state: InterruptedState = serde_json::from_str(&state_json).unwrap();
    match state {
        InterruptedState::PendingToolCall {
            approval_id: stored_id,
            pending_calls_json,
            history_json,
            ..
        } => {
            assert_eq!(stored_id, approval_id.to_string());
            let pending: Vec<agentverse::ToolCall> =
                serde_json::from_str(&pending_calls_json).unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].name, "echo");
            let history: Vec<agentverse::memory::Message> =
                serde_json::from_str(&history_json).unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].as_text(), "please call echo");
        }
        other => panic!("expected PendingToolCall, got {other:?}"),
    }
}

/// A `RunStrategy` double that always answers with a fixed narrative,
/// regardless of what's asked — stands in for a live LLM turn so these
/// tests can assert on `resume`'s own logic instead of model behavior.
struct FixedNarrativeStrategy {
    narrative: String,
}

#[async_trait::async_trait]
impl agentverse::RunStrategy for FixedNarrativeStrategy {
    async fn run(
        &self,
        _messages: Vec<agentverse::memory::Message>,
    ) -> Result<agentverse::StrategyOutcome, agentverse::AgentError> {
        Ok(agentverse::StrategyOutcome::Done(self.narrative.clone()))
    }

    async fn run_with_active_tools(
        &self,
        _messages: Vec<agentverse::memory::Message>,
        _active_tool_names: &[String],
    ) -> Result<agentverse::StrategyOutcome, agentverse::AgentError> {
        Ok(agentverse::StrategyOutcome::Done(self.narrative.clone()))
    }

    async fn run_hitl(
        &self,
        _messages: Vec<agentverse::memory::Message>,
        _active_tool_names: &[String],
        _hook: Arc<dyn agentverse::HitlHook>,
    ) -> Result<agentverse::StrategyOutcome, agentverse::AgentError> {
        Ok(agentverse::StrategyOutcome::Done(self.narrative.clone()))
    }
}

async fn make_agent_with_strategy(strategy: Arc<dyn agentverse::RunStrategy>) -> Arc<Agent> {
    let runner = Arc::new(
        LlmRunner::from_config(Config {
            provider: agentverse::ProviderConfig::openai(
                "test".to_string(),
                "sk-test".to_string(),
                Some("http://127.0.0.1:1/v1".to_string()),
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
    let session_memory = Arc::new(
        agentverse_session::SqliteSessionMemory::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    Agent::builder(runner, tools, prompts, session_memory, strategy).build()
}

// Live symptom this guards against: a skill's post-checkpoint-approval
// turn is supposed to restate its already-approved payload verbatim
// plus a structured trailer, but models sometimes reformat, fence, or
// drop that trailer entirely — so a caller relying on the free-text
// reply alone silently loses the checkpoint's data. `resume` has that
// data already (it's exactly what was submitted to the human approver);
// this asserts it comes back on `AgentOutput::CheckpointResolved`
// untouched, independent of whatever the model's continuation says.
#[tokio::test]
async fn resume_approved_checkpoint_returns_the_original_payload_regardless_of_narrative() {
    let narrative = "### final draft\n```json\n{\"garbled\": true}\n```".to_string();
    let strategy: Arc<dyn agentverse::RunStrategy> = Arc::new(FixedNarrativeStrategy {
        narrative: narrative.clone(),
    });
    let agent = make_agent_with_strategy(strategy).await;
    let session_id = agent.create_session("alice").await.unwrap();

    let approval_id = Uuid::new_v4();
    let original_payload = serde_json::json!({"strategy": {"recommended": "x"}});
    let interrupt = agentverse::hitl::HitlInterrupt {
        approval_id,
        kind_json: serde_json::json!({
            "SkillCheckpoint": {
                "checkpoint_name": "draft_ready",
                "payload": original_payload,
            }
        })
        .to_string(),
        history: vec![agentverse::memory::Message::text(
            agentverse::memory::MessageRole::User,
            "draft this",
        )],
        pending_calls: vec![],
        active_tool_names: vec![],
    };
    agent
        .handle_tool_interrupt("alice", session_id, interrupt, &None)
        .await
        .unwrap();

    let output = agent
        .resume("alice", session_id, approval_id, ApprovalDecision::Approved)
        .await
        .unwrap();

    match output {
        AgentOutput::CheckpointResolved {
            checkpoint_name,
            payload,
            narrative: got_narrative,
        } => {
            assert_eq!(checkpoint_name, "draft_ready");
            assert_eq!(payload, original_payload);
            assert_eq!(got_narrative, narrative);
        }
        other => panic!("expected CheckpointResolved, got {other:?}"),
    }
}
