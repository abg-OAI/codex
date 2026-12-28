//! A fork may see only part of a physical file that its parent later sealed.
use super::*;

#[tokio::test]
async fn saved_fork_cursor_restores_only_its_visible_prefix()
-> Result<(), Box<dyn std::error::Error>> {
    let home = TempDir::new()?;
    let config = test_config(home.path());
    let state = codex_state::StateRuntime::init(
        config.sqlite.clone(),
        config.default_model_provider_id.clone(),
    )
    .await?;
    let store = LocalThreadStore::new(config, Some(state.clone()));
    let parent = ThreadId::new();
    let child = ThreadId::new();
    create(&store, parent).await?;
    store
        .append_items(AppendThreadItemsParams {
            thread_id: parent,
            items: compatibility_turn(parent, "shared")?,
        })
        .await?;
    let path = store.live_rollout_path(parent).await?;
    codex_rollout::state_db::reconcile_rollout(
        Some(&state),
        &path,
        "test-provider",
        None,
        &[],
        Some(false),
        None,
    )
    .await;

    let fork = store
        .prepare_fork(crate::PrepareForkParams {
            thread_id: parent,
            boundary: crate::ForkBoundary::Latest,
        })
        .await?;
    let cutoff = fork.history_base.expect("parent has a completed turn");
    let mut params = create_params(&store, child);
    params.history_base = Some(cutoff);
    params.forked_from_id = Some(parent);
    store.create_thread(params).await?;
    store
        .persist_thread(child, crate::PersistContext::Standard)
        .await?;
    let child_path = store.live_rollout_path(child).await?;
    codex_rollout::state_db::reconcile_rollout(
        Some(&state),
        &child_path,
        "test-provider",
        None,
        &[],
        Some(false),
        None,
    )
    .await;
    drop(fork);
    store.shutdown_thread(child).await?;
    let mut item_page = crate::ListItemsParams {
        thread_id: child,
        turn_id: Some("shared".into()),
        include_archived: false,
        position: None,
        item_ids: None,
        page_size: 1,
        sort_direction: crate::SortDirection::Asc,
        sort_key: crate::ItemSortKey::CreatedAtOrdinal,
        after_updated_at_ordinal: None,
        before_updated_at_ordinal: None,
    };
    let page = store.list_items(item_page.clone()).await?;
    assert_eq!(page.items[0].item_id, "user-shared");
    item_page.position = Some(crate::ListItemsPosition::Cursor(page.next_cursor.unwrap()));
    let warm = store.list_items(item_page.clone()).await?;
    assert_eq!(warm.items[0].item_id, "agent-shared");

    store
        .append_items(AppendThreadItemsParams {
            thread_id: parent,
            items: compatibility_turn(parent, "parent-only")?,
        })
        .await?;
    store
        .append_items(AppendThreadItemsParams {
            thread_id: parent,
            items: checkpoint(parent)?,
        })
        .await?;
    store
        .append_items(AppendThreadItemsParams {
            thread_id: parent,
            items: compatibility_turn(parent, "current")?,
        })
        .await?;
    store.shutdown_thread(parent).await?;
    store
        .evict_sealed_history(std::time::Duration::ZERO)
        .await?;

    let pool = store.thread_history_db().await?;
    let cursor = || {
        sqlx::query_scalar::<_, i64>(
        "SELECT next_rollout_byte_offset FROM thread_history_projection_state WHERE thread_id = ?"
    ).bind(parent.to_string()).fetch_one(pool)
    };
    assert_eq!(cursor().await?, 0, "the old file is cold");
    let mut current_items = crate::ListItemsParams {
        thread_id: parent,
        turn_id: Some("current".into()),
        position: None,
        page_size: 20,
        ..item_page.clone()
    };
    assert_eq!(
        store.list_items(current_items.clone()).await?.items.len(),
        2
    );
    current_items.item_ids = Some(vec!["agent-current".into()]);
    assert_eq!(
        store.list_items(current_items).await?.items[0].item_id,
        "agent-current"
    );
    assert_eq!(
        cursor().await?,
        0,
        "current-turn queries leave unrelated segments cold"
    );
    let turns = store
        .list_turns(crate::ListTurnsParams {
            thread_id: child,
            include_archived: false,
            cursor: None,
            page_size: 20,
            sort_direction: crate::SortDirection::Asc,
            items_view: crate::StoredTurnItemsView::NotLoaded,
        })
        .await?;
    assert_eq!(turns.turns.len(), 1);
    assert_eq!(turns.turns[0].turn_id, "shared");
    assert_eq!(cursor().await?, 0, "turn metadata stays indexed");
    let original = tokio::fs::read_to_string(&path).await?;
    let (header, body) = original.split_once('\n').unwrap();
    let archive = home.path().join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR);
    tokio::fs::create_dir_all(&archive).await?;
    let alternate = archive.join(path.file_name().unwrap());
    let mut conflicting: serde_json::Value = serde_json::from_str(header)?;
    conflicting["payload"]["subagent_history_start_ordinal"] = 12.into();
    tokio::fs::write(&alternate, format!("{conflicting}\n{body}")).await?;
    tokio::fs::write(&path, format!("{header}\n")).await?;
    assert!(store.list_items(item_page.clone()).await.is_err());
    assert_eq!(
        cursor().await?,
        0,
        "reject a copy with a different visibility cutoff"
    );
    tokio::fs::write(&alternate, &original).await?;
    let restored = store.list_items(item_page.clone()).await?;
    assert_eq!(restored.items[0].payload, warm.items[0].payload);
    assert_eq!(restored.next_cursor, warm.next_cursor);
    assert_eq!(cursor().await?, i64::try_from(cutoff.end_byte_offset)?);
    let unseen: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM thread_items WHERE thread_id = ? AND turn_id = 'parent-only'",
    )
    .bind(parent.to_string())
    .fetch_one(pool)
    .await?;
    assert_eq!(
        unseen, 0,
        "a fork must not project its parent's later items"
    );
    tokio::fs::write(&path, &original).await?;
    tokio::fs::remove_file(alternate).await?;
    store
        .evict_sealed_history(std::time::Duration::ZERO)
        .await?;
    assert_eq!(
        cursor().await?,
        0,
        "a later sweep also evicts a rebuilt fork prefix"
    );
    let cached: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thread_items WHERE thread_id = ?")
        .bind(parent.to_string())
        .fetch_one(pool)
        .await?;
    assert_eq!(cached, 0);
    let reread = store.list_items(item_page.clone()).await?;
    assert_eq!(reread.items[0].payload, warm.items[0].payload);
    assert_eq!(cursor().await?, i64::try_from(cutoff.end_byte_offset)?);
    let parent_page = store
        .list_turns(crate::ListTurnsParams {
            thread_id: parent,
            include_archived: false,
            cursor: None,
            page_size: 20,
            sort_direction: crate::SortDirection::Asc,
            items_view: crate::StoredTurnItemsView::Summary,
        })
        .await?;
    assert_eq!(parent_page.turns[1].turn_id, "parent-only");
    assert_eq!(parent_page.turns[1].items.len(), 2);

    // Recovery replaces the pool and loses the turn index as well as the payloads.
    pool.close().await;
    let rebuilt = store.list_items(item_page).await?;
    assert_eq!(rebuilt.items[0].payload, warm.items[0].payload);
    let state = crate::local::thread_history::projection_state(&store, parent).await?;
    assert_eq!(state.unwrap().next_byte_offset, cutoff.end_byte_offset);
    crate::local::thread_history::delete_thread(&store, parent).await?;
    assert!(
        crate::local::thread_history::projection_state(&store, parent)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn item_lookup_restores_a_middle_piece_without_a_turn_lifecycle_row()
-> Result<(), Box<dyn std::error::Error>> {
    let home = TempDir::new()?;
    let config = test_config(home.path());
    let state = codex_state::StateRuntime::init(
        config.sqlite.clone(),
        config.default_model_provider_id.clone(),
    )
    .await?;
    let store = LocalThreadStore::new(config, Some(state.clone()));
    let id = ThreadId::new();
    create(&store, id).await?;
    let mut turn = compatibility_turn(id, "split")?;
    let terminal = turn.pop().unwrap();
    let middle = turn.split_off(2);
    store
        .append_items(AppendThreadItemsParams {
            thread_id: id,
            items: turn,
        })
        .await?;
    let first = store.live_rollout_path(id).await?;
    codex_rollout::state_db::reconcile_rollout(
        Some(&state),
        &first,
        "test-provider",
        None,
        &[],
        Some(false),
        None,
    )
    .await;
    store
        .append_items(AppendThreadItemsParams {
            thread_id: id,
            items: checkpoint(id)?,
        })
        .await?;
    let segment = store.live_rollout_path(id).await?;
    assert_ne!(segment, first);
    store
        .append_items(AppendThreadItemsParams {
            thread_id: id,
            items: middle,
        })
        .await?;
    let mut next = checkpoint(id)?;
    let RolloutItem::Compacted(record) = &mut next[0] else {
        unreachable!()
    };
    record.window_number = Some(1);
    store
        .append_items(AppendThreadItemsParams {
            thread_id: id,
            items: next,
        })
        .await?;
    assert_ne!(store.live_rollout_path(id).await?, segment);
    store
        .append_items(AppendThreadItemsParams {
            thread_id: id,
            items: vec![terminal],
        })
        .await?;
    store.shutdown_thread(id).await?;

    let pool = store.thread_history_db().await?;
    let piece = codex_rollout::rollout_id_from_path(&segment)
        .unwrap()
        .to_string();
    let middle_items = || {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM thread_items WHERE thread_id = ?")
            .bind(&piece)
            .fetch_one(pool)
    };
    assert_eq!(middle_items().await?, 2);
    store
        .evict_sealed_history(std::time::Duration::ZERO)
        .await?;
    assert_eq!(
        middle_items().await?,
        1,
        "keep the turn membership in this middle piece"
    );
    let result = store
        .list_items(crate::ListItemsParams {
            thread_id: id,
            turn_id: Some("split".into()),
            include_archived: false,
            position: None,
            item_ids: Some(vec!["agent-split".into()]),
            page_size: 1,
            sort_direction: crate::SortDirection::Asc,
            sort_key: crate::ItemSortKey::CreatedAtOrdinal,
            after_updated_at_ordinal: None,
            before_updated_at_ordinal: None,
        })
        .await?;
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].item_id, "agent-split");
    assert_eq!(middle_items().await?, 2);
    Ok(())
}
