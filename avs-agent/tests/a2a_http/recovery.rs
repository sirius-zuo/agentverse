use super::*;

#[tokio::test]
async fn startup_recovers_unclaimed_submission_and_surfaces_claimed_uncertainty() {
    let dir = tempfile::tempdir().unwrap();
    let tasks_url = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions_url = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let store = SqliteA2aTaskStore::new(&tasks_url).await.unwrap();
    let message = json!({"messageId":"recover-message","role":"ROLE_USER","contextId":"recover-context","parts":[{"text":"recover me"}]});
    store
        .accept(A2aMessage {
            principal: "local".into(),
            message_id: "recover-message".into(),
            payload_identity: "recover-body".into(),
            task_id: "recover-task".into(),
            context_id: "recover-context".into(),
            session_id: None,
            input: message,
        })
        .await
        .unwrap();
    let claimed = store.accept(A2aMessage { principal: "local".into(), message_id: "claimed-message".into(), payload_identity: "claimed-body".into(), task_id: "claimed-task".into(), context_id: "claimed-context".into(), session_id: Some(uuid::Uuid::new_v4().to_string()), input: json!({"messageId":"claimed-message","role":"ROLE_USER","parts":[{"text":"possibly ran"}]}) }).await.unwrap();
    store
        .claim_execution("local", &claimed.task().task_id, "worker-crashed")
        .await
        .unwrap();
    drop(store);

    let app = app_with(&tasks_url, &sessions_url, Arc::new(Deterministic), None).await;
    let mut recovered = Value::Null;
    let mut uncertain = Value::Null;
    for _ in 0..100 {
        let (_, r) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(76, "GetTask", json!({"id":"recover-task"}))),
            Some("1.0"),
        )
        .await;
        recovered = r;
        let (_, u) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(77, "GetTask", json!({"id":"claimed-task"}))),
            Some("1.0"),
        )
        .await;
        uncertain = u;
        if recovered["result"]["status"]["state"] == "TASK_STATE_COMPLETED"
            && uncertain["result"]["status"]["state"] == "TASK_STATE_FAILED"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        recovered["result"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{recovered}"
    );
    assert_eq!(
        uncertain["result"]["status"]["state"], "TASK_STATE_FAILED",
        "{uncertain}"
    );
    assert!(uncertain["result"]["status"]["message"]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("automatic replay was suppressed"));
}

