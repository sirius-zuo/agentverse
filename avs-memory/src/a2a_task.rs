use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A2aMessage {
    pub principal: String,
    pub message_id: String,
    pub payload_identity: String,
    pub task_id: String,
    pub context_id: String,
    pub session_id: Option<String>,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A2aTask {
    pub principal: String,
    pub task_id: String,
    pub context_id: String,
    pub session_id: Option<String>,
    pub state: String,
    pub immutable_input: Value,
    pub messages: Vec<Value>,
    pub checkpoint_id: Option<String>,
    pub checkpoint: Option<Value>,
    pub pending_request: Option<Value>,
    pub artifacts: Vec<Value>,
    pub execution_claim_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptResult {
    NewTask(A2aTask),
    ExistingTask(A2aTask),
}
impl AcceptResult {
    pub fn task(&self) -> &A2aTask {
        match self {
            Self::NewTask(t) | Self::ExistingTask(t) => t,
        }
    }
    pub fn is_new(&self) -> bool {
        matches!(self, Self::NewTask(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimResult {
    Claimed,
    AlreadyApplied(Value),
}
impl ClaimResult {
    pub fn is_claimed(&self) -> bool {
        matches!(self, Self::Claimed)
    }
    pub fn is_already_applied(&self) -> bool {
        matches!(self, Self::AlreadyApplied(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionClaim {
    pub principal: String,
    pub task_id: String,
    pub request_id: String,
    pub message_id: String,
    pub payload_identity: String,
    pub decision: Value,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskListQuery {
    pub limit: u32,
    pub before: Option<(i64, String)>,
    pub context_id: Option<String>,
    pub state: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPage {
    pub tasks: Vec<A2aTask>,
    pub next: Option<(i64, String)>,
    pub total_size: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskUpdate {
    pub state: Option<String>,
    pub session_id: Option<String>,
    pub checkpoint_id: Option<String>,
    pub checkpoint: Option<Value>,
    pub pending_request: Option<Value>,
    pub clear_pending_request: bool,
    pub artifacts: Option<Vec<Value>>,
}

#[derive(Debug, thiserror::Error)]
pub enum A2aTaskStoreError {
    #[error("database error: {0}")]
    Database(String),
    #[error("message ID was already used with a different payload")]
    MessageConflict,
    #[error("task or decision was not found")]
    NotFound,
    #[error("claim identity conflicts with a prior decision")]
    ClaimConflict,
    #[error("task update precondition failed")]
    PreconditionFailed,
}

#[async_trait]
pub trait A2aTaskStore: Send + Sync {
    async fn accept(&self, message: A2aMessage) -> Result<AcceptResult, A2aTaskStoreError>;
    async fn claim_decision(&self, claim: DecisionClaim) -> Result<ClaimResult, A2aTaskStoreError>;
    /// Return the current task only when this exact principal/task/gate/message
    /// receipt already committed. This is read-only and cannot authorize a new
    /// decision or create a receipt.
    async fn lookup_applied_decision(
        &self,
        principal: &str,
        task_id: &str,
        request_id: &str,
        message_id: &str,
        payload_identity: &str,
    ) -> Result<Option<A2aTask>, A2aTaskStoreError>;
    async fn claim_execution(
        &self,
        principal: &str,
        task_id: &str,
        claim_id: &str,
    ) -> Result<ClaimResult, A2aTaskStoreError>;
    async fn get(
        &self,
        principal: &str,
        task_id: &str,
    ) -> Result<Option<A2aTask>, A2aTaskStoreError>;
    async fn list(
        &self,
        principal: &str,
        query: TaskListQuery,
    ) -> Result<TaskPage, A2aTaskStoreError>;
    async fn cancel(
        &self,
        principal: &str,
        task_id: &str,
    ) -> Result<Option<A2aTask>, A2aTaskStoreError>;
    async fn update(
        &self,
        principal: &str,
        task_id: &str,
        expected_state: Option<&str>,
        expected_checkpoint_id: Option<&str>,
        update: TaskUpdate,
    ) -> Result<bool, A2aTaskStoreError>;
}

mod sqlite;
pub use sqlite::SqliteA2aTaskStore;
