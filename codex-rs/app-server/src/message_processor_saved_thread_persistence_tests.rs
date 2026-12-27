use super::*;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessage;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadArchiveParams;
use codex_app_server_protocol::ThreadArchiveResponse;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadSectionMoveParams;
use codex_app_server_protocol::ThreadSectionMoveResponse;
use codex_core::StartThreadOptions;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadMemoryMode;
use codex_rollout::RolloutItem;
use codex_state::PINNED_THREAD_SECTION_ID;
use codex_thread_store::LiveThread;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::ResumeThreadParams;
use codex_thread_store::ThreadPersistenceMetadata;
use pretty_assertions::assert_eq;

const LIVE_MESSAGE: &str = "message accepted only by the writerless saved runtime";

fn marker(text: &str, turn_id: &str) -> ResponseItem {
    let mut item = ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: Some(ResponseItemId::with_suffix("msg", text)),
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            text: text.to_string(),
            annotations: None,
            logprobs: None,
        }],
        phase: Some(MessagePhase::FinalAnswer),
        internal_chat_message_metadata_passthrough: None,
    };
    item.set_turn_id_if_missing(turn_id);
    item
}

fn assert_live_message_once<'a>(items: impl Iterator<Item = &'a ThreadItem>) {
    assert_eq!(
        items
            .filter_map(|item| match &item.payload {
                ThreadItemPayload::AgentMessage { text, .. } if text == LIVE_MESSAGE => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![LIVE_MESSAGE],
    );
}

#[test]
#[serial(app_server_tracing)]
fn saved_thread_read_repairs_live_runtime_and_rejects_stale_fallback() -> Result<()> {
    run_current_thread_test_with_stack("saved-thread-api-repair", async {
        for history_mode in [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated] {
            exercise_saved_thread_repair(history_mode).await?;
        }
        Ok(())
    })
}

async fn exercise_saved_thread_repair(history_mode: ThreadHistoryMode) -> Result<()> {
    let mut harness = TracingHarness::new_with_sqlite().await?;
    harness
        .processor
        .connection_initialized(TEST_CONNECTION_ID, harness.session.request_attestation())
        .await;
    let (manager, store) = harness
        .processor
        .thread_processor
        .saved_thread_persistence_test_resources();
    let config = ConfigBuilder::default()
        .codex_home(harness._codex_home.path().to_path_buf())
        .build()
        .await?;
    let write_rollout = match history_mode {
        ThreadHistoryMode::Legacy => app_test_support::create_fake_rollout,
        ThreadHistoryMode::Paginated => app_test_support::create_fake_paginated_rollout,
    };
    let saved_id = write_rollout(
        harness._codex_home.path(),
        "2025-09-15T12-00-00",
        "2025-09-15T12:00:00Z",
        "already saved",
        Some(&config.model_provider_id),
        None,
    )?;
    let thread_id = codex_protocol::ThreadId::from_string(&saved_id)?;
    let _: ThreadResumeResponse = harness
        .request(
            ClientRequest::ThreadResume {
                request_id: RequestId::Integer(9),
                params: ThreadResumeParams {
                    thread_id: saved_id,
                    ..Default::default()
                },
            },
            /*trace*/ None,
        )
        .await;
    let saved = manager.get_thread(thread_id).await?;
    assert_eq!(saved.config_snapshot().await.history_mode, history_mode);
    let rollout_path = saved.rollout_path().expect("saved rollout");
    saved.shutdown_and_wait().await?;
    assert!(manager.remove_thread(&thread_id).await.is_some());
    drop(saved);

    // Bypass normal cold-resume policy to reproduce a saved target that an
    // older runtime loaded without a writer.
    let broken = harness
        .processor
        .thread_processor
        .resume_saved_thread_without_persistence_for_test(config.clone(), thread_id)
        .await?;
    assert!(!broken.has_persistence());
    let live_marker = marker(LIVE_MESSAGE, "live-api-turn");
    broken
        .inject_response_items(vec![live_marker.clone()])
        .await?;
    let stored_before = match history_mode {
        ThreadHistoryMode::Legacy => {
            store
                .load_history(LoadThreadHistoryParams {
                    thread_id,
                    include_archived: true,
                })
                .await?
                .items
        }
        ThreadHistoryMode::Paginated => {
            store
                .load_latest_model_context(LoadThreadHistoryParams {
                    thread_id,
                    include_archived: true,
                })
                .await?
                .items
        }
    };
    assert!(!stored_before.iter().any(|item| matches!(
        item,
        RolloutItem::ResponseItem(response) if response.item.id() == live_marker.id()
    )));

    let (blocker, _history) = LiveThread::resume(
        Arc::clone(&store),
        history_mode,
        ResumeThreadParams {
            thread_id,
            rollout_path: Some(rollout_path.clone()),
            history: (history_mode == ThreadHistoryMode::Paginated)
                .then(|| Arc::new(stored_before.clone())),
            history_revision: None,
            include_archived: true,
            metadata: ThreadPersistenceMetadata {
                cwd: Some(config.cwd.to_path_buf()),
                model_provider: config.model_provider_id.clone(),
                memory_mode: ThreadMemoryMode::Disabled,
                rollout_image_mode: Default::default(),
            },
        },
        None,
    )
    .await?;
    for request in [
        ClientRequest::ThreadRead {
            request_id: RequestId::Integer(10),
            params: ThreadReadParams {
                thread_id: thread_id.to_string(),
                include_turns: true,
            },
        },
        ClientRequest::ThreadSectionMove {
            request_id: RequestId::Integer(14),
            params: ThreadSectionMoveParams {
                thread_id: thread_id.to_string(),
                section_id: Some(PINNED_THREAD_SECTION_ID.to_owned()),
                before_thread_id: None,
            },
        },
        ClientRequest::ThreadArchive {
            request_id: RequestId::Integer(15),
            params: ThreadArchiveParams {
                thread_id: thread_id.to_string(),
            },
        },
    ] {
        let request_id = request.id().clone();
        harness
            .processor
            .process_request(
                TEST_CONNECTION_ID,
                request_from_client_request(request),
                &AppServerTransport::Stdio,
                Arc::clone(&harness.session),
            )
            .await;
        let error = read_repair_error(&mut harness.outgoing_rx, request_id).await?;
        assert_eq!(error.code, crate::error_code::INTERNAL_ERROR_CODE);
        assert!(
            error
                .message
                .contains("failed to restore saved thread persistence")
        );
    }
    assert!(!broken.has_persistence());
    blocker.shutdown().await?;

    let read: ThreadReadResponse = harness
        .request(
            ClientRequest::ThreadRead {
                request_id: RequestId::Integer(11),
                params: ThreadReadParams {
                    thread_id: thread_id.to_string(),
                    include_turns: true,
                },
            },
            /*trace*/ None,
        )
        .await;
    assert!(!read.thread.ephemeral);
    assert!(broken.has_persistence());
    assert!(broken.state_db().is_some());
    assert_live_message_once(read.thread.turns.iter().flat_map(|turn| &turn.items));

    let resumed: ThreadResumeResponse = harness
        .request(
            ClientRequest::ThreadResume {
                request_id: RequestId::Integer(12),
                params: ThreadResumeParams {
                    thread_id: thread_id.to_string(),
                    ..Default::default()
                },
            },
            /*trace*/ None,
        )
        .await;
    assert_live_message_once(resumed.thread.turns.iter().flat_map(|turn| &turn.items));
    assert!(Arc::ptr_eq(&broken, &manager.get_thread(thread_id).await?));

    broken.shutdown_and_wait().await?;
    assert!(manager.remove_thread(&thread_id).await.is_some());
    let reopened: ThreadResumeResponse = harness
        .request(
            ClientRequest::ThreadResume {
                request_id: RequestId::Integer(13),
                params: ThreadResumeParams {
                    thread_id: thread_id.to_string(),
                    ..Default::default()
                },
            },
            /*trace*/ None,
        )
        .await;
    assert_live_message_once(reopened.thread.turns.iter().flat_map(|turn| &turn.items));
    let reopened = manager.get_thread(thread_id).await?;

    let mut ephemeral_config = config;
    ephemeral_config.ephemeral = true;
    let ephemeral = manager
        .start_thread(StartThreadOptions::new(ephemeral_config))
        .await?;
    let ephemeral_id = ephemeral.thread_id;
    let ephemeral = ephemeral.thread;
    assert!(ephemeral.config_snapshot().await.ephemeral);
    assert!(!ephemeral.has_persistence());
    assert!(!manager.get_thread(ephemeral_id).await?.has_persistence());

    reopened.shutdown_and_wait().await?;
    ephemeral.shutdown_and_wait().await?;
    harness.shutdown().await;
    Ok(())
}

#[test]
#[serial(app_server_tracing)]
fn saved_paginated_thread_operations_after_writer_shutdown() -> Result<()> {
    run_current_thread_test_with_stack("saved-thread-after-shutdown", async {
        let mut harness = TracingHarness::new_with_sqlite().await?;
        harness
            .processor
            .connection_initialized(TEST_CONNECTION_ID, harness.session.request_attestation())
            .await;
        let (manager, store) = harness
            .processor
            .thread_processor
            .saved_thread_persistence_test_resources();
        let started: ThreadStartResponse = harness
            .request(
                ClientRequest::ThreadStart {
                    request_id: RequestId::Integer(20),
                    params: ThreadStartParams {
                        history_mode: Some(codex_app_server_protocol::ThreadHistoryMode::Paginated),
                        ..Default::default()
                    },
                },
                None,
            )
            .await;
        let saved_id = started.thread.id;
        let thread_id = codex_protocol::ThreadId::from_string(&saved_id)?;
        let loaded = manager.get_thread(thread_id).await?;
        let turn: TurnStartResponse = harness
            .request(
                ClientRequest::TurnStart {
                    request_id: RequestId::Integer(21),
                    params: TurnStartParams {
                        thread_id: saved_id.clone(),
                        input: vec![UserInput::Text {
                            text: "Save this turn".to_owned(),
                            text_elements: Vec::new(),
                        }],
                        ..Default::default()
                    },
                },
                None,
            )
            .await;
        let turn_id = turn.turn.id;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let envelope = harness.outgoing_rx.recv().await.expect("outgoing channel");
                if let OutgoingEnvelope::ToConnection {
                    message: OutgoingMessage::AppServerNotification(notification),
                    ..
                } = envelope
                    && let ServerNotification::TurnCompleted(completion) = notification.notification
                    && completion.turn.id == turn_id
                {
                    break;
                }
            }
        })
        .await?;
        loaded.flush_rollout().await?;
        store.shutdown_thread(thread_id).await?;
        assert!(Arc::ptr_eq(&loaded, &manager.get_thread(thread_id).await?));
        assert!(loaded.has_persistence());

        let _: ThreadSectionMoveResponse = harness
            .request(
                ClientRequest::ThreadSectionMove {
                    request_id: RequestId::Integer(22),
                    params: ThreadSectionMoveParams {
                        thread_id: saved_id.clone(),
                        section_id: Some(PINNED_THREAD_SECTION_ID.to_owned()),
                        before_thread_id: None,
                    },
                },
                None,
            )
            .await;
        let read_stored = |include_archived| {
            store.read_thread(codex_thread_store::ReadThreadParams {
                thread_id,
                include_archived,
                include_history: false,
            })
        };
        let moved = read_stored(false).await?;
        assert_eq!(
            moved.section.expect("persisted section").id,
            PINNED_THREAD_SECTION_ID
        );
        assert!(moved.archived_at.is_none());

        let read: ThreadReadResponse = harness
            .request(
                ClientRequest::ThreadRead {
                    request_id: RequestId::Integer(23),
                    params: ThreadReadParams {
                        thread_id: saved_id.clone(),
                        include_turns: true,
                    },
                },
                None,
            )
            .await;
        let turn = read
            .thread
            .turns
            .iter()
            .find(|turn| turn.id == turn_id)
            .expect("saved turn");
        assert!(turn.items.iter().any(|item| {
            matches!(&item.payload, ThreadItemPayload::AgentMessage { text, .. } if text == "Done")
        }));

        let _: ThreadArchiveResponse = harness
            .request(
                ClientRequest::ThreadArchive {
                    request_id: RequestId::Integer(24),
                    params: ThreadArchiveParams {
                        thread_id: saved_id,
                    },
                },
                None,
            )
            .await;
        assert!(read_stored(true).await?.archived_at.is_some());
        assert!(read_stored(false).await.is_err());
        harness.shutdown().await;
        Ok(())
    })
}

async fn read_repair_error(
    outgoing_rx: &mut mpsc::Receiver<crate::outgoing_message::OutgoingEnvelope>,
    request_id: RequestId,
) -> Result<codex_app_server_protocol::JSONRPCErrorError> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let envelope = outgoing_rx.recv().await.expect("outgoing channel");
            let crate::outgoing_message::OutgoingEnvelope::ToConnection {
                connection_id,
                message,
                ..
            } = envelope
            else {
                continue;
            };
            if connection_id != TEST_CONNECTION_ID {
                continue;
            }
            match message {
                crate::outgoing_message::OutgoingMessage::Error(error)
                    if error.id == request_id =>
                {
                    return error.error;
                }
                crate::outgoing_message::OutgoingMessage::Response(response)
                    if response.id == request_id =>
                {
                    panic!("repair error returned stale data: {response:?}");
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(Into::into)
}
