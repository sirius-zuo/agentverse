use super::*;

#[tokio::test]
async fn typed_approval_is_request_scoped_and_replayed_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let app = app_with(&tasks, &sessions, tool_gate_strategy(), Some(3600)).await;
    let (_,waiting)=call(app.clone(),"POST","/a2a",Some(rpc(10,"SendMessage",json!({"message":{"messageId":"gate-start","role":"ROLE_USER","parts":[{"text":"perform gated action"}]}}))),Some("1.0")).await;
    let task = waiting["result"]["task"]["id"].as_str().unwrap().to_owned();
    let request = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(
        waiting["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    assert_eq!(request["type"], "approval.request");
    assert_eq!(request["requestId"].as_str().unwrap().len(), 36);
    assert_eq!(request["action"], "tool_approval");
    assert!(request["options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["id"] == "allow_once"));
    assert!(request["options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["id"] == "modify"));
    let persisted_task = SqliteA2aTaskStore::new(&tasks)
        .await
        .unwrap()
        .get("local", &task)
        .await
        .unwrap()
        .unwrap();
    let session_id = uuid::Uuid::parse_str(persisted_task.session_id.as_deref().unwrap()).unwrap();
    let sessions_store = SqliteSessionMemory::new(&sessions).await.unwrap();
    let native_json = sessions_store
        .get_interrupted_state(session_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !sessions_store
            .set_interrupted_state_if_empty(session_id, "replacement")
            .await
            .unwrap(),
        "a pending native approval cannot be replaced by another A2A claim"
    );
    assert_eq!(
        sessions_store
            .get_interrupted_state(session_id)
            .await
            .unwrap()
            .as_deref(),
        Some(native_json.as_str()),
    );
    let native: InterruptedState = serde_json::from_str(&native_json).unwrap();
    let (claim_principal, claim_task_id, claim_id, claim_expiry, _) = native
        .a2a_execution_claim()
        .expect("native prompt is claim-bound");
    assert_eq!(claim_principal, persisted_task.principal);
    assert_eq!(claim_task_id, persisted_task.task_id);
    assert!(uuid::Uuid::parse_str(claim_id).is_ok());
    assert_eq!(persisted_task.state, "input_required");
    assert_eq!(
        native.approval_id_str(),
        request["requestId"].as_str().unwrap()
    );
    assert_eq!(claim_expiry, request["expiresAt"].as_str());
    let context = waiting["result"]["task"]["contextId"].clone();
    let request_id = request["requestId"].clone();
    let bad_context = rpc(
        111,
        "SendMessage",
        json!({"message":{"messageId":"bad-context","taskId":task,"contextId":"other-context","role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request_id,"optionId":"allow_once"}}]}}),
    );
    let (_, bad_context) = call(app.clone(), "POST", "/a2a", Some(bad_context), Some("1.0")).await;
    assert_eq!(bad_context["error"]["code"], -32602);
    let bad_version = rpc(
        112,
        "SendMessage",
        json!({"message":{"messageId":"bad-version","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":2,"requestId":request_id,"optionId":"allow_once"}}]}}),
    );
    let (_, bad_version) = call(app.clone(), "POST", "/a2a", Some(bad_version), Some("1.0")).await;
    assert_eq!(bad_version["error"]["code"], -32602);
    drop(app);
    let app = app_with(&tasks, &sessions, Arc::new(Deterministic), None).await;
    let decision = rpc(
        11,
        "SendMessage",
        json!({"message":{"messageId":"decision-1","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request_id,"optionId":"allow_once"}}]}}),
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
        completed["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let (_, replayed) = call(app.clone(), "POST", "/a2a", Some(decision), Some("1.0")).await;
    assert_eq!(replayed["result"]["task"]["id"], task);
    let stale = rpc(
        12,
        "SendMessage",
        json!({"message":{"messageId":"stale-decision","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":"stale-request","optionId":"allow_once"}}]}}),
    );
    let (_, stale) = call(app, "POST", "/a2a", Some(stale), Some("1.0")).await;
    assert_eq!(stale["error"]["code"], -32602);
}

#[tokio::test]
async fn expired_gate_is_rejected_after_store_restart() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = format!("sqlite:{}", dir.path().join("tasks.sqlite").display());
    let sessions = format!("sqlite:{}", dir.path().join("sessions.sqlite").display());
    let app = app_with(&tasks, &sessions, tool_gate_strategy(), Some(0)).await;
    let (_,waiting)=call(app.clone(),"POST","/a2a",Some(rpc(20,"SendMessage",json!({"message":{"messageId":"exp-start","role":"ROLE_USER","parts":[{"text":"gated"}]}}))),Some("1.0")).await;
    let task = waiting["result"]["task"]["id"].as_str().unwrap().to_owned();
    let context = waiting["result"]["task"]["contextId"].clone();
    let request_id =
        waiting["result"]["task"]["status"]["message"]["parts"][1]["data"]["requestId"].clone();
    drop(app);
    let app = app_with(&tasks, &sessions, Arc::new(Deterministic), Some(0)).await;
    let expired = rpc(
        21,
        "SendMessage",
        json!({"message":{"messageId":"expired-decision","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request_id,"optionId":"allow_once"}}]}}),
    );
    let (_, response) = call(app.clone(), "POST", "/a2a", Some(expired), Some("1.0")).await;
    assert_eq!(response["error"]["message"], "Decision request has expired");
    let (_, current) = call(
        app,
        "POST",
        "/a2a",
        Some(rpc(22, "GetTask", json!({"id":task}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(current["result"]["status"]["state"], "TASK_STATE_FAILED");
}

#[tokio::test]
async fn phase_gate_uses_native_phase_checkpoint_and_typed_decision() {
    let dir = tempfile::tempdir().unwrap();
    for (name, phase_gate) in [("skill-a", true), ("skill-b", false)] {
        let path = dir.path().join("system").join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name}\nagentverse:\n  tools: []\n  phase_gate: {phase_gate}\n---\nTest skill.\n"),
        ).unwrap();
    }
    let app = app_with_phase_gated_skills(dir.path()).await;
    let (_, waiting) = call(app.clone(), "POST", "/a2a", Some(rpc(30,"SendMessage",json!({"message":{"messageId":"phase-start","role":"ROLE_USER","parts":[{"text":"skill-a"}]}}))), Some("1.0")).await;
    assert_eq!(
        waiting["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    let task = waiting["result"]["task"]["id"].clone();
    let context = waiting["result"]["task"]["contextId"].clone();
    let request = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(request["action"], "phase_gate");
    assert_eq!(request["details"]["fromSkill"], "skill-a");
    assert_eq!(request["details"]["toSkill"], "skill-b");
    assert!(request["options"]
        .as_array()
        .unwrap()
        .iter()
        .all(|o| o["id"] != "modify"));
    let decision = rpc(
        31,
        "SendMessage",
        json!({"message":{"messageId":"phase-allow","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request["requestId"],"optionId":"allow_once"}}]}}),
    );
    let (_, completed) = call(app, "POST", "/a2a", Some(decision), Some("1.0")).await;
    assert_eq!(
        completed["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
}

#[tokio::test]
async fn checkpoint_payload_is_published_and_tool_rejection_or_modification_resumes() {
    let app = app_with(
        "sqlite::memory:",
        "sqlite::memory:",
        checkpoint_gate_strategy(),
        None,
    )
    .await;
    let (_,waiting)=call(app.clone(),"POST","/a2a",Some(rpc(40,"SendMessage",json!({"message":{"messageId":"checkpoint-start","role":"ROLE_USER","parts":[{"text":"checkpoint"}]}}))),Some("1.0")).await;
    let task = waiting["result"]["task"]["id"].clone();
    let context = waiting["result"]["task"]["contextId"].clone();
    let request = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
    assert_eq!(request["action"], "skill_checkpoint");
    let decision = rpc(
        41,
        "SendMessage",
        json!({"message":{"messageId":"checkpoint-allow","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":request["requestId"],"optionId":"allow_once"}}]}}),
    );
    let (_, completed) = call(app, "POST", "/a2a", Some(decision), Some("1.0")).await;
    assert_eq!(
        completed["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    assert_eq!(
        completed["result"]["task"]["artifacts"][0]["parts"][0]["data"],
        json!({"recordId":"rec-7","approved":true})
    );

    for (option, extra) in [
        ("reject", json!({"reason":"deny this action"})),
        ("modify", json!({"value":{"path":"safe.txt"}})),
    ] {
        let app = app_with(
            "sqlite::memory:",
            "sqlite::memory:",
            tool_gate_strategy(),
            None,
        )
        .await;
        let (_,waiting)=call(app.clone(),"POST","/a2a",Some(rpc(42,"SendMessage",json!({"message":{"messageId":format!("tool-start-{option}"),"role":"ROLE_USER","parts":[{"text":"run action"}]}}))),Some("1.0")).await;
        let task = waiting["result"]["task"]["id"].clone();
        let context = waiting["result"]["task"]["contextId"].clone();
        let request = waiting["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
        let mut response = json!({"type":"approval.response","version":1,"requestId":request["requestId"],"optionId":option});
        if let Some(object) = extra.as_object() {
            for (key, value) in object {
                response[key] = value.clone();
            }
        }
        let decision = rpc(
            43,
            "SendMessage",
            json!({"message":{"messageId":format!("tool-decision-{option}"),"taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":response}]}}),
        );
        let (_, resolved) = call(app, "POST", "/a2a", Some(decision), Some("1.0")).await;
        assert_eq!(
            resolved["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
            "option {option}: {resolved}"
        );
    }
}

#[tokio::test]
async fn cancel_input_required_task_returns_canceled_task() {
    let app = app_with(
        "sqlite::memory:",
        "sqlite::memory:",
        tool_gate_strategy(),
        None,
    )
    .await;
    let (_, waiting) = call(app.clone(), "POST", "/a2a", Some(rpc(74, "SendMessage", json!({"message":{"messageId":"cancel-gate","role":"ROLE_USER","parts":[{"text":"perform gated action"}]}}))), Some("1.0")).await;
    assert_eq!(
        waiting["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    let id = waiting["result"]["task"]["id"].clone();
    let (_, canceled) = call(
        app,
        "POST",
        "/a2a",
        Some(rpc(75, "CancelTask", json!({"id":id}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(canceled["result"]["status"]["state"], "TASK_STATE_CANCELED");
}

#[tokio::test]
async fn exact_approval_retry_is_acknowledged_after_a_later_gate_opens() {
    let app = app_with(
        "sqlite::memory:",
        "sqlite::memory:",
        Arc::new(InterruptTwice {
            calls: AtomicUsize::new(0),
            kind: InterruptKind::SkillCheckpoint {
                checkpoint_name: "confirm".into(),
                payload: json!({"x":1}),
            },
        }),
        None,
    )
    .await;
    let (_, first) = call(app.clone(), "POST", "/a2a", Some(rpc(80, "SendMessage", json!({"message":{"messageId":"twice-start","role":"ROLE_USER","parts":[{"text":"begin"}]}}))), Some("1.0")).await;
    let task = first["result"]["task"]["id"].as_str().unwrap().to_owned();
    let context = first["result"]["task"]["contextId"].clone();
    let first_request = first["result"]["task"]["status"]["message"]["parts"][1]["data"].clone();
    let original = rpc(
        81,
        "SendMessage",
        json!({"message":{"messageId":"twice-decision","taskId":task,"contextId":context,"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"requestId":first_request["requestId"],"optionId":"allow_once"}}]}}),
    );
    let (_, second) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(original.clone()),
        Some("1.0"),
    )
    .await;
    assert_eq!(
        second["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    let second_request_id =
        second["result"]["task"]["status"]["message"]["parts"][1]["data"]["requestId"].clone();
    assert_ne!(second_request_id, first_request["requestId"]);
    let (_, replay) = call(app, "POST", "/a2a", Some(original), Some("1.0")).await;
    assert_eq!(
        replay["result"]["task"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    assert_eq!(
        replay["result"]["task"]["status"]["message"]["parts"][1]["data"]["requestId"],
        second_request_id
    );
}
