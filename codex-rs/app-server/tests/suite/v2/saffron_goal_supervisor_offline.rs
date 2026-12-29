//! Goal check-ins use the parent's history even when a previously ready secondary is offline.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use app_test_support::CLEARED_OPENAI_AUTH_ENV;
use app_test_support::LocalWebsocketExecServer;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::UserInput;
use codex_features::Feature;
use codex_utils_cargo_bin::cargo_bin;
use core_test_support::responses;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_secondary_allows_automatic_followups_before_and_after_restart() -> Result<()> {
    let home = TempDir::new()?;
    let cwd = TempDir::new()?;
    let remote = LocalWebsocketExecServer::start(home.path(), &cargo_bin("exec-server")?).await?;
    std::fs::write(
        home.path().join("environments.toml"),
        format!(
            "[[environments]]\nid = \"secondary\"\nurl = {:?}\n",
            remote.websocket_url()
        ),
    )?;
    let model = responses::start_mock_server().await;
    MockResponsesConfig::new(&model.uri())
        .enable_feature(Feature::Goals)
        .disable_feature(Feature::CodeMode)
        .disable_feature(Feature::CodeModeOnly)
        .with_root_config(&format!("chatgpt_base_url = {:?}", model.uri()))
        .write(home.path())?;
    let decisions = Arc::new(AtomicUsize::new(0));
    let requests = mock_checkins(&model, decisions.clone()).await;
    let mut app = start_app(home.path()).await?;
    let id = app
        .send_thread_start_request(ThreadStartParams {
            cwd: Some(cwd.path().display().to_string()),
            ..Default::default()
        })
        .await?;
    let root: ThreadStartResponse = app.read_response(id).await?;
    let id = app
        .send_raw_request(
            "environment/status",
            Some(json!({"environmentId":"secondary"})),
        )
        .await?;
    let status: Value = app.read_response(id).await?;
    assert_eq!(status["status"], "ready");
    drop(remote);

    let id = app
        .send_raw_request(
            "thread/start",
            Some(json!({
                "cwd":cwd.path(), "environments":[{"environmentId":"secondary","cwd":cwd.path()}]
            })),
        )
        .await?;
    let error = timeout(
        Duration::from_secs(30),
        app.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert!(
        error
            .error
            .message
            .contains("Required executor `secondary`"),
        "{}",
        error.error.message
    );
    assert!(requests.requests().is_empty());

    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: root.thread.id.clone(),
        input: vec![UserInput::Text {
            text: "Create a goal to monitor both markers.".into(),
            text_elements: vec![],
        }],
        ..Default::default()
    })
    .await?;
    wait_for_action(&requests, "snooze")
        .await
        .context("warm supervisor failed to follow up and snooze")?;
    app.shutdown_gracefully().await?;
    assert_eq!(decisions.load(Ordering::SeqCst), 2);
    let mut cold = start_app(home.path()).await?;
    // No client resumes the parent or submits another turn. The scheduler reloads the root.
    wait_for_action(&requests, "finish")
        .await
        .context("cold supervisor failed to follow up")?;
    assert_eq!(decisions.load(Ordering::SeqCst), 4);
    let id = cold
        .send_raw_request(
            "thread/read",
            Some(json!({"threadId":root.thread.id,"includeTurns":true})),
        )
        .await?;
    let history: Value = cold.read_response(id).await?;
    let turns = history["thread"]["turns"]
        .as_array()
        .context("parent turns")?;
    let turn_for = |message: &str| {
        turns
            .iter()
            .filter(|t| {
                t["items"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|i| i["type"] == "agentMessage" && i["text"] == message)
                })
            })
            .map(|t| &t["id"])
            .collect::<Vec<_>>()
    };
    let first = turn_for("Marker A checked.");
    let second = turn_for("Marker B checked.");
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_ne!(first, second);
    Ok(())
}

async fn start_app(home: &Path) -> Result<TestAppServer> {
    TestAppServer::builder()
        .with_codex_home(home)
        .without_auto_env()
        .without_managed_config()
        .with_env_overrides(CLEARED_OPENAI_AUTH_ENV)
        .build_initialized()
        .await
}

async fn wait_for_action(requests: &responses::ResponseMock, call: &str) -> Result<()> {
    timeout(Duration::from_secs(30), async {
        for index in 0.. {
            if requests
                .wait_for_request(index)
                .await
                .function_call_output_text(call)
                .is_some()
            {
                break;
            }
        }
    })
    .await?;
    Ok(())
}

async fn mock_checkins(
    model: &wiremock::MockServer,
    next_checkin: Arc<AtomicUsize>,
) -> responses::ResponseMock {
    responses::mount_response_handler(model, move |request| {
        let helper = request
            .tool_by_name("saffron", "supervisor_snooze")
            .is_some();
        let response = if helper {
            if ["first-check", "snooze", "second-check", "finish"]
                .iter()
                .any(|id| request.function_call_output_text(id).is_some())
            {
                responses::ev_assistant_message("decided", "Decision recorded.")
            } else {
                let (id, action, args) = match next_checkin.fetch_add(1, Ordering::SeqCst) {
                    0 => (
                        "first-check",
                        "supervisor_followup_parent",
                        json!({"message":"Inspect marker A."}),
                    ),
                    1 => (
                        "snooze",
                        "supervisor_snooze",
                        json!({"delay_seconds":5,"reason":"Wait for marker B."}),
                    ),
                    2 => (
                        "second-check",
                        "supervisor_followup_parent",
                        json!({"message":"Inspect marker B."}),
                    ),
                    _ => (
                        "finish",
                        "supervisor_snooze",
                        json!({"delay_seconds":3600,"reason":"Both markers checked."}),
                    ),
                };
                responses::ev_function_call_with_namespace(id, "saffron", action, &args.to_string())
            }
        } else if request.body_contains_text("Inspect marker B.") {
            responses::ev_assistant_message("second-result", "Marker B checked.")
        } else if request.body_contains_text("Inspect marker A.") {
            responses::ev_assistant_message("first-result", "Marker A checked.")
        } else if request.function_call_output_text("create").is_some() {
            responses::ev_assistant_message("created", "Monitoring markers.")
        } else {
            responses::ev_function_call_with_namespace(
                "create",
                "goals",
                "create_goal",
                &json!({"objective":"Monitor both markers."}).to_string(),
            )
        };
        responses::sse_response(responses::sse(vec![
            response,
            responses::ev_completed("done"),
        ]))
    })
    .await
}
