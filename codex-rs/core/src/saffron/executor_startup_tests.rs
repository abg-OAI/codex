//! Boundary tests use disposable websocket executors.

use super::*;
use crate::config::ConfigBuilder;
use crate::config::PermissionProfileSnapshot;
use crate::session::SessionSettingsUpdate;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context_with_rx;
use crate::state::TurnKind;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::EnvironmentConfig;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_protocol::sandbox::SandboxType;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::SinkExt;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::AbortOnDropHandle;

#[tokio::test]
async fn optional_secondaries_share_one_deadline_and_keep_the_local_primary() {
    let home = TempDir::new().unwrap();
    let mut config = config(&home).await;
    config.ephemeral = true;
    config.project_doc_max_bytes = 0;
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (first_url, first_started, _first) = executor(ExecutorBehavior::StallInitialization).await;
    let (second_url, second_started, _second) =
        executor(ExecutorBehavior::StallInitialization).await;
    manager
        .upsert_environment("first".to_string(), first_url, None)
        .unwrap();
    manager
        .upsert_environment("second".to_string(), second_url, None)
        .unwrap();
    let selections = TurnEnvironmentSelection::select_all(
        ["local", "first", "second"]
            .map(|id| selection(id, &config).into_request())
            .into(),
        &[],
    );
    let mut init = ExtensionDataInit::new();
    record_selection_intent(&mut init, true);
    let _clock_guard = freeze_clock();
    let started = Instant::now();
    let task =
        tokio::spawn(async move { prepare(&config, &init, startup(manager, selections)).await });
    first_started.await.unwrap();
    second_started.await.unwrap();
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(!task.is_finished());
    tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(1)).await;
    let admitted = task.await.unwrap().unwrap();
    assert_eq!(
        Instant::now() - started,
        STARTUP_BUDGET + Duration::from_millis(1)
    );
    assert_eq!(
        admitted
            .selections
            .iter()
            .map(|selection| (selection.environment_id.as_str(), &selection.config))
            .collect::<Vec<_>>(),
        vec![
            ("first", &EnvironmentConfigState::RetryableUnavailable),
            (LOCAL_ENVIRONMENT_ID, &EnvironmentConfigState::FromThread),
            ("second", &EnvironmentConfigState::RetryableUnavailable),
        ]
    );
    assert!(admitted.instructions.is_empty());
    assert!(!home.path().join("saffron_1.sqlite").exists());
}

#[tokio::test]
async fn explicit_executor_fails_when_instruction_discovery_stalls() {
    let home = TempDir::new().unwrap();
    let mut config = config(&home).await;
    config.ephemeral = true;
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (url, discovery_started, _server) = executor(ExecutorBehavior::StallInstructions).await;
    manager
        .upsert_environment("required".to_string(), url, None)
        .unwrap();
    let selections = vec![selection("local", &config), selection("required", &config)];
    let mut init = ExtensionDataInit::new();
    record_selection_intent(&mut init, false);
    let _clock_guard = freeze_clock();
    let task =
        tokio::spawn(async move { prepare(&config, &init, startup(manager, selections)).await });
    discovery_started.await.unwrap();
    // Tokio rounds timer deadlines up to its next millisecond tick.
    tokio::time::advance(STARTUP_BUDGET + Duration::from_millis(1)).await;
    let error = task
        .await
        .unwrap()
        .err()
        .expect("required executor must fail startup");
    assert!(error.to_string().contains("Required executor `required`"));
}

#[tokio::test]
async fn partial_instruction_reads_do_not_admit_an_optional_executor() {
    let home = TempDir::new().unwrap();
    let mut config = config(&home).await;
    config.ephemeral = true;
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (url, child_read_started, _server) =
        executor(ExecutorBehavior::StallAfterParentInstructions).await;
    manager
        .upsert_environment("partial".to_string(), url, None)
        .unwrap();
    let mut remote = selection("partial", &config);
    remote.cwd = PathUri::from_abs_path(&AbsolutePathBuf::try_from("/project/child").unwrap());
    let selections = vec![selection("local", &config), remote];
    let mut init = ExtensionDataInit::new();
    record_selection_intent(&mut init, true);
    let _clock_guard = freeze_clock();
    let task =
        tokio::spawn(async move { prepare(&config, &init, startup(manager, selections)).await });
    // The parent AGENTS.md was returned before discovery attempted the child file.
    child_read_started.await.unwrap();
    // Tokio rounds timer deadlines up to its next millisecond tick.
    tokio::time::advance(STARTUP_BUDGET + Duration::from_millis(1)).await;
    let admitted = task.await.unwrap().unwrap();
    assert_eq!(
        admitted.selections[1].config,
        EnvironmentConfigState::RetryableUnavailable
    );
    assert!(admitted.instructions.is_empty());
    assert!(admitted.inherited.turn_environments().next().is_none());
}

