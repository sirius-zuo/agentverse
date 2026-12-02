use super::*;

#[tokio::test]
async fn card_and_sync_send_use_a2a_10_json_rpc() {
    let app = app().await;
    let (status, card) = call(
        app.clone(),
        "GET",
        "/.well-known/agent-card.json",
        None,
        None,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(card["name"], "Test agent");
    assert_eq!(card["supportedInterfaces"][0]["protocolBinding"], "JSONRPC");
    assert_eq!(card["supportedInterfaces"][0]["protocolVersion"], "1.0");
    let request = rpc(
        1,
        "SendMessage",
        json!({"message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hello"}]},"configuration":{"returnImmediately":false}}),
    );
    let (status, response) = call(app, "POST", "/a2a", Some(request), Some("1.0")).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert!(response["result"]["task"].is_object(), "{response}");
    assert_eq!(
        response["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    assert!(
        response["result"]["task"]["artifacts"][0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("hello")
    );
}

#[tokio::test]
async fn application_validated_json_output_uses_a2a_data_part() {
    let app = app_with_structured_output().await;
    let (_,response)=call(app,"POST","/a2a",Some(rpc(50,"SendMessage",json!({"message":{"messageId":"structured","role":"ROLE_USER","parts":[{"text":"return structured data"}]}}))),Some("1.0")).await;
    assert_eq!(
        response["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    assert_eq!(
        response["result"]["task"]["artifacts"][0]["parts"][0]["data"],
        json!({"answer":"structured"})
    );
    assert_eq!(
        response["result"]["task"]["artifacts"][0]["parts"][0]["mediaType"],
        "application/json"
    );
}

#[tokio::test]
async fn early_return_can_be_polled_and_task_lists_are_scoped() {
    let app = app().await;
    let request = rpc(
        2,
        "SendMessage",
        json!({"message":{"messageId":"m2","role":"ROLE_USER","parts":[{"text":"hello"}]},"configuration":{"returnImmediately":true}}),
    );
    let (_, response) = call(app.clone(), "POST", "/a2a", Some(request), Some("1.0")).await;
    let task = response["result"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut response = Value::Null;
    for i in 0..100 {
        let (status, current) = call(
            app.clone(),
            "POST",
            "/a2a",
            Some(rpc(3, "GetTask", json!({"id":task}))),
            Some("1.0"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        response = current;
        if response["result"]["status"]["state"] == "TASK_STATE_COMPLETED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
        assert!(i < 99, "early return did not settle: {response}");
    }
    assert_eq!(
        response["result"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let (_, listed) = call(
        app,
        "POST",
        "/a2a",
        Some(rpc(4, "ListTasks", json!({}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(listed["result"]["tasks"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn protocol_errors_duplicate_receipts_and_unknown_task_ownership() {
    let app = app().await;
    for path in [
        "/aether/invoke",
        "/aether/resume",
        "/v1/aether/invoke",
        "/v1/aether/resume",
    ] {
        let (status, _) = call(app.clone(), "POST", path, Some(json!({})), None).await;
        assert_eq!(
            status,
            axum::http::StatusCode::NOT_FOUND,
            "legacy route still served: {path}"
        );
    }
    let (version_status, wrong_version) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(5, "GetTask", json!({"id":"missing"}))),
        Some("0.3"),
    )
    .await;
    assert_eq!(wrong_version["error"]["code"], -32009);
    assert_eq!(version_status, axum::http::StatusCode::BAD_REQUEST);
    let (_, unsupported) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(6, "SubscribeToTask", json!({"id":"missing"}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(unsupported["error"]["code"], -32004);
    let request = rpc(
        7,
        "SendMessage",
        json!({"message":{"messageId":"same-id","role":"ROLE_USER","parts":[{"text":"same body"}]}}),
    );
    let (_, first) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(request.clone()),
        Some("1.0"),
    )
    .await;
    let (_, duplicate) = call(app.clone(), "POST", "/a2a", Some(request), Some("1.0")).await;
    assert_eq!(
        first["result"]["task"]["id"],
        duplicate["result"]["task"]["id"]
    );
    let task_id = first["result"]["task"]["id"].as_str().unwrap();
    let (_, foreign) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(
            8,
            "GetTask",
            json!({"id":format!("{task_id}-other-principal")}),
        )),
        Some("1.0"),
    )
    .await;
    assert_eq!(foreign["error"]["code"], -32001);
    let (_, terminal_cancel) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(13, "CancelTask", json!({"id":task_id}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(terminal_cancel["error"]["code"], -32002);
    let malformed = rpc(
        9,
        "SendMessage",
        json!({"message":{"messageId":"bad-decision","taskId":task_id,"contextId":first["result"]["task"]["contextId"],"role":"ROLE_USER","parts":[{"data":{"type":"approval.response","version":1,"optionId":"allow_once"}}]}}),
    );
    let (_, malformed) = call(app, "POST", "/a2a", Some(malformed), Some("1.0")).await;
    assert_eq!(malformed["error"]["code"], -32602);
}

#[tokio::test]
async fn list_tasks_filters_context_and_state_and_omits_artifacts_by_default() {
    let app = app().await;
    for (id, context) in [("list-a", "ctx-a"), ("list-b", "ctx-b")] {
        let (_, response) = call(app.clone(), "POST", "/a2a", Some(rpc(70, "SendMessage", json!({"message":{"messageId":id,"contextId":context,"role":"ROLE_USER","parts":[{"text":"list me"}]}}))), Some("1.0")).await;
        assert_eq!(
            response["result"]["task"]["status"]["state"],
            "TASK_STATE_COMPLETED"
        );
    }
    let (_, all) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(71, "ListTasks", json!({"pageSize":1}))),
        Some("1.0"),
    )
    .await;
    assert_eq!(all["result"]["totalSize"], 2);
    assert!(all["result"]["nextPageToken"].as_str().is_some());
    assert!(all["result"]["tasks"][0].get("artifacts").is_none());
    let token = all["result"]["nextPageToken"].as_str().unwrap();
    let (_, last) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(
            72,
            "ListTasks",
            json!({"pageSize":1,"pageToken":token}),
        )),
        Some("1.0"),
    )
    .await;
    assert_eq!(last["result"]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(last["result"]["nextPageToken"], "");

    let (_, filtered) = call(
        app.clone(),
        "POST",
        "/a2a",
        Some(rpc(
            73,
            "ListTasks",
            json!({"contextId":"ctx-a","status":"TASK_STATE_COMPLETED","includeArtifacts":true}),
        )),
        Some("1.0"),
    )
    .await;
    assert_eq!(filtered["result"]["totalSize"], 1);
    assert_eq!(filtered["result"]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(
        filtered["result"]["tasks"][0]["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
