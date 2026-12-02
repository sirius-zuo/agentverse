use agentverse_memory_pgvector::PostgresA2aTaskStore;
use agentverse_test_utils::a2a_task_conformance::run_a2a_task_contract;
use sqlx::{postgres::PgPoolOptions, AssertSqlSafe, PgPool};
use uuid::Uuid;

async fn isolated_schema(url: &str) -> (PgPool, PgPool, String) {
    let admin = PgPool::connect(url).await.unwrap();
    let schema = format!("a2a_test_{}", Uuid::new_v4().simple());
    // The fixed prefix and hex UUID form a valid PostgreSQL identifier.
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let connection_schema = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _metadata| {
            let connection_schema = connection_schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(connection_schema)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .unwrap();
    (pool, admin, schema)
}

async fn drop_schema(pool: PgPool, admin: PgPool, schema: &str) {
    pool.close().await;
    // The schema name comes from isolated_schema.
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn postgres_a2a_task_store_conforms() {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must point at a disposable database");
    let (pool, admin, schema) = isolated_schema(&url).await;
    run_a2a_task_contract(|| {
        let pool = pool.clone();
        async move { PostgresA2aTaskStore::from_pool(pool).await.unwrap() }
    })
    .await;
    drop_schema(pool, admin, &schema).await;
}

#[tokio::test]
async fn postgres_incompatible_task_schema_is_rejected_without_ddl_or_data_loss() {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must point at a disposable database");
    let (pool, admin, schema) = isolated_schema(&url).await;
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
    let error = match PostgresA2aTaskStore::from_pool(pool.clone()).await {
        Err(error) => error,
        Ok(_) => panic!("incompatible schema was accepted"),
    };
    assert!(error.to_string().contains("incompatible A2A task schema"));
    let value: String = sqlx::query_scalar("SELECT value FROM preserved_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(value, "keep-me");
    let task_table: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema=current_schema() AND table_name='a2a_tasks')").fetch_one(&pool).await.unwrap();
    assert!(!task_table);
    sqlx::query("UPDATE a2a_task_schema SET version=3")
        .execute(&pool)
        .await
        .unwrap();
    let error = match PostgresA2aTaskStore::from_pool(pool.clone()).await {
        Err(error) => error,
        Ok(_) => panic!("incomplete schema was accepted"),
    };
    assert!(error.to_string().contains("incomplete A2A task schema"));
    let value: String = sqlx::query_scalar("SELECT value FROM preserved_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(value, "keep-me");
    drop_schema(pool, admin, &schema).await;
}
