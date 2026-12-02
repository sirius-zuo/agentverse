use agentverse::memory::Message;
use agentverse_memory::session::{
    Session, SessionId, SessionMemory, SessionMemoryError, SessionStatus,
};
use std::sync::Arc;

pub struct SessionManager {
    store: Arc<dyn SessionMemory>,
}

impl SessionManager {
    pub fn new(store: Arc<dyn SessionMemory>) -> Self {
        Self { store }
    }

    pub async fn create_session(&self, user_id: &str) -> Result<SessionId, SessionMemoryError> {
        let session = self.store.create(user_id).await?;
        Ok(session.id)
    }

    pub async fn get_session(
        &self,
        session_id: SessionId,
    ) -> Result<Option<Session>, SessionMemoryError> {
        self.store.get(session_id).await
    }

    pub async fn assert_owner(
        &self,
        user_id: &str,
        session_id: SessionId,
    ) -> Result<(), SessionMemoryError> {
        match self.store.get(session_id).await? {
            Some(session) if session.user_id == user_id => Ok(()),
            _ => Err(SessionMemoryError::NotFound(session_id)),
        }
    }

    pub async fn end_session(&self, session_id: SessionId) -> Result<(), SessionMemoryError> {
        self.store
            .update_status(session_id, SessionStatus::Completed)
            .await
    }

    pub async fn delete_session(&self, session_id: SessionId) -> Result<(), SessionMemoryError> {
        self.store.delete_session(session_id).await
    }

    pub async fn list_sessions(&self, user_id: &str) -> Result<Vec<Session>, SessionMemoryError> {
        self.store.list_by_user(user_id).await
    }

    pub async fn load_messages(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<Message>, SessionMemoryError> {
        self.store.load_messages(session_id).await
    }

    pub async fn append_message(
        &self,
        session_id: SessionId,
        message: Message,
    ) -> Result<(), SessionMemoryError> {
        self.store.append_message(session_id, message).await
    }

    pub async fn append_turn(
        &self,
        session_id: SessionId,
        user_message: Message,
        assistant_message: Message,
    ) -> Result<(), SessionMemoryError> {
        self.store
            .append_turn(session_id, user_message, assistant_message)
            .await
    }

    pub async fn set_skill_context(
        &self,
        session_id: SessionId,
        context_json: Option<&str>,
    ) -> Result<(), SessionMemoryError> {
        self.store.set_skill_context(session_id, context_json).await
    }

    pub async fn get_skill_context(
        &self,
        session_id: SessionId,
    ) -> Result<Option<String>, SessionMemoryError> {
        self.store.get_skill_context(session_id).await
    }

    pub async fn set_phase_opening_context(
        &self,
        session_id: SessionId,
        context: Option<&str>,
    ) -> Result<(), SessionMemoryError> {
        self.store
            .set_phase_opening_context(session_id, context)
            .await
    }

    pub async fn get_phase_opening_context(
        &self,
        session_id: SessionId,
    ) -> Result<Option<String>, SessionMemoryError> {
        self.store.get_phase_opening_context(session_id).await
    }

    pub async fn apply_phase_transition(
        &self,
        session_id: SessionId,
        skill_ctx_json: &str,
        phase_ctx: &str,
    ) -> Result<(), SessionMemoryError> {
        self.store
            .apply_phase_transition(session_id, skill_ctx_json, phase_ctx)
            .await
    }

    pub async fn create_session_with_skill_context(
        &self,
        user_id: &str,
        context_json: &str,
    ) -> Result<SessionId, SessionMemoryError> {
        let session = self
            .store
            .create_with_skill_context(user_id, context_json)
            .await?;
        Ok(session.id)
    }

    pub async fn set_interrupted_state(
        &self,
        session_id: SessionId,
        state_json: Option<&str>,
    ) -> Result<(), SessionMemoryError> {
        if let Some(state_json) = state_json {
            let wrapped_json =
                agentverse_memory::session::wrap_a2a_execution_state(session_id, state_json)
                    .map_err(|e| SessionMemoryError::Database(e.to_string()))?;
            if let Some(wrapped_json) = wrapped_json {
                let saved = self
                    .store
                    .set_interrupted_state_if_empty(session_id, &wrapped_json)
                    .await?;
                if !saved {
                    return Err(SessionMemoryError::Database(
                        "session already has a pending interrupt; refusing to replace it during A2A execution".into(),
                    ));
                }
                return Ok(());
            }
        }
        self.store
            .set_interrupted_state(session_id, state_json)
            .await
    }

    pub async fn get_interrupted_state(
        &self,
        session_id: SessionId,
    ) -> Result<Option<String>, SessionMemoryError> {
        self.store.get_interrupted_state(session_id).await
    }

    pub async fn update_status(
        &self,
        session_id: SessionId,
        status: SessionStatus,
    ) -> Result<(), SessionMemoryError> {
        self.store.update_status(session_id, status).await
    }
}
