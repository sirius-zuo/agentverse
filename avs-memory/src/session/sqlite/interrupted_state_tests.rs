use super::super::store::InterruptedState;
use super::*;

#[tokio::test]
async fn set_and_get_interrupted_state() {
    let mem = SqliteSessionMemory::new("sqlite::memory:").await.unwrap();
    let session = mem.create("alice").await.unwrap();

    let state = InterruptedState::PendingToolCall {
        approval_id: uuid::Uuid::new_v4().to_string(),
        kind_json: "{}".to_string(),
        history_json: "[]".to_string(),
        pending_calls_json: "[]".to_string(),
        active_tool_names: vec!["file_read".to_string()],
        skill_context_json: None,
    };
    let json = serde_json::to_string(&state).unwrap();

    mem.set_interrupted_state(session.id, Some(&json))
        .await
        .unwrap();
    let loaded = mem.get_interrupted_state(session.id).await.unwrap();
    assert!(loaded.is_some());
    let loaded_state: InterruptedState = serde_json::from_str(&loaded.unwrap()).unwrap();
    assert_eq!(loaded_state.approval_id_str(), state.approval_id_str());
}

#[tokio::test]
async fn clear_interrupted_state() {
    let mem = SqliteSessionMemory::new("sqlite::memory:").await.unwrap();
    let session = mem.create("alice").await.unwrap();
    let state_json = serde_json::json!({"approval_id": "x"}).to_string();
    mem.set_interrupted_state(session.id, Some(&state_json))
        .await
        .unwrap();
    mem.set_interrupted_state(session.id, None).await.unwrap();
    let loaded = mem.get_interrupted_state(session.id).await.unwrap();
    assert!(loaded.is_none());
}
