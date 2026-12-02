use agentverse_memory::a2a_task::{
    A2aMessage, A2aTask, A2aTaskStore, A2aTaskStoreError, AcceptResult, ClaimResult, DecisionClaim,
    TaskListQuery, TaskPage, TaskUpdate,
};
use async_trait::async_trait;
use serde_json::Value;
use sqlx::{postgres::PgRow, PgPool, Row};

#[derive(Clone)]
pub struct PostgresA2aTaskStore {
    pool: PgPool,
}
impl PostgresA2aTaskStore {
    pub async fn new(url: &str) -> Result<Self, A2aTaskStoreError> {
        let pool = PgPool::connect(url).await.map_err(db)?;
        Self::from_pool(pool).await
    }
    pub async fn from_pool(pool: PgPool) -> Result<Self, A2aTaskStoreError> {
        let s = Self { pool };
        s.migrate().await?;
        Ok(s)
    }
    async fn migrate(&self) -> Result<(), A2aTaskStoreError> {
        let version_table:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema=current_schema() AND table_name='a2a_task_schema')").fetch_one(&self.pool).await.map_err(db)?;
        if version_table {
            let v: i32 = sqlx::query_scalar("SELECT version FROM a2a_task_schema LIMIT 1")
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?
                .ok_or_else(|| {
                    A2aTaskStoreError::Database(
                        "incompatible A2A task schema: missing version".into(),
                    )
                })?;
            if v != 3 {
                return Err(A2aTaskStoreError::Database(format!(
                    "incompatible A2A task schema version {v}; expected 3"
                )));
            }
            let complete:bool=sqlx::query_scalar("SELECT COUNT(*)=4 FROM information_schema.tables WHERE table_schema=current_schema() AND table_name IN ('a2a_tasks','a2a_message_receipts','a2a_decision_claims','a2a_execution_claims')").fetch_one(&self.pool).await.map_err(db)?;
            if !complete {
                return Err(A2aTaskStoreError::Database(
                    "incompatible incomplete A2A task schema; database preserved".into(),
                ));
            }
            return Ok(());
        }
        let found:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema=current_schema() AND table_name IN ('a2a_tasks','a2a_message_receipts','a2a_decision_claims','a2a_execution_claims'))").fetch_one(&self.pool).await.map_err(db)?;
        if found {
            return Err(A2aTaskStoreError::Database(
                "incompatible partial A2A task schema; database preserved".into(),
            ));
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("CREATE TABLE a2a_task_schema(version INTEGER NOT NULL)")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("INSERT INTO a2a_task_schema(version) VALUES (3)")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("CREATE TABLE a2a_tasks(principal TEXT NOT NULL,task_id TEXT NOT NULL,context_id TEXT NOT NULL,session_id TEXT,state TEXT NOT NULL,immutable_input JSONB NOT NULL,messages JSONB NOT NULL,checkpoint_id TEXT,checkpoint JSONB,pending_request JSONB,artifacts JSONB NOT NULL,execution_claim_id TEXT,created_at BIGINT NOT NULL,updated_at BIGINT NOT NULL,PRIMARY KEY(principal,task_id))").execute(&mut *tx).await.map_err(db)?;
        sqlx::query(
            "CREATE INDEX a2a_tasks_page ON a2a_tasks(principal,created_at DESC,task_id DESC)",
        )
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query("CREATE TABLE a2a_message_receipts(principal TEXT NOT NULL,message_id TEXT NOT NULL,payload_identity TEXT NOT NULL,task_id TEXT NOT NULL,created_at BIGINT NOT NULL,PRIMARY KEY(principal,message_id))").execute(&mut *tx).await.map_err(db)?;
        sqlx::query("CREATE TABLE a2a_decision_claims(principal TEXT NOT NULL,task_id TEXT NOT NULL,request_id TEXT NOT NULL,message_id TEXT NOT NULL,payload_identity TEXT NOT NULL,decision JSONB NOT NULL,PRIMARY KEY(principal,task_id,request_id),UNIQUE(principal,message_id))").execute(&mut *tx).await.map_err(db)?;
        sqlx::query("CREATE TABLE a2a_execution_claims(principal TEXT NOT NULL,task_id TEXT NOT NULL,claim_id TEXT NOT NULL,created_at BIGINT NOT NULL,PRIMARY KEY(principal,task_id,claim_id))").execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)
    }
}
fn db(e: impl std::fmt::Display) -> A2aTaskStoreError {
    A2aTaskStoreError::Database(e.to_string())
}
fn row(r: PgRow) -> Result<A2aTask, A2aTaskStoreError> {
    Ok(A2aTask {
        principal: r.try_get("principal").map_err(db)?,
        task_id: r.try_get("task_id").map_err(db)?,
        context_id: r.try_get("context_id").map_err(db)?,
        session_id: r.try_get("session_id").map_err(db)?,
        state: r.try_get("state").map_err(db)?,
        immutable_input: r.try_get("immutable_input").map_err(db)?,
        messages: serde_json::from_value::<Vec<Value>>(r.try_get("messages").map_err(db)?)
            .map_err(db)?,
        checkpoint_id: r.try_get("checkpoint_id").map_err(db)?,
        checkpoint: r.try_get("checkpoint").map_err(db)?,
        pending_request: r.try_get("pending_request").map_err(db)?,
        artifacts: serde_json::from_value::<Vec<Value>>(r.try_get("artifacts").map_err(db)?)
            .map_err(db)?,
        execution_claim_id: r.try_get("execution_claim_id").map_err(db)?,
        created_at: r.try_get("created_at").map_err(db)?,
        updated_at: r.try_get("updated_at").map_err(db)?,
    })
}
#[async_trait]
impl A2aTaskStore for PostgresA2aTaskStore {
    async fn accept(&self, m: A2aMessage) -> Result<AcceptResult, A2aTaskStoreError> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))")
            .bind(&m.principal)
            .bind(&m.context_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let inserted=sqlx::query("INSERT INTO a2a_message_receipts(principal,message_id,payload_identity,task_id,created_at) VALUES($1,$2,$3,$4,$5) ON CONFLICT(principal,message_id) DO NOTHING RETURNING task_id").bind(&m.principal).bind(&m.message_id).bind(&m.payload_identity).bind(&m.task_id).bind(chrono::Utc::now().timestamp_micros()).fetch_optional(&mut *tx).await.map_err(db)?;
        if inserted.is_none() {
            let r=sqlx::query("SELECT payload_identity,task_id FROM a2a_message_receipts WHERE principal=$1 AND message_id=$2").bind(&m.principal).bind(&m.message_id).fetch_one(&mut *tx).await.map_err(db)?;
            let identity: String = r.try_get(0).map_err(db)?;
            if identity != m.payload_identity {
                return Err(A2aTaskStoreError::MessageConflict);
            }
            let id: String = r.try_get(1).map_err(db)?;
            let task = sqlx::query("SELECT * FROM a2a_tasks WHERE principal=$1 AND task_id=$2")
                .bind(&m.principal)
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)
                .and_then(row)?;
            tx.commit().await.map_err(db)?;
            return Ok(AcceptResult::ExistingTask(task));
        }
        let existing =
            sqlx::query("SELECT * FROM a2a_tasks WHERE principal=$1 AND task_id=$2 FOR UPDATE")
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
            task.messages.push(m.input);
            sqlx::query("UPDATE a2a_tasks SET state='submitted',session_id=COALESCE(session_id,$1),pending_request=NULL,messages=$2,updated_at=$3 WHERE principal=$4 AND task_id=$5 AND state='input_required'").bind(m.session_id).bind(Value::Array(task.messages)).bind(now).bind(&m.principal).bind(&m.task_id).execute(&mut *tx).await.map_err(db)?;
            let task = sqlx::query("SELECT * FROM a2a_tasks WHERE principal=$1 AND task_id=$2")
                .bind(&m.principal)
                .bind(&m.task_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)
                .and_then(row)?;
            tx.commit().await.map_err(db)?;
            return Ok(AcceptResult::ExistingTask(task));
        }
        let session_id = if let Some(session_id) = m.session_id.clone() {
            Some(session_id)
        } else {
            sqlx::query_scalar::<_, Option<String>>("SELECT session_id FROM a2a_tasks WHERE principal=$1 AND context_id=$2 AND session_id IS NOT NULL ORDER BY created_at DESC LIMIT 1")
                .bind(&m.principal).bind(&m.context_id).fetch_optional(&mut *tx).await.map_err(db)?.flatten()
        };
        sqlx::query("INSERT INTO a2a_tasks(principal,task_id,context_id,session_id,state,immutable_input,messages,artifacts,created_at,updated_at) VALUES($1,$2,$3,$4,'submitted',$5,jsonb_build_array($5),'[]'::jsonb,$6,$6)").bind(&m.principal).bind(&m.task_id).bind(&m.context_id).bind(session_id).bind(m.input).bind(now).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        self.get(&m.principal, &m.task_id)
            .await?
            .map(AcceptResult::NewTask)
            .ok_or(A2aTaskStoreError::NotFound)
    }
    async fn claim_decision(&self, c: DecisionClaim) -> Result<ClaimResult, A2aTaskStoreError> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let task=sqlx::query("SELECT state,pending_request,messages FROM a2a_tasks WHERE principal=$1 AND task_id=$2 FOR UPDATE").bind(&c.principal).bind(&c.task_id).fetch_optional(&mut *tx).await.map_err(db)?.ok_or(A2aTaskStoreError::NotFound)?;
        let state: String = task.try_get(0).map_err(db)?;
        let pending: Option<Value> = task.try_get(1).map_err(db)?;
        let mut messages: Vec<Value> =
            serde_json::from_value(task.try_get(2).map_err(db)?).map_err(db)?;
        let old=sqlx::query("SELECT message_id,payload_identity,decision FROM a2a_decision_claims WHERE principal=$1 AND task_id=$2 AND request_id=$3").bind(&c.principal).bind(&c.task_id).bind(&c.request_id).fetch_optional(&mut *tx).await.map_err(db)?;
        if let Some(old) = old {
            let id: String = old.try_get(0).map_err(db)?;
            let identity: String = old.try_get(1).map_err(db)?;
            let decision: Value = old.try_get(2).map_err(db)?;
            if id != c.message_id || identity != c.payload_identity {
                return Err(A2aTaskStoreError::ClaimConflict);
            }
            tx.commit().await.map_err(db)?;
            return Ok(ClaimResult::AlreadyApplied(decision));
        }
        if state != "input_required"
            || pending
                .as_ref()
                .and_then(|v| v.get("requestId"))
                .and_then(Value::as_str)
                != Some(&c.request_id)
        {
            return Err(A2aTaskStoreError::NotFound);
        }
        let inserted=sqlx::query("INSERT INTO a2a_decision_claims(principal,task_id,request_id,message_id,payload_identity,decision) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING RETURNING decision").bind(&c.principal).bind(&c.task_id).bind(&c.request_id).bind(&c.message_id).bind(&c.payload_identity).bind(&c.decision).fetch_optional(&mut *tx).await.map_err(db)?;
        if inserted.is_none() {
            return Err(A2aTaskStoreError::ClaimConflict);
        }
        let receipt=sqlx::query("INSERT INTO a2a_message_receipts(principal,message_id,payload_identity,task_id,created_at) VALUES($1,$2,$3,$4,$5) ON CONFLICT(principal,message_id) DO NOTHING RETURNING payload_identity").bind(&c.principal).bind(&c.message_id).bind(&c.payload_identity).bind(&c.task_id).bind(chrono::Utc::now().timestamp_micros()).fetch_optional(&mut *tx).await.map_err(db)?;
        if receipt.is_none() {
            return Err(A2aTaskStoreError::MessageConflict);
        }
        messages.push(c.decision.clone());
        sqlx::query("UPDATE a2a_tasks SET state='submitted',pending_request=NULL,messages=$1,updated_at=$2 WHERE principal=$3 AND task_id=$4").bind(Value::Array(messages)).bind(chrono::Utc::now().timestamp_micros()).bind(&c.principal).bind(&c.task_id).execute(&mut *tx).await.map_err(db)?;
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
        let prior=sqlx::query("SELECT d.message_id,d.payload_identity,r.task_id,r.payload_identity FROM a2a_decision_claims d JOIN a2a_message_receipts r ON r.principal=d.principal AND r.message_id=d.message_id WHERE d.principal=$1 AND d.task_id=$2 AND d.request_id=$3")
            .bind(p).bind(id).bind(request_id).fetch_optional(&self.pool).await.map_err(db)?;
        let Some(prior) = prior else { return Ok(None) };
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
        let mut tx = self.pool.begin().await.map_err(db)?;
        let r = sqlx::query("SELECT state,execution_claim_id FROM a2a_tasks WHERE principal=$1 AND task_id=$2 FOR UPDATE")
            .bind(p).bind(id).fetch_optional(&mut *tx).await.map_err(db)?.ok_or(A2aTaskStoreError::NotFound)?;
        let state: String = r.try_get(0).map_err(db)?;
        let active: Option<String> = r.try_get(1).map_err(db)?;
        let prior = sqlx::query(
            "SELECT 1 FROM a2a_execution_claims WHERE principal=$1 AND task_id=$2 AND claim_id=$3",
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
        if active.is_some() {
            return Err(A2aTaskStoreError::ClaimConflict);
        }
        if state != "submitted" {
            return Err(A2aTaskStoreError::PreconditionFailed);
        }
        sqlx::query("INSERT INTO a2a_execution_claims(principal,task_id,claim_id,created_at) VALUES($1,$2,$3,$4)")
            .bind(p).bind(id).bind(claim).bind(chrono::Utc::now().timestamp_micros()).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("UPDATE a2a_tasks SET state='running',execution_claim_id=$1,pending_request=NULL,updated_at=$2 WHERE principal=$3 AND task_id=$4 AND execution_claim_id IS NULL")
            .bind(claim).bind(chrono::Utc::now().timestamp_micros()).bind(p).bind(id).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(ClaimResult::Claimed)
    }
    async fn get(&self, p: &str, id: &str) -> Result<Option<A2aTask>, A2aTaskStoreError> {
        sqlx::query("SELECT * FROM a2a_tasks WHERE principal=$1 AND task_id=$2")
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
        let total_size: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM a2a_tasks WHERE principal=$1 AND ($2::text IS NULL OR context_id=$2) AND ($3::text IS NULL OR state=$3 OR ($3='running' AND state='cancel_requested'))")
            .bind(p).bind(&q.context_id).bind(&q.state).fetch_one(&self.pool).await.map_err(db)?;
        let rows = if let Some((t, id)) = q.before {
            sqlx::query("SELECT * FROM a2a_tasks WHERE principal=$1 AND ($2::text IS NULL OR context_id=$2) AND ($3::text IS NULL OR state=$3 OR ($3='running' AND state='cancel_requested')) AND (updated_at,task_id)<($4,$5) ORDER BY updated_at DESC,task_id DESC LIMIT $6")
                .bind(p).bind(&q.context_id).bind(&q.state).bind(t).bind(id).bind(lim+1).fetch_all(&self.pool).await.map_err(db)?
        } else {
            sqlx::query("SELECT * FROM a2a_tasks WHERE principal=$1 AND ($2::text IS NULL OR context_id=$2) AND ($3::text IS NULL OR state=$3 OR ($3='running' AND state='cancel_requested')) ORDER BY updated_at DESC,task_id DESC LIMIT $4")
                .bind(p).bind(&q.context_id).bind(&q.state).bind(lim+1).fetch_all(&self.pool).await.map_err(db)?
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
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("UPDATE a2a_tasks SET state=CASE WHEN execution_claim_id IS NULL THEN 'canceled' ELSE 'cancel_requested' END,pending_request=NULL,updated_at=$1 WHERE principal=$2 AND task_id=$3 AND state NOT IN ('completed','failed','canceled','cancel_requested')").bind(chrono::Utc::now().timestamp_micros()).bind(p).bind(id).execute(&mut *tx).await.map_err(db)?;
        let task = sqlx::query("SELECT * FROM a2a_tasks WHERE principal=$1 AND task_id=$2")
            .bind(p)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
            .map(row)
            .transpose()?;
        tx.commit().await.map_err(db)?;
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
        let mut tx = self.pool.begin().await.map_err(db)?;
        let state=sqlx::query("SELECT state,checkpoint_id FROM a2a_tasks WHERE principal=$1 AND task_id=$2 FOR UPDATE").bind(p).bind(id).fetch_optional(&mut *tx).await.map_err(db)?;
        let Some(r) = state else { return Ok(false) };
        let old: String = r.try_get(0).map_err(db)?;
        let oldcp: Option<String> = r.try_get(1).map_err(db)?;
        if estate.is_some_and(|s| old != s) || ecp.is_some_and(|s| oldcp.as_deref() != Some(s)) {
            return Ok(false);
        }
        sqlx::query("UPDATE a2a_tasks SET state=COALESCE($1,state),session_id=COALESCE($2,session_id),checkpoint_id=COALESCE($3,checkpoint_id),checkpoint=COALESCE($4,checkpoint),pending_request=CASE WHEN $5 THEN NULL ELSE COALESCE($6,pending_request) END,artifacts=COALESCE($7,artifacts),execution_claim_id=CASE WHEN $8='input_required' THEN NULL ELSE execution_claim_id END,updated_at=$9 WHERE principal=$10 AND task_id=$11").bind(u.state.clone()).bind(u.session_id).bind(u.checkpoint_id).bind(u.checkpoint).bind(u.clear_pending_request).bind(u.pending_request).bind(u.artifacts.map(Value::Array)).bind(u.state).bind(chrono::Utc::now().timestamp_micros()).bind(p).bind(id).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }
}
