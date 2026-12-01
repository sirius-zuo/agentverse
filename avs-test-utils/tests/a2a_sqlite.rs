use agentverse_memory::a2a_task::SqliteA2aTaskStore;
use agentverse_test_utils::a2a_task_conformance::run_a2a_task_contract;

#[tokio::test]
async fn sqlite_a2a_task_store_conforms() {
    let path = std::env::temp_dir().join(format!(
        "agentverse-a2a-{}-{}.sqlite",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let url = format!("sqlite:{}?mode=rwc", path.display());
    run_a2a_task_contract(|| {
        let url = url.clone();
        async move { SqliteA2aTaskStore::new(&url).await.unwrap() }
    })
    .await;
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn sqlite_incompatible_task_schema_is_rejected_without_ddl_or_data_loss() {
    let path = std::env::temp_dir().join(format!(
        "agentverse-a2a-old-{}-{}.sqlite",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let url = format!("sqlite:{}?mode=rwc", path.display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE a2a_task_schema(version INTEGER NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO a2a_task_schema(version) VALUES (77)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE preserved_records(value TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO preserved_records(value) VALUES ('keep-me')")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let error = match SqliteA2aTaskStore::new(&url).await {
        Err(error) => error,
        Ok(_) => panic!("incompatible schema was accepted"),
    };
    assert!(error.to_string().contains("incompatible A2A task schema"));
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let value: String = sqlx::query_scalar("SELECT value FROM preserved_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(value, "keep-me");
    let task_table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='a2a_tasks'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(task_table, 0);
    sqlx::query("UPDATE a2a_task_schema SET version=3")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let error = match SqliteA2aTaskStore::new(&url).await {
        Err(error) => error,
        Ok(_) => panic!("incomplete schema was accepted"),
    };
    assert!(error.to_string().contains("incomplete A2A task schema"));
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let value: String = sqlx::query_scalar("SELECT value FROM preserved_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(value, "keep-me");
    let task_table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='a2a_tasks'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(task_table, 0);
    pool.close().await;
    let _ = std::fs::remove_file(path);
}
