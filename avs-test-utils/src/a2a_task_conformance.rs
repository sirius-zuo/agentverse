use agentverse_memory::a2a_task::{
    A2aMessage, A2aTaskStore, ClaimResult, DecisionClaim, TaskListQuery, TaskUpdate,
};
use serde_json::json;
use std::{
    future::Future,
    sync::{Arc, OnceLock},
};

fn scoped(value: &str) -> String {
    static PREFIX: OnceLock<String> = OnceLock::new();
    format!(
        "{}-{value}",
        PREFIX.get_or_init(|| std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .to_string())
    )
}

fn message(principal: &str, id: &str, identity: &str, task_id: &str) -> A2aMessage {
    A2aMessage {
        principal: scoped(principal),
        message_id: scoped(id),
        payload_identity: identity.into(),
        task_id: scoped(task_id),
        context_id: scoped(&format!("ctx-{task_id}")),
        session_id: Some(scoped(&format!("session-{task_id}"))),
        input: json!({"text": "hello"}),
    }
}

pub async fn run_a2a_task_contract<S, F, Fut>(make: F)
where
    S: A2aTaskStore + 'static,
    F: Fn() -> Fut,
    Fut: Future<Output = S>,
{
    let store = Arc::new(make().await);
    let first = store
        .accept(message("alice", "m1", "body-1", "t1"))
        .await
        .unwrap();
    let task = first.task().clone();
    assert!(first.is_new());

    // Concurrent duplicate sends create one task and one durable receipt.
    let mut joins = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let store = store.clone();
        joins.spawn(async move {
            store
                .accept(message("alice", "race", "race-body", "race-task"))
                .await
                .unwrap()
        });
    }
    let mut race_ids = Vec::new();
    let mut race_new = 0;
    while let Some(joined) = joins.join_next().await {
        let accepted = joined.unwrap();
        if accepted.is_new() {
            race_new += 1;
        }
        race_ids.push(accepted.task().task_id.clone());
    }
    assert_eq!(race_new, 1);
    assert!(race_ids.iter().all(|id| id == &scoped("race-task")));

    // A new task in a caller's existing context inherits its persisted native session.
    let mut same_context = message(
        "alice",
        "context-second",
        "context-second-body",
        "context-task",
    );
    same_context.context_id = task.context_id.clone();
    same_context.session_id = None;
    let context_task = store.accept(same_context).await.unwrap();
    assert_eq!(context_task.task().session_id, task.session_id);

    // Same message identity is idempotent; a changed payload is a conflict.
    assert_eq!(
        store
            .accept(message("alice", "m1", "body-1", "ignored"))
            .await
            .unwrap()
            .task()
            .task_id,
        scoped("t1")
    );
    assert!(store
        .accept(message("alice", "m1", "body-other", "t2"))
        .await
        .is_err());

    // Owners are isolated, including list and get.
    assert!(store
        .get(&scoped("bob"), &scoped("t1"))
        .await
        .unwrap()
        .is_none());
    store
        .accept(message("bob", "m1", "body-1", "t1"))
        .await
        .unwrap();
    assert_eq!(
        store
            .list(
                &scoped("alice"),
                TaskListQuery {
                    limit: 1,
                    before: None,
                    context_id: None,
                    state: None,
                }
            )
            .await
            .unwrap()
            .tasks
            .len(),
        1
    );

    // Protocol WORKING filters include tasks whose cancellation is in flight.
    store
        .accept(message("worker", "active", "active-body", "active-task"))
        .await
        .unwrap();
    store
        .claim_execution(&scoped("worker"), &scoped("active-task"), "worker-claim")
        .await
        .unwrap();
    assert_eq!(
        store
            .cancel(&scoped("worker"), &scoped("active-task"))
            .await
            .unwrap()
            .unwrap()
            .state,
        "cancel_requested"
    );
    let working = store
        .list(
            &scoped("worker"),
            TaskListQuery {
                limit: 10,
                before: None,
                context_id: None,
                state: Some("running".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(working.tasks.len(), 1);
    assert_eq!(working.tasks[0].state, "cancel_requested");

    // Stable keyset pagination.
    for (id, task_id) in [("m2", "t2"), ("m3", "t3")] {
        store
            .accept(message("alice", id, id, task_id))
            .await
            .unwrap();
    }
    let page1 = store
        .list(
            &scoped("alice"),
            TaskListQuery {
                limit: 2,
                before: None,
                context_id: None,
                state: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(page1.tasks.len(), 2);
    let page2 = store
        .list(
            &scoped("alice"),
            TaskListQuery {
                limit: 2,
                before: page1.next,
                context_id: None,
                state: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(page2.tasks.len(), 2);
    let page_ids: std::collections::HashSet<_> = page1
        .tasks
        .iter()
        .chain(&page2.tasks)
        .map(|task| task.task_id.clone())
        .collect();
    assert_eq!(page_ids.len(), 4);

    store
        .accept(message(
            "alice",
            "text-start",
            "text-start-body",
            "text-task",
        ))
        .await
        .unwrap();
    // Session creation may follow durable task acceptance; its association is then CAS-updated.
    let mut awaiting_session = message(
        "alice",
        "sessionless-start",
        "sessionless-body",
        "sessionless-task",
    );
    awaiting_session.session_id = None;
    assert_eq!(
        store
            .accept(awaiting_session)
            .await
            .unwrap()
            .task()
            .session_id,
        None
    );
    let mut attach_session = TaskUpdate::default();
    attach_session.session_id = Some(scoped("created-session"));
    assert!(store
        .update(
            &scoped("alice"),
            &scoped("sessionless-task"),
            Some("submitted"),
            None,
            attach_session
        )
        .await
        .unwrap());
    assert_eq!(
        store
            .get(&scoped("alice"), &scoped("sessionless-task"))
            .await
            .unwrap()
            .unwrap()
            .session_id,
        Some(scoped("created-session"))
    );

    // A distinct text follow-up is durably attached to the same task and resumes its gate.
    let mut text_gate = TaskUpdate::default();
    text_gate.state = Some("input_required".into());
    text_gate.pending_request = Some(json!({"requestId":scoped("text-gate")}));
    store
        .update(
            &scoped("alice"),
            &scoped("text-task"),
            None,
            None,
            text_gate,
        )
        .await
        .unwrap();
    let mut text_reply = message("alice", "text-answer", "text-body", "text-task");
    text_reply.session_id = None;
    text_reply.input = json!({"text":"continue in prose"});
    let text_result = store.accept(text_reply).await.unwrap();
    assert!(!text_result.is_new());
    assert_eq!(text_result.task().state, "submitted");
    assert_eq!(text_result.task().messages.len(), 2);
    assert_eq!(text_result.task().pending_request, None);

    // Exactly one decision claim can resume a pending request; identical retries
    // report the recorded decision and cannot execute again.
    let mut task_update = TaskUpdate::default();
    task_update.state = Some("input_required".into());
    task_update.pending_request = Some(json!({"requestId":scoped("r1")}));
    store
        .update(&scoped("alice"), &scoped("t1"), None, None, task_update)
        .await
        .unwrap();
    let claim = DecisionClaim {
        principal: scoped("alice"),
        task_id: scoped("t1"),
        request_id: scoped("r1"),
        message_id: scoped("answer-1"),
        payload_identity: "answer-body".into(),
        decision: json!({"text":"continue"}),
    };
    let mut joins = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let store = store.clone();
        let claim = claim.clone();
        joins.spawn(async move { store.claim_decision(claim).await.unwrap() });
    }
    let mut claimed = 0;
    let mut applied = 0;
    while let Some(joined) = joins.join_next().await {
        let outcome = joined.unwrap();
        if outcome.is_claimed() {
            claimed += 1;
        }
        if outcome.is_already_applied() {
            applied += 1;
        }
    }
    assert_eq!(claimed, 1);
    assert_eq!(applied, 7);
    assert!(store
        .lookup_applied_decision(
            &claim.principal,
            &claim.task_id,
            &claim.request_id,
            &claim.message_id,
            &claim.payload_identity,
        )
        .await
        .unwrap()
        .is_some());
    assert!(store
        .lookup_applied_decision(
            &claim.principal,
            &claim.task_id,
            &claim.request_id,
            "different-message",
            &claim.payload_identity,
        )
        .await
        .is_err());
    let mut conflicting = claim.clone();
    conflicting.payload_identity = "other".into();
    assert!(store.claim_decision(conflicting).await.is_err());

    // Cancellation and execution are fenced against one another.
    store
        .accept(message(
            "alice",
            "cancel-start",
            "cancel-body",
            "cancel-task",
        ))
        .await
        .unwrap();
    let claim_store = store.clone();
    let cancel_store = store.clone();
    let claim_future = tokio::spawn(async move {
        claim_store
            .claim_execution(
                &scoped("alice"),
                &scoped("cancel-task"),
                &scoped("cancel-driver"),
            )
            .await
    });
    let cancel_future = tokio::spawn(async move {
        cancel_store
            .cancel(&scoped("alice"), &scoped("cancel-task"))
            .await
    });
    let claim_result = claim_future.await.unwrap();
    let canceled_task = cancel_future.await.unwrap().unwrap().unwrap();
    match canceled_task.execution_claim_id {
        Some(_) => assert_eq!(canceled_task.state, "cancel_requested"),
        None => assert_eq!(canceled_task.state, "canceled"),
    }
    assert!(store
        .claim_execution(
            &scoped("alice"),
            &scoped("cancel-task"),
            &scoped("another-driver")
        )
        .await
        .is_err());
    assert!(claim_result.is_ok() || canceled_task.state == "canceled");

    // Persist the claim before execution, then reopen before any side effect.
    let exec = store
        .claim_execution(&scoped("alice"), &scoped("race-task"), &scoped("driver-1"))
        .await
        .unwrap();
    assert!(exec.is_claimed());
    let resumed_claim = store
        .claim_execution(&scoped("alice"), &scoped("race-task"), &scoped("driver-1"))
        .await
        .unwrap();
    assert!(resumed_claim.is_already_applied());
    assert!(store
        .claim_execution(&scoped("alice"), &scoped("race-task"), &scoped("driver-2"))
        .await
        .is_err());
    drop(store);
    let reopened_after_claim = make().await;
    let claimed = reopened_after_claim
        .get(&scoped("alice"), &scoped("race-task"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claimed.execution_claim_id.as_deref(),
        Some(scoped("driver-1").as_str())
    );
    assert_eq!(claimed.state, "running");

    // Persist a checkpoint before publishing its corresponding task state, then reopen.
    let mut checkpoint_update = TaskUpdate::default();
    checkpoint_update.state = Some("input_required".into());
    checkpoint_update.checkpoint_id = Some(scoped("checkpoint-1"));
    checkpoint_update.checkpoint = Some(json!({"step":3}));
    checkpoint_update.artifacts = Some(vec![json!({"name":"result.txt"})]);
    checkpoint_update.pending_request = Some(json!({"requestId":scoped("gate-2")}));
    assert!(reopened_after_claim
        .update(
            &scoped("alice"),
            &scoped("race-task"),
            Some("running"),
            None,
            checkpoint_update
        )
        .await
        .unwrap());
    drop(reopened_after_claim);
    let reopened = make().await;
    assert_eq!(
        reopened
            .get(&scoped("alice"), &task.task_id)
            .await
            .unwrap()
            .unwrap()
            .session_id,
        task.session_id
    );
    assert_eq!(
        reopened
            .accept(message("alice", "m1", "body-1", "ignored"))
            .await
            .unwrap()
            .task()
            .task_id,
        scoped("t1")
    );
    let recovered = reopened
        .get(&scoped("alice"), &scoped("race-task"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.execution_claim_id, None);
    assert_eq!(recovered.state, "input_required");
    assert_eq!(
        recovered.checkpoint_id.as_deref(),
        Some(scoped("checkpoint-1").as_str())
    );
    assert_eq!(
        recovered.pending_request.as_ref().unwrap()["requestId"],
        scoped("gate-2")
    );
    assert_eq!(recovered.artifacts, vec![json!({"name":"result.txt"})]);
    assert_eq!(recovered.immutable_input, json!({"text":"hello"}));
    assert!(matches!(
        reopened.claim_decision(claim).await.unwrap(),
        ClaimResult::AlreadyApplied(_)
    ));
    assert!(reopened
        .lookup_applied_decision(
            &scoped("alice"),
            &scoped("t1"),
            &scoped("r1"),
            &scoped("answer-1"),
            "answer-body",
        )
        .await
        .unwrap()
        .is_some());
    let gate_claim = DecisionClaim {
        principal: scoped("alice"),
        task_id: scoped("race-task"),
        request_id: scoped("gate-2"),
        message_id: scoped("gate-2-answer"),
        payload_identity: "gate-2-body".into(),
        decision: json!({"optionId":"allow_once"}),
    };
    assert!(matches!(
        reopened.claim_decision(gate_claim).await.unwrap(),
        ClaimResult::Claimed
    ));
    assert!(matches!(
        reopened
            .claim_execution(&scoped("alice"), &scoped("race-task"), &scoped("driver-1"))
            .await
            .unwrap(),
        ClaimResult::AlreadyApplied(_)
    ));
    assert!(matches!(
        reopened
            .claim_execution(&scoped("alice"), &scoped("race-task"), &scoped("driver-2"))
            .await
            .unwrap(),
        ClaimResult::Claimed
    ));
}