#[tokio::test]
async fn startup_recovers_native_interrupt_only_for_matching_execution_claim() {
    let dir = tempfile::tempdir().unwrap();
    let tasks_url = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions_url = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let sessions = SqliteSessionMemory::new(&sessions_url).await.unwrap();
    let session = sessions.create("local").await.unwrap();
    let phase_session = sessions.create("local").await.unwrap();
    let tasks = SqliteA2aTaskStore::new(&tasks_url).await.unwrap();
    let kind = InterruptKind::ToolApproval {
        tool_name: "demo_tool".into(),
        args: json!({"path":"report.txt"}),
    };
    let approval_id = uuid::Uuid::new_v4();
    let exact_claim = "claim-for-this-task";
    let unrelated_claim = "claim-for-another-task";
    let interrupted = |claim_id: &str, task_id: &str| {
        serde_json::to_string(&json!({
            "A2aExecution": {
                "claim_id": claim_id,
                "principal": "local",
                "task_id": task_id,
                "decision_ttl_seconds": null,
                "expires_at": "2030-01-01T00:00:00+00:00",
                "interrupt": {
                    "PendingToolCall": {
                        "approval_id": approval_id.to_string(),
                        "kind_json": serde_json::to_string(&kind).unwrap(),
                        "history_json": "[]",
                        "pending_calls_json": "[]",
                        "active_tool_names": [],
                        "skill_context_json": null,
                    },
                },
            },
        }))
        .unwrap()
    };
    sessions
        .set_interrupted_state(
            session.id,
            Some(&interrupted(exact_claim, "checkpoint-task")),
        )
        .await
        .unwrap();
    let phase_claim = "claim-for-phase-task";
    let phase_approval_id = uuid::Uuid::new_v4();
    let phase_state = json!({
        "A2aExecution": {
            "principal": "local",
            "task_id": "phase-task",
            "claim_id": phase_claim,
            "decision_ttl_seconds": null,
            "expires_at": "2030-01-02T00:00:00+00:00",
            "interrupt": {
                "PendingPhaseGate": {
                    "approval_id": phase_approval_id.to_string(),
                    "transition_json": serde_json::to_string(&json!({
                        "next_skill": "skill-b",
                        "summary": "phase summary",
                        "deliverable": "phase deliverable",
                    })).unwrap(),
                },
            },
        },
    });
    sessions
        .set_interrupted_state(phase_session.id, Some(&phase_state.to_string()))
        .await
        .unwrap();

    let make_task = |task_id: &str, context_id: &str, session_id: Option<String>| A2aMessage {
        principal: "local".into(),
        message_id: format!("message-{task_id}"),
        payload_identity: format!("body-{task_id}"),
        task_id: task_id.into(),
        context_id: context_id.into(),
        session_id,
        input: json!({"messageId":format!("message-{task_id}"),"role":"ROLE_USER","parts":[{"text":"run gated action"}]}),
    };
    let exact = tasks
        .accept(make_task(
            "checkpoint-task",
            "checkpoint-context",
            Some(session.id.to_string()),
        ))
        .await
        .unwrap();
    tasks
        .claim_execution("local", &exact.task().task_id, exact_claim)
        .await
        .unwrap();
    let unrelated = tasks
        .accept(make_task(
            "unrelated-task",
            "unrelated-context",
            Some(session.id.to_string()),
        ))
        .await
        .unwrap();
    tasks
        .claim_execution("local", &unrelated.task().task_id, unrelated_claim)
        .await
        .unwrap();
    let missing = tasks
        .accept(make_task("missing-task", "missing-context", None))
        .await
        .unwrap();
    tasks
        .claim_execution("local", &missing.task().task_id, "missing-claim")
        .await
        .unwrap();
    let phase = tasks
        .accept(make_task(
            "phase-task",
            "phase-context",
            Some(phase_session.id.to_string()),
        ))
        .await
        .unwrap();
    tasks
        .claim_execution("local", &phase.task().task_id, phase_claim)
        .await
        .unwrap();
    drop(sessions);
    drop(tasks);

    let resume_calls = Arc::new(AtomicUsize::new(0));
    let app = app_with(
        &tasks_url,
        &sessions_url,
        Arc::new(CountingDone(resume_calls.clone())),
        None,
    )
    .await;
    let mut recovered = Value::Null;
    for _ in 0..100 {
        let (_, response) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(760, "GetTask", json!({"id":"checkpoint-task"}))),
            Some("1.0"),
        )
        .await;
        recovered = response;
        if recovered["result"]["status"]["state"] == "TASK_STATE_INPUT_REQUIRED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        recovered["result"]["status"]["state"], "TASK_STATE_INPUT_REQUIRED",
        "{recovered}"
    );
    let gate = recovered["result"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(gate["action"], "tool_approval");
    assert_eq!(gate["prompt"], "Approve tool action: demo_tool");
    assert_eq!(
        gate["details"],
        json!({"toolName":"demo_tool","arguments":{"path":"report.txt"}})
    );
    assert_eq!(gate["options"][0]["id"], "allow_once");
    assert_eq!(gate["options"][1]["id"], "reject");
    assert_eq!(gate["options"][2]["id"], "modify");
    assert_eq!(gate["expiresAt"], "2030-01-01T00:00:00+00:00");
    let context = recovered["result"]["contextId"].as_str().unwrap();
    let decision = rpc(
        761,
        "SendMessage",
        json!({"message":{"messageId":"resume-checkpoint","taskId":"checkpoint-task","contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":gate["requestId"],"optionId":"allow_once"}}]}}),
    );
    let (_, completed) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(decision.clone()),
        Some("1.0"),
    )
    .await;
    assert_eq!(
        completed["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{completed}"
    );
    let (_, replayed) = call(app.clone(), "POST", "/a2a", Some(decision), Some("1.0")).await;
    assert_eq!(
        replayed["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{replayed}"
    );
    assert_eq!(
        resume_calls.load(Ordering::SeqCst),
        1,
        "receipt replay must not resume twice"
    );
    let (_, phase_response) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(763, "GetTask", json!({"id":"phase-task"}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(
        phase_response["result"]["status"]["state"], "TASK_STATE_INPUT_REQUIRED",
        "{phase_response}"
    );
    let phase_gate = phase_response["result"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(phase_gate["action"], "phase_gate");
    assert_eq!(phase_gate["prompt"], "Approve transition to skill skill-b?");
    assert_eq!(phase_gate["details"]["toSkill"], "skill-b");
    assert_eq!(phase_gate["options"][0]["id"], "allow_once");
    assert_eq!(phase_gate["options"][1]["id"], "reject");
    assert_eq!(phase_gate["expiresAt"], "2030-01-02T00:00:00+00:00");

    for (task_id, reason) in [
        ("unrelated-task", "execution claim does not match"),
        ("missing-task", "no native session ID"),
    ] {
        let (_, response) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(762, "GetTask", json!({"id":task_id}))),
            Some("1.0"),
        )
        .await;
        assert_eq!(
            response["result"]["status"]["state"], "TASK_STATE_FAILED",
            "{response}"
        );
        assert!(
            response["result"]["status"]["message"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains(reason),
            "{response}"
        );
    }
}

#[tokio::test]
async fn startup_resumes_a_committed_approval_receipt_before_scheduling() {
    let dir = tempfile::tempdir().unwrap();
    let tasks_url = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions_url = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let app = app_with(&tasks_url, &sessions_url, tool_gate_strategy(), None).await;
    let (_, waiting) = call(app.clone(), "POST", "/a2a", Some(rpc(82, "SendMessage", json!({"message":{"messageId":"receipt-start","role":"ROLE_USER","parts":[{"text":"begin gated work"}]}}))), Some("1.0")).await;
    let task_id = waiting["result"]["task"]["id"].as_str().unwrap().to_owned();
    let context_id = waiting["result"]["task"]["contextId"].clone();
    let request_id = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"]
        ["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    drop(app);
    let store = SqliteA2aTaskStore::new(&tasks_url).await.unwrap();
    let response = json!({"type":"approval.response","version":1,"requestId":request_id,"optionId":"allow_once"});
    let claim = DecisionClaim {
        principal: "local".into(),
        task_id: task_id.clone(),
        request_id,
        message_id: "committed-before-schedule".into(),
        payload_identity: "canonical-test-payload".into(),
        decision: json!({"message":{"messageId":"committed-before-schedule","taskId":task_id,"contextId":context_id,"role":"ROLE_USER","parts":[{"data":response}]},"approvalResponse":response,"decision":{"Approved":null}}),
    };
    assert!(store.claim_decision(claim).await.unwrap().is_claimed());
    drop(store);
    let app = app_with(&tasks_url, &sessions_url, Arc::new(Deterministic), None).await;
    let mut task = Value::Null;
    for _ in 0..100 {
        let (_, response) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(83, "GetTask", json!({"id":task_id}))),
            Some("1.0"),
        )
        .await;
        task = response;
        if task["result"]["status"]["state"] == "TASK_STATE_COMPLETED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        task["result"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{task}"
    );
}
