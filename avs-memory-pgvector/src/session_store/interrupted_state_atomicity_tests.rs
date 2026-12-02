use super::*;
use agentverse_memory::session::SessionMemory;

#[tokio::test]
#[ignore = "requires a disposable live PostgreSQL database via TEST_DATABASE_URL"]
async fn set_interrupted_state_if_empty_serializes_competing_claims() {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must point at a disposable database");
    let store = PostgresSessionMemory::new(&url).await.unwrap();
    let session = store.create("a2a-checkpoint-atomicity-test").await.unwrap();
    let (first, second) = tokio::join!(
        store.set_interrupted_state_if_empty(session.id, "first-claim"),
        store.set_interrupted_state_if_empty(session.id, "second-claim"),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_ne!(first, second, "exactly one competing checkpoint should win");
    let stored = store.get_interrupted_state(session.id).await.unwrap();
    assert_eq!(
        stored.as_deref(),
        Some(if first { "first-claim" } else { "second-claim" })
    );
    store.delete_session(session.id).await.unwrap();
}