#[tokio::test]
async fn exhausted_instruction_budget_skips_an_unreachable_stalled_child() {
    let home = TempDir::new().unwrap();
    let mut config = config(&home).await;
    config.ephemeral = true;
    config.project_doc_max_bytes = b"parent instruction".len();
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (url, mut child_read_started, _server) =
        executor(ExecutorBehavior::StallAfterParentInstructions).await;
    manager
        .upsert_environment("bounded".to_string(), url, None)
        .unwrap();
    let mut remote = selection("bounded", &config);
    remote.cwd = PathUri::from_abs_path(&AbsolutePathBuf::try_from("/project/child").unwrap());
    let selections = vec![selection("local", &config), remote];
    let mut init = ExtensionDataInit::new();
    record_selection_intent(&mut init, true);
    let admitted = prepare(&config, &init, startup(manager, selections))
        .await
        .unwrap();
    assert_eq!(admitted.instructions.len(), 1);
    assert_eq!(admitted.inherited.turn_environments().count(), 1);
    assert!(matches!(
        child_read_started.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn startup_retries_current_selections_and_respects_child_grants() {
    let home = TempDir::new().unwrap();
    let mut config = config(&home).await;
    config.project_doc_max_bytes = 0;
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let selections = vec![selection("local", &config), selection("missing", &config)];
    let mut init = ExtensionDataInit::new();
    record_selection_intent(&mut init, true);
    let admitted = prepare(
        &config,
        &init,
        startup(Arc::clone(&manager), selections.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        admitted.selections[1].config,
        EnvironmentConfigState::RetryableUnavailable
    );
    let (url, _unused, _server) = executor(ExecutorBehavior::Ready).await;
    manager
        .upsert_environment("missing".to_string(), url, None)
        .unwrap();
    manager
        .get_environment("missing")
        .unwrap()
        .wait_until_ready()
        .await
        .unwrap();
    // Resume retries only the currently selected executors.
    let resumed = prepare(
        &config,
        &init,
        startup(Arc::clone(&manager), selections.clone()),
    )
    .await
    .unwrap();
    assert_eq!(resumed.selections[1].environment_id, "missing");
    assert_eq!(
        resumed.selections[1].config,
        EnvironmentConfigState::FromThread
    );
    assert_eq!(resumed.inherited.turn_environments().count(), 1);
    let mut child_startup = startup(Arc::clone(&manager), selections.clone());
    child_startup.inherited = admitted.inherited;
    let child = prepare(&config, &ExtensionDataInit::new(), child_startup)
        .await
        .unwrap();
    assert_eq!(
        child.selections[1].config,
        EnvironmentConfigState::Unavailable
    );
    assert_eq!(
        child.inherited.get("missing").unwrap().selection(),
        &child.selections[1]
    );
    assert!(child.inherited.resolve_env(Some("missing")).is_err());
    let restricted_child = prepare(
        &config,
        &init,
        startup(Arc::clone(&manager), vec![selections[0].clone()]),
    )
    .await
    .unwrap();
    assert_eq!(restricted_child.selections, vec![selections[0].clone()]);
    assert_eq!(restricted_child.inherited.turn_environments().count(), 0);
}

#[tokio::test]
async fn native_worker_keeps_offline_bindings_and_excluded_slots() {
    let home = TempDir::new().unwrap();
    let config = config(&home).await;
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (url, _started, _server) = executor(ExecutorBehavior::Ready).await;
    manager
        .upsert_environment("remote".into(), url, None)
        .unwrap();
    let mut excluded = selection("optional", &config);
    excluded.config = EnvironmentConfigState::RetryableUnavailable;
    let mut remote = selection("remote", &config);
    remote.config = EnvironmentConfigState::Failed("owner denied access".into());
    let selections = vec![selection("local", &config), excluded, remote];
    let parent = startup(Arc::clone(&manager), selections);
    let bindings = ThreadEnvironments::from_selections(
        parent.manager,
        parent.shell,
        parent.defaults,
        ShellSnapshot::disabled(),
        &parent.selections,
        parent.inherited,
        /*non_blocking_snapshots*/ false,
        /*executor_discovery*/ None,
    )
    .with_unavailable_selections(&parent.selections);
    let mut inherited = bindings
        .resolve_snapshot(bindings.configured_snapshot_now())
        .await;

    let original = manager.remove_environment("remote").unwrap();
    let (url, _started, _replacement) = executor(ExecutorBehavior::Ready).await;
    manager
        .upsert_environment("remote".into(), url, None)
        .unwrap();
    let requests = inherited.prepare_native_worker(/*resume_without_eviction*/ false);
    assert_eq!(
        requests
            .iter()
            .map(|r| r.environment_id.as_str())
            .collect::<Vec<_>>(),
        ["local", "optional", "remote"]
    );
    let mut child = startup(manager, TurnEnvironmentSelection::select_all(requests, &[]));
    child.inherited = inherited;
    let admitted = prepare(&config, &ExtensionDataInit::new(), child)
        .await
        .unwrap();

    assert_eq!(
        admitted.selections[1].config,
        EnvironmentConfigState::Unavailable
    );
    assert!(admitted.inherited.resolve_env(Some("local")).is_ok());
    assert!(admitted.inherited.resolve_env(Some("remote")).is_err());
    assert!(admitted.inherited.resolve_env(None).is_err());
    let executors = admitted.inherited.mcp_executors();
    assert!(Arc::ptr_eq(&executors["remote"], &original));
    assert!(!executors.contains_key("optional"));
}

#[tokio::test]
async fn turn_workspace_readmission_keeps_the_thread_workspace_and_other_exclusions() {
    let home = TempDir::new().unwrap();
    let config = config(&home).await;
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (url, _started, _server) = executor(ExecutorBehavior::Ready).await;
    manager
        .upsert_environment("laptop".to_string(), url, None)
        .unwrap();
    let local = selection("local", &config);
    let mut laptop = selection("laptop", &config);
    laptop.config = EnvironmentConfigState::RetryableUnavailable;
    let mut excluded = selection("disabled", &config);
    excluded.config = EnvironmentConfigState::Unavailable;
    let defaults = vec![local.clone(), laptop.clone(), excluded.clone()];
    let startup = startup(Arc::clone(&manager), defaults.clone());
    let bindings = ThreadEnvironments::from_selections(
        manager,
        startup.shell,
        startup.defaults,
        ShellSnapshot::disabled(),
        &defaults,
        TurnEnvironmentSnapshot::default(),
        true,
        None,
    )
    .with_unavailable_selections(&defaults);
    bindings.update_thread_selections(&defaults, &defaults);

    let mut mac = laptop.clone();
    mac.cwd = PathUri::parse("file:///Users/operator/project").unwrap();
    mac.workspace_roots = vec![mac.cwd.clone()];
    let active = vec![local, mac.clone(), excluded.clone()];
    bindings.update_selections(&active);
    assert!(bindings.prepare_readmission(laptop.clone()).await.is_err());
    assert!(
        bindings
            .prepare_readmission(excluded.clone())
            .await
            .is_err()
    );
    let (prepared, _) = bindings.prepare_readmission(mac.clone()).await.unwrap();
    assert!(!bindings.install_readmission(prepared, &mac, false).unwrap());
    let current = bindings.snapshot_now();
    assert_eq!(current.resolve_env(Some("laptop")).unwrap().cwd(), &mac.cwd);
    assert!(current.resolve_env(Some("disabled")).is_err());
    assert_eq!(
        bindings.configured_snapshot_now().all_selections(),
        defaults
    );

    bindings.activate_selections(&defaults);
    assert_eq!(bindings.selections(), defaults);
    assert!(bindings.snapshot_now().resolve_env(Some("laptop")).is_err());
    let mut proposed = vec![defaults[0].clone()];
    retain_unavailable_selections(&defaults, &mut proposed);
    assert_eq!(proposed, vec![defaults[0].clone(), excluded]);
}

#[tokio::test]
async fn executor_readmission_follows_the_execution_across_model_views() {
    let (session, turn, _events) = make_session_and_context_with_rx().await;
    let bindings = &session.services.turn_environments;
    let (url, _started, _server) = executor(ExecutorBehavior::Ready).await;
    bindings
        .environment_manager()
        .upsert_environment("laptop".to_string(), url, None)
        .unwrap();
    let mut laptop = selection("laptop", &turn.config);
    laptop.config = EnvironmentConfigState::RetryableUnavailable;
    let mut selections = bindings.selections();
    selections.push(laptop.clone());
    session
        .update_settings(SessionSettingsUpdate {
            environments: Some(TurnEnvironmentSelections::new(
                turn.config.cwd.clone(),
                selections,
            )),
            ..Default::default()
        })
        .await
        .unwrap();

    let start = || async {
        let active = session
            .new_turn_with_default_settings(turn.sub_id.clone(), Default::default())
            .await;
        session
            .spawn_held_turn(
                Arc::clone(&active),
                TurnKind::Regular,
                Arc::new(Notify::new()),
            )
            .await;
        active
    };
    let first = StepContext::for_test(start().await);
    let (stale, _) = bindings.prepare_readmission(laptop.clone()).await.unwrap();
    session.abort_turn(TurnAbortReason::Interrupted).await;

    let current = start().await;
    assert!(
        session
            .install_executor_readmission(&first, &laptop, stale)
            .await
            .is_err()
    );
    assert!(bindings.snapshot_now().resolve_env(Some("laptop")).is_err());

    let view = current
        .with_model("gpt-5.4".into(), &session.services.models_manager)
        .await;
    let step = StepContext::for_test(Arc::new(view));
    let (prepared, _) = bindings.prepare_readmission(laptop.clone()).await.unwrap();
    let admitted = session
        .install_executor_readmission(&step, &laptop, prepared)
        .await
        .unwrap();
    assert_eq!(admitted.selection.environment_id, "laptop");
    session.abort_turn(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn inventory_timeout_keeps_an_admitted_executor_available() {
    let home = TempDir::new().unwrap();
    let mut config = config(&home).await;
    config.ephemeral = true;
    config.project_doc_max_bytes = 0;
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (url, inventory_started, _server) = executor(ExecutorBehavior::StallInventory).await;
    manager
        .upsert_environment("remote".into(), url, None)
        .unwrap();
    let inputs = startup(
        manager,
        vec![selection("local", &config), selection("remote", &config)],
    );
    let mut init = ExtensionDataInit::new();
    record_selection_intent(&mut init, true);
    let _clock_guard = freeze_clock();
    let mut task = tokio::spawn(async move {
        let admitted = prepare(&config, &init, inputs).await.unwrap();
        let discovery = ExecutorDiscoveryPrewarm::new(&config, Arc::default());
        prewarm(&discovery, &admitted.inherited).await;
        admitted
    });
    tokio::select! {
        started = inventory_started => started.expect("executor received inventory request"),
        _ = &mut task => panic!("startup finished before prewarming the inventory"),
    }
    tokio::time::advance(STARTUP_BUDGET + Duration::from_millis(1)).await;
    let admitted = task.await.unwrap();
    assert_eq!(
        admitted
            .inherited
            .turn_environments()
            .next()
            .unwrap()
            .selection
            .environment_id,
        "remote"
    );
    assert!(admitted.warnings.is_empty());
}

#[tokio::test]
async fn explicit_pending_owner_keeps_deferred_startup() {
    let home = TempDir::new().unwrap();
    let mut config = config(&home).await;
    config.ephemeral = true;
    config.features.enable(Feature::DeferredExecutor).unwrap();
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let mut remote = selection("pending-owner", &config);
    remote.config = EnvironmentConfigState::Pending;
    let init = ExtensionDataInit::new();
    let admitted = prepare(&config, &init, startup(manager, vec![remote]))
        .await
        .unwrap();
    assert_eq!(
        admitted.selections[0].config,
        EnvironmentConfigState::Pending
    );
}

async fn config(home: &TempDir) -> Config {
    let mut config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .build()
        .await
        .unwrap();
    config.cwd = AbsolutePathBuf::try_from(home.path()).unwrap();
    config.project_doc_max_bytes = 1024;
    config
}

fn selection(id: &str, config: &Config) -> TurnEnvironmentSelection {
    TurnEnvironmentSelection {
        environment_id: id.to_string(),
        cwd: PathUri::from_abs_path(&config.cwd),
        workspace_roots: Vec::new(),
        selected_capability_roots: Default::default(),
        config: EnvironmentConfigState::FromThread,
    }
}

fn startup(
    manager: Arc<EnvironmentManager>,
    selections: Vec<TurnEnvironmentSelection>,
) -> StartupEnvironments {
    StartupEnvironments {
        manager,
        shell: crate::shell::default_user_shell(),
        defaults: ThreadEnvironmentDefaults::new(
            EnvironmentConfig {
                environment_hooks: Default::default(),
                allow_login_shell: true,
                workspace_roots: Vec::new(),
                windows_sandbox_level: WindowsSandboxLevel::Disabled,
                windows_sandbox_type: SandboxType::None,
                use_legacy_landlock: false,
                permission_profile: PermissionProfileSnapshot::legacy(PermissionProfile::Disabled),
                shell_environment_policy: Default::default(),
                exec_policy: None,
                plugins: Default::default(),
                mcp_policy: None,
                network_policy: None,
                selected_capability_roots: Vec::new(),
            },
            SandboxType::None,
        ),
        selections,
        inherited: TurnEnvironmentSnapshot::default(),
        project_instructions_pinned: false,
    }
}

// A blocking task prevents automatic clock advances while the socket handshake is in flight.
fn freeze_clock() -> std::sync::mpsc::Sender<()> {
    tokio::time::pause();
    let (guard, dropped) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || {
        let _ = dropped.recv();
    });
    guard
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutorBehavior {
    StallInitialization,
    StallInventory,
    StallInstructions,
    StallAfterParentInstructions,
    Ready,
}

/// Serves a disposable executor and exposes when its selected boundary is reached.
async fn executor(
    behavior: ExecutorBehavior,
) -> (String, oneshot::Receiver<()>, AbortOnDropHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (started, receiver) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let mut started = Some(started);
        while let Some(message) = socket.next().await {
            let message = message.unwrap();
            let request: Value = match message {
                Message::Text(text) => serde_json::from_str(&text).unwrap(),
                Message::Binary(data) => serde_json::from_slice(&data).unwrap(),
                _ => continue,
            };
            let method = request["method"].as_str().unwrap();
            if (behavior == ExecutorBehavior::StallInitialization && method == "initialize")
                || (behavior == ExecutorBehavior::StallInventory
                    && method == "capabilities/discoverV2")
                || (behavior == ExecutorBehavior::StallInstructions && method == "fs/getMetadata")
                || (behavior == ExecutorBehavior::StallAfterParentInstructions
                    && method == "fs/readFile"
                    && request["params"]["path"] == "file:///project/child/AGENTS.md")
            {
                started.take().unwrap().send(()).unwrap();
                std::future::pending::<()>().await;
            }
            let response = match method {
                "initialize" => json!({"sessionId":"startup-test"}),
                "initialized" => continue,
                "environment/status" => json!({"status":"ready"}),
                "environment/info" => {
                    json!({"shell":{"name":"bash","path":"/bin/bash"},"userHomeDir":"file:///home/test","platformOs":"linux","temporaryDirectories":["file:///tmp"],"executorVersion":"0.164.0","capabilities":{"capabilityDiscoveryV2":behavior == ExecutorBehavior::StallInventory}})
                }
                "fs/getMetadata" if behavior == ExecutorBehavior::StallAfterParentInstructions => {
                    let path = request["params"]["path"].as_str().unwrap();
                    let directory = path == "file:///project/.git";
                    let file = matches!(
                        path,
                        "file:///project/AGENTS.md" | "file:///project/child/AGENTS.md"
                    );
                    if !directory && !file {
                        socket
                            .send(Message::Text(
                                json!({
                                    "id": request["id"],
                                    "error": {"code": -32004, "message": "not found"}
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        continue;
                    }
                    json!({"isDirectory":directory,"isFile":file,"isSymlink":false,"size":18,"createdAtMs":0,"modifiedAtMs":0})
                }
                "fs/readFile" if behavior == ExecutorBehavior::StallAfterParentInstructions => {
                    assert_eq!(request["params"]["path"], "file:///project/AGENTS.md");
                    json!({"dataBase64":"cGFyZW50IGluc3RydWN0aW9u"})
                }
                other => panic!("unexpected request {other}"),
            };
            socket
                .send(Message::Text(
                    json!({"id":request["id"],"result":response})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        }
    });
    (url, receiver, AbortOnDropHandle::new(server))
}
