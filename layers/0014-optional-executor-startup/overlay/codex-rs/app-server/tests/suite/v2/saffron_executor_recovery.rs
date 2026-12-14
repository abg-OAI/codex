//! Command dispatch to a selected executor that failed optional startup.

use std::fs;

use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use codex_app_server_protocol::ThreadSettingsUpdateResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::UserInput;
use codex_features::Feature;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;

#[tokio::test]
async fn command_admits_recovered_executor_in_the_original_turn() -> Result<()> {
    let root = TempDir::new()?;
    let home = root.path().join("codex");
    let linux = root.path().join("home/dev/project");
    let mac = root.path().join("Users/dev/Documents/project");
    for dir in [&home, &linux, &mac] {
        fs::create_dir_all(dir)?;
    }
    let model = responses::start_mock_server().await;
    MockResponsesConfig::new(&model.uri())
        .disable_feature(Feature::CodeMode)
        .disable_feature(Feature::CodeModeOnly)
        .with_sandbox_mode("workspace-write")
        .with_root_config("project_doc_max_bytes = 0")
        .write(&home)?;
    // Only the laptop process receives WORKER_KIND. The local command in the
    // second model step brings that process online without changing the thread.
    let cli = codex_utils_cargo_bin::cargo_bin("codex")?;
    fs::write(
        home.join("environments.toml"),
        format!(
            r#"
[[environments]]
id = "laptop"
program = "/bin/sh"
args = ["-c", 'test -e "$1" && exec "$2" exec-server --listen stdio', "worker", {}, {}]
[environments.env]
WORKER_KIND = "laptop"
"#,
            json!(linux.join("online")),
            json!(cli),
        ),
    )?;
    let command = r#"printf '%s\n' "$WORKER_KIND" >> dispatches; pwd"#;
    let requests = responses::mount_sse_sequence(
        &model,
        vec![
            exec("while-down", "laptop", command),
            exec("bring-online", "local", "touch online"),
            exec("after-recovery", "laptop", command),
            responses::sse(vec![responses::ev_completed("done")]),
        ],
    )
    .await;
    let mut server = TestAppServer::builder()
        .with_codex_home(&home)
        .without_auto_env()
        .without_managed_config()
        .build_initialized()
        .await?;
    let start = server
        .send_thread_start_request(ThreadStartParams {
            cwd: Some(linux.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await?;
    let ThreadStartResponse { thread, .. } = server.read_response(start).await?;
    let update = server
        .send_raw_request(
            "thread/settings/update",
            Some(json!({
                "threadId": thread.id,
                "environments": [
                    {"environmentId":"local","cwd":linux,"runtimeWorkspaceRoots":[linux]},
                    {"environmentId":"laptop","cwd":mac,"runtimeWorkspaceRoots":[mac]}
                ]
            })),
        )
        .await?;
    let _: ThreadSettingsUpdateResponse = server.read_response(update).await?;
    server
        .start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread.id,
            input: vec![UserInput::Text {
                text: "Check the executor.".into(),
                text_elements: vec![],
            }],
            ..Default::default()
        })
        .await?;

    let down = requests
        .function_call_output_text("while-down")
        .context("offline command result")?;
    assert!(!down.contains("exited with code 0"), "{down}");
    assert!(linux.join("online").is_file());
    let up = requests
        .function_call_output_text("after-recovery")
        .context("recovered command result")?;
    assert!(
        up.contains("exited with code 0") && up.contains(mac.to_str().unwrap()),
        "{up}"
    );
    assert_eq!(fs::read_to_string(mac.join("dispatches"))?, "laptop\n");
    assert!(!linux.join("dispatches").exists());
    Ok(())
}

fn exec(call: &str, environment: &str, cmd: &str) -> String {
    responses::sse(vec![
        responses::ev_function_call(
            call,
            "exec_command",
            &json!({
                "cmd":cmd, "environment_id":environment, "login":false,
            })
            .to_string(),
        ),
        responses::ev_completed(call),
    ])
}
