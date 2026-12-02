use super::*;
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    SqlitePool,
};
use std::str::FromStr;

#[derive(Clone)]
pub struct SqliteA2aTaskStore {
    pool: SqlitePool,
}
impl SqliteA2aTaskStore {
    pub async fn new(database_url: &str) -> Result<Self, A2aTaskStoreError> {
        let raw = if database_url.starts_with("sqlite:") {
            database_url.to_owned()
        } else {
            format!("sqlite:{database_url}")
        };
        let mut options = SqliteConnectOptions::from_str(&raw)
            .map_err(db)?
            .create_if_missing(true);
        if raw == "sqlite::memory:" || raw.starts_with("sqlite::memory:?") {
            options = options.shared_cache(true);
        }
        let pool = SqlitePoolOptions::new()
            .max_connections(if raw.starts_with("sqlite::memory:") {
                1
            } else {
                5
            })
            .connect_with(options)
            .await
            .map_err(db)?;
        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }
    async fn migrate(&self) -> Result<(), A2aTaskStoreError> {
        let has_version:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='a2a_task_schema')").fetch_one(&self.pool).await.map_err(db)?;
        if has_version {
            let version: i64 = sqlx::query_scalar("SELECT version FROM a2a_task_schema LIMIT 1")
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?
                .ok_or_else(|| {
                    A2aTaskStoreError::Database(
                        "incompatible A2A task schema: missing version".into(),
                    )
                })?;
            if version != 3 {
                return Err(A2aTaskStoreError::Database(format!(
                    "incompatible A2A task schema version {version}; expected 3"
                )));
            }
            let complete:bool=sqlx::query_scalar("SELECT COUNT(*)=4 FROM sqlite_master WHERE type='table' AND name IN ('a2a_tasks','a2a_message_receipts','a2a_decision_claims','a2a_execution_claims')").fetch_one(&self.pool).await.map_err(db)?;
            if !complete {
                return Err(A2aTaskStoreError::Database(
                    "incompatible incomplete A2A task schema; database preserved".into(),
                ));
            }
            return Ok(());
        }
        let existing:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name IN ('a2a_tasks','a2a_message_receipts','a2a_decision_claims','a2a_execution_claims') )").fetch_one(&self.pool).await.map_err(db)?;
        if existing {
            return Err(A2aTaskStoreError::Database(
                "incompatible partial A2A task schema; database preserved".into(),
            ));
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        sqlx::query("CREATE TABLE a2a_task_schema(version INTEGER NOT NULL)")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("INSERT INTO a2a_task_schema(version) VALUES (3)")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("CREATE TABLE a2a_tasks(principal TEXT NOT NULL, task_id TEXT NOT NULL, context_id TEXT NOT NULL, session_id TEXT, state TEXT NOT NULL, immutable_input TEXT NOT NULL, messages TEXT NOT NULL, checkpoint_id TEXT, checkpoint TEXT, pending_request TEXT, artifacts TEXT NOT NULL, execution_claim_id TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY(principal,task_id))").execute(&mut *tx).await.map_err(db)?;
        sqlx::query(
            "CREATE INDEX a2a_tasks_page ON a2a_tasks(principal,created_at DESC,task_id DESC)",
        )
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query("CREATE TABLE a2a_message_receipts(principal TEXT NOT NULL, message_id TEXT NOT NULL, payload_identity TEXT NOT NULL, task_id TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY(principal,message_id))").execute(&mut *tx).await.map_err(db)?;
        sqlx::query("CREATE TABLE a2a_decision_claims(principal TEXT NOT NULL, task_id TEXT NOT NULL, request_id TEXT NOT NULL, message_id TEXT NOT NULL, payload_identity TEXT NOT NULL, decision TEXT NOT NULL, PRIMARY KEY(principal,task_id,request_id), UNIQUE(principal,message_id))").execute(&mut *tx).await.map_err(db)?;
        sqlx::query("CREATE TABLE a2a_execution_claims(principal TEXT NOT NULL, task_id TEXT NOT NULL, claim_id TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY(principal,task_id,claim_id))").execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)
    }
}
fn db(e: impl std::fmt::Display) -> A2aTaskStoreError {
    A2aTaskStoreError::Database(e.to_string())
}
fn json<T: serde::de::DeserializeOwned>(s: String) -> Result<T, A2aTaskStoreError> {
    serde_json::from_str(&s).map_err(db)
}
fn encode<T: serde::Serialize>(v: &T) -> Result<String, A2aTaskStoreError> {
    serde_json::to_string(v).map_err(db)
}
fn row(r: sqlx::sqlite::SqliteRow) -> Result<A2aTask, A2aTaskStoreError> {
    use sqlx::Row;
    Ok(A2aTask {
        principal: r.try_get("principal").map_err(db)?,
        task_id: r.try_get("task_id").map_err(db)?,
        context_id: r.try_get("context_id").map_err(db)?,
        session_id: r.try_get("session_id").map_err(db)?,
        state: r.try_get("state").map_err(db)?,
        immutable_input: json(r.try_get("immutable_input").map_err(db)?)?,
        messages: json(r.try_get("messages").map_err(db)?)?,
        checkpoint_id: r.try_get("checkpoint_id").map_err(db)?,
        checkpoint: r
            .try_get::<Option<String>, _>("checkpoint")
            .map_err(db)?
            .map(json)
            .transpose()?,
        pending_request: r
            .try_get::<Option<String>, _>("pending_request")
            .map_err(db)?
            .map(json)
            .transpose()?,
        artifacts: json(r.try_get("artifacts").map_err(db)?)?,
        execution_claim_id: r.try_get("execution_claim_id").map_err(db)?,
        created_at: r.try_get("created_at").map_err(db)?,
        updated_at: r.try_get("updated_at").map_err(db)?,
    })
}
#[async_trait]
impl A2aTaskStore for SqliteA2aTaskStore {
    async fn accept(&self, m: A2aMessage) -> Result<AcceptResult, A2aTaskStoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let old=sqlx::query("SELECT payload_identity,task_id FROM a2a_message_receipts WHERE principal=? AND message_id=?").bind(&m.principal).bind(&m.message_id).fetch_optional(&mut *tx).await.map_err(db)?;
        if let Some(r) = old {
            use sqlx::Row;
            let identity: String = r.try_get(0).map_err(db)?;
            let task_id: String = r.try_get(1).map_err(db)?;
            if identity != m.payload_identity {
                return Err(A2aTaskStoreError::MessageConflict);
            }
            let task = sqlx::query("SELECT * FROM a2a_tasks WHERE principal=? AND task_id=?")
                .bind(&m.principal)
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)
                .and_then(row)?;
            tx.commit().await.map_err(db)?;
            return Ok(AcceptResult::ExistingTask(task));
        }
        let existing = sqlx::query("SELECT * FROM a2a_tasks WHERE principal=? AND task_id=?")
            .bind(&m.principal)
            .bind(&m.task_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        let now = chrono::Utc::now().timestamp_micros();
        if let Some(existing) = existing {
            let mut task = row(existing)?;
            if task.state != "input_required"
                || task.context_id != m.context_id
                || matches!((&task.session_id, &m.session_id), (Some(old), Some(new)) if old != new)
            {
                return Err(A2aTaskStoreError::PreconditionFailed);
            }
            sqlx::query("INSERT INTO a2a_message_receipts(principal,message_id,payload_identity,task_id,created_at) VALUES(?,?,?,?,?)").bind(&m.principal).bind(&m.message_id).bind(&m.payload_identity).bind(&m.task_id).bind(now).execute(&mut *tx).await.map_err(db)?;
            task.messages.push(m.input);
            sqlx::query("UPDATE a2a_tasks SET state='submitted',session_id=COALESCE(session_id,?),pending_request=NULL,messages=?,updated_at=? WHERE principal=? AND task_id=? AND state='input_required'").bind(m.session_id).bind(encode(&task.messages)?).bind(now).bind(&m.principal).bind(&m.task_id).execute(&mut *tx).await.map_err(db)?;
            let updated = sqlx::query("SELECT * FROM a2a_tasks WHERE principal=? AND task_id=?")
                .bind(&m.principal)
                .bind(&m.task_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)
                .and_then(row)?;
            tx.commit().await.map_err(db)?;
            return Ok(AcceptResult::ExistingTask(updated));
        }
        let session_id = if let Some(session_id) = m.session_id.clone() {
            Some(session_id)
        } else {
            sqlx::query_scalar::<_, Option<String>>("SELECT session_id FROM a2a_tasks WHERE principal=? AND context_id=? AND session_id IS NOT NULL ORDER BY created_at DESC LIMIT 1")
                .bind(&m.principal).bind(&m.context_id).fetch_optional(&mut *tx).await.map_err(db)?.flatten()
        };
        sqlx::query("INSERT INTO a2a_tasks(principal,task_id,context_id,session_id,state,immutable_input,messages,checkpoint_id,checkpoint,pending_request,artifacts,execution_claim_id,created_at,updated_at) VALUES(?,?,?,?, 'submitted', ?, ?,NULL,NULL,NULL,'[]',NULL,?,?)").bind(&m.principal).bind(&m.task_id).bind(&m.context_id).bind(session_id).bind(encode(&m.input)?).bind(encode(&vec![m.input.clone()])?).bind(now).bind(now).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("INSERT INTO a2a_message_receipts(principal,message_id,payload_identity,task_id,created_at) VALUES(?,?,?,?,?)").bind(&m.principal).bind(&m.message_id).bind(&m.payload_identity).bind(&m.task_id).bind(now).execute(&mut *tx).await.map_err(db)?;
        let task = sqlx::query("SELECT * FROM a2a_tasks WHERE principal=? AND task_id=?")
            .bind(&m.principal)
            .bind(&m.task_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)
            .and_then(row)?;
        tx.commit().await.map_err(db)?;
        Ok(AcceptResult::NewTask(task))
    }
    async fn claim_decision(&self, c: DecisionClaim) -> Result<ClaimResult, A2aTaskStoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let old=sqlx::query("SELECT message_id,payload_identity,decision FROM a2a_decision_claims WHERE principal=? AND task_id=? AND request_id=?").bind(&c.principal).bind(&c.task_id).bind(&c.request_id).fetch_optional(&mut *tx).await.map_err(db)?;
        use sqlx::Row;
        if let Some(r) = old {
            let mid: String = r.try_get(0).map_err(db)?;
            let identity: String = r.try_get(1).map_err(db)?;
            let decision: String = r.try_get(2).map_err(db)?;
            if mid != c.message_id || identity != c.payload_identity {
                return Err(A2aTaskStoreError::ClaimConflict);
            }
            let decision = json(decision)?;
            tx.commit().await.map_err(db)?;
            return Ok(ClaimResult::AlreadyApplied(decision));
        }
        let task = sqlx::query(
            "SELECT state,pending_request,messages FROM a2a_tasks WHERE principal=? AND task_id=?",
        )
        .bind(&c.principal)
        .bind(&c.task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(A2aTaskStoreError::NotFound)?;
        let state: String = task.try_get(0).map_err(db)?;
        let pending: Option<String> = task.try_get(1).map_err(db)?;
        let mut messages: Vec<Value> = json(task.try_get(2).map_err(db)?)?;
        if state != "input_required"
            || pending
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| {
                    v.get("requestId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .as_deref()
                != Some(&c.request_id)
        {
            return Err(A2aTaskStoreError::NotFound);
        }
        let used =
            sqlx::query("SELECT 1 FROM a2a_message_receipts WHERE principal=? AND message_id=?")
                .bind(&c.principal)
                .bind(&c.message_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if used.is_some() {
            return Err(A2aTaskStoreError::MessageConflict);
        }
        sqlx::query("INSERT INTO a2a_decision_claims(principal,task_id,request_id,message_id,payload_identity,decision) VALUES(?,?,?,?,?,?)").bind(&c.principal).bind(&c.task_id).bind(&c.request_id).bind(&c.message_id).bind(&c.payload_identity).bind(encode(&c.decision)?).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("INSERT INTO a2a_message_receipts(principal,message_id,payload_identity,task_id,created_at) VALUES(?,?,?,?,?)").bind(&c.principal).bind(&c.message_id).bind(&c.payload_identity).bind(&c.task_id).bind(chrono::Utc::now().timestamp_micros()).execute(&mut *tx).await.map_err(db)?;
        messages.push(c.decision.clone());
        sqlx::query("UPDATE a2a_tasks SET state='submitted',pending_request=NULL,messages=?,updated_at=? WHERE principal=? AND task_id=?").bind(encode(&messages)?).bind(chrono::Utc::now().timestamp_micros()).bind(&c.principal).bind(&c.task_id).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(ClaimResult::Claimed)
    }
    async fn lookup_applied_decision(
        &self,
        p: &str,
        id: &str,
        request_id: &str,
        message_id: &str,
        payload_identity: &str,
    ) -> Result<Option<A2aTask>, A2aTaskStoreError> {
        let prior=sqlx::query("SELECT d.message_id,d.payload_identity,r.task_id,r.payload_identity FROM a2a_decision_claims d JOIN a2a_message_receipts r ON r.principal=d.principal AND r.message_id=d.message_id WHERE d.principal=? AND d.task_id=? AND d.request_id=?")
            .bind(p).bind(id).bind(request_id).fetch_optional(&self.pool).await.map_err(db)?;
        let Some(prior) = prior else { return Ok(None) };
        use sqlx::Row;
        let stored_message: String = prior.try_get(0).map_err(db)?;
        let stored_payload: String = prior.try_get(1).map_err(db)?;
        let receipt_task: String = prior.try_get(2).map_err(db)?;
        let receipt_payload: String = prior.try_get(3).map_err(db)?;
        if stored_message != message_id
            || stored_payload != payload_identity
            || receipt_task != id
            || receipt_payload != payload_identity
        {
            return Err(A2aTaskStoreError::ClaimConflict);
        }
        self.get(p, id).await
    }
    async fn claim_execution(
        &self,
        p: &str,
        id: &str,
        claim: &str,
    ) -> Result<ClaimResult, A2aTaskStoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let prior = sqlx::query(
            "SELECT 1 FROM a2a_execution_claims WHERE principal=? AND task_id=? AND claim_id=?",
        )
        .bind(p)
        .bind(id)
        .bind(claim)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if prior.is_some() {
            tx.commit().await.map_err(db)?;
            return Ok(ClaimResult::AlreadyApplied(Value::String(claim.into())));
        }
        let r = sqlx::query(
            "SELECT state,execution_claim_id FROM a2a_tasks WHERE principal=? AND task_id=?",
        )
        .bind(p)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(A2aTaskStoreError::NotFound)?;
        use sqlx::Row;
        let state: String = r.try_get(0).map_err(db)?;
        let active: Option<String> = r.try_get(1).map_err(db)?;
        if active.is_some() {
            return Err(A2aTaskStoreError::ClaimConflict);
        }
        if state != "submitted" {
            return Err(A2aTaskStoreError::PreconditionFailed);
        }
        sqlx::query("INSERT INTO a2a_execution_claims(principal,task_id,claim_id,created_at) VALUES(?,?,?,?)")
            .bind(p).bind(id).bind(claim).bind(chrono::Utc::now().timestamp_micros()).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("UPDATE a2a_tasks SET state='running',execution_claim_id=?,pending_request=NULL,updated_at=? WHERE principal=? AND task_id=? AND execution_claim_id IS NULL")
            .bind(claim).bind(chrono::Utc::now().timestamp_micros()).bind(p).bind(id).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(ClaimResult::Claimed)
    }
    async fn get(&self, p: &str, id: &str) -> Result<Option<A2aTask>, A2aTaskStoreError> {
        sqlx::query("SELECT * FROM a2a_tasks WHERE principal=? AND task_id=?")
            .bind(p)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?
            .map(row)
            .transpose()
    }
    async fn list(&self, p: &str, q: TaskListQuery) -> Result<TaskPage, A2aTaskStoreError> {
        let lim = q.limit.clamp(1, 100) as i64;
        let total_size: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM a2a_tasks WHERE principal=? AND (? IS NULL OR context_id=?) AND (? IS NULL OR state=? OR (?='running' AND state='cancel_requested'))")
            .bind(p).bind(&q.context_id).bind(&q.context_id).bind(&q.state).bind(&q.state).bind(&q.state)
            .fetch_one(&self.pool).await.map_err(db)?;
        let rows = if let Some((t, id)) = q.before {
            sqlx::query("SELECT * FROM a2a_tasks WHERE principal=? AND (? IS NULL OR context_id=?) AND (? IS NULL OR state=? OR (?='running' AND state='cancel_requested')) AND (updated_at,task_id)<(?,?) ORDER BY updated_at DESC,task_id DESC LIMIT ?")
                .bind(p).bind(&q.context_id).bind(&q.context_id).bind(&q.state).bind(&q.state).bind(&q.state).bind(t).bind(id).bind(lim+1)
                .fetch_all(&self.pool).await.map_err(db)?
        } else {
            sqlx::query("SELECT * FROM a2a_tasks WHERE principal=? AND (? IS NULL OR context_id=?) AND (? IS NULL OR state=? OR (?='running' AND state='cancel_requested')) ORDER BY updated_at DESC,task_id DESC LIMIT ?")
                .bind(p).bind(&q.context_id).bind(&q.context_id).bind(&q.state).bind(&q.state).bind(&q.state).bind(lim+1)
                .fetch_all(&self.pool).await.map_err(db)?
        };
        let mut tasks = rows.into_iter().map(row).collect::<Result<Vec<_>, _>>()?;
        let has_more = tasks.len() > lim as usize;
        if has_more {
            tasks.pop();
        }
        let next = if has_more {
            tasks.last().map(|t| (t.updated_at, t.task_id.clone()))
        } else {
            None
        };
        Ok(TaskPage {
            tasks,
            next,
            total_size: total_size as u64,
        })
    }
    async fn cancel(&self, p: &str, id: &str) -> Result<Option<A2aTask>, A2aTaskStoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let changed=sqlx::query("UPDATE a2a_tasks SET state=CASE WHEN execution_claim_id IS NULL THEN 'canceled' ELSE 'cancel_requested' END,pending_request=NULL,updated_at=? WHERE principal=? AND task_id=? AND state NOT IN ('completed','failed','canceled','cancel_requested')").bind(chrono::Utc::now().timestamp_micros()).bind(p).bind(id).execute(&mut *tx).await.map_err(db)?;
        let task = sqlx::query("SELECT * FROM a2a_tasks WHERE principal=? AND task_id=?")
            .bind(p)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
            .map(row)
            .transpose()?;
        tx.commit().await.map_err(db)?;
        if changed.rows_affected() == 0 && task.is_none() {
            return Ok(None);
        }
        Ok(task)
    }
    async fn update(
        &self,
        p: &str,
        id: &str,
        estate: Option<&str>,
        ecp: Option<&str>,
        u: TaskUpdate,
    ) -> Result<bool, A2aTaskStoreError> {
        let row = sqlx::query(
            "SELECT state,checkpoint_id FROM a2a_tasks WHERE principal=? AND task_id=?",
        )
        .bind(p)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        let Some(row) = row else { return Ok(false) };
        use sqlx::Row;
        if estate.is_some_and(|s| row.get::<String, _>(0) != s)
            || ecp.is_some_and(|s| row.get::<Option<String>, _>(1).as_deref() != Some(s))
        {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        let result=sqlx::query("UPDATE a2a_tasks SET state=COALESCE(?,state),session_id=COALESCE(?,session_id),checkpoint_id=COALESCE(?,checkpoint_id),checkpoint=COALESCE(?,checkpoint),pending_request=CASE WHEN ? THEN NULL ELSE COALESCE(?,pending_request) END,artifacts=COALESCE(?,artifacts),execution_claim_id=CASE WHEN ?='input_required' THEN NULL ELSE execution_claim_id END,updated_at=? WHERE principal=? AND task_id=? AND state=? AND checkpoint_id IS ?").bind(u.state.clone()).bind(u.session_id).bind(u.checkpoint_id).bind(u.checkpoint.map(|v|encode(&v)).transpose()?).bind(u.clear_pending_request).bind(u.pending_request.map(|v|encode(&v)).transpose()?).bind(u.artifacts.map(|v|encode(&v)).transpose()?).bind(u.state).bind(chrono::Utc::now().timestamp_micros()).bind(p).bind(id).bind(row.get::<String,_>(0)).bind(row.get::<Option<String>,_>(1)).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(result.rows_affected() == 1)
    }
}
