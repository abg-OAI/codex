use super::*;
use crate::local::history_eviction_lock;
use std::time::Duration;

#[tokio::test]
async fn eviction_prunes_only_an_old_checkpoint_predecessor()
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
    let mut original_items = Vec::new();
    for i in 0..40 {
        original_items.extend(compatibility_turn(id, &format!("before-{i}"))?);
    }
    store
        .append_items(AppendThreadItemsParams {
            thread_id: id,
            items: original_items,
        })
        .await?;
    let old = store.live_rollout_path(id).await?;
    codex_rollout::state_db::reconcile_rollout(
        Some(&state),
        &old,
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
    let head = store.live_rollout_path(id).await?;
    let head_id = codex_rollout::rollout_id_from_path(&head).unwrap();
    assert_ne!(id, head_id);
    store
        .append_items(AppendThreadItemsParams {
            thread_id: id,
            items: compatibility_turn(id, "after")?,
        })
        .await?;
    store.shutdown_thread(id).await?;
    let pool = store.thread_history_db().await?;
    let count_items = |rollout: ThreadId| {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM thread_items WHERE thread_id = ?")
            .bind(rollout.to_string())
            .fetch_one(pool)
    };
    let before = count_items(id).await?;
    let after = count_items(head_id).await?;
    assert!(before > 0 && after > 0);
    let old_bytes = tokio::fs::read(&old).await?;
    let head_bytes = tokio::fs::read_to_string(&head).await?;

    store
        .evict_sealed_history(Duration::from_secs(86400))
        .await?;
    assert_eq!(count_items(id).await?, before, "fresh rotation");
    let read = history_eviction_lock::read(store.config.sqlite.home()).await?;
    store.evict_sealed_history(Duration::ZERO).await?;
    assert_eq!(count_items(id).await?, before, "reader in progress");
    drop(read);

    let incomplete = head_bytes.replacen(r#""window_number":0"#, r#""window_number":null"#, 1);
    assert_ne!(incomplete, head_bytes);
    tokio::fs::write(&head, &incomplete).await?;
    store.evict_sealed_history(Duration::ZERO).await?;
    assert_eq!(count_items(id).await?, before, "incomplete checkpoint");
    tokio::fs::write(&head, &head_bytes).await?;

    let cursor = || {
        sqlx::query_scalar::<_, i64>("SELECT next_rollout_byte_offset FROM thread_history_projection_state WHERE thread_id = ?")
        .bind(id.to_string()).fetch_one(pool)
    };
    let old_cursor = cursor().await?;
    assert!(old_cursor > 0);
    sqlx::query("CREATE TRIGGER fail_eviction BEFORE DELETE ON thread_items BEGIN SELECT RAISE(ABORT, 'eviction interrupted'); END")
        .execute(pool).await?;
    store.evict_sealed_history(Duration::ZERO).await?;
    assert_eq!(cursor().await?, old_cursor);
    assert_eq!(count_items(id).await?, before);
    sqlx::query("DROP TRIGGER fail_eviction")
        .execute(pool)
        .await?;

    // Interrupt the second batch after the first 64 item rows were committed.
    sqlx::query("CREATE TRIGGER interrupt_second_batch BEFORE DELETE ON thread_items WHEN OLD.item_id = 'user-before-36' BEGIN SELECT RAISE(ABORT, 'eviction interrupted'); END")
        .execute(pool).await?;
    store.evict_sealed_history(Duration::ZERO).await?;
    assert_eq!(cursor().await?, 0);
    assert_eq!(count_items(id).await?, before - 64);
    sqlx::query("DROP TRIGGER interrupt_second_batch")
        .execute(pool)
        .await?;
    store.evict_sealed_history(Duration::ZERO).await?;
    assert_eq!(cursor().await?, 0);
    assert_eq!(count_items(id).await?, 0);
    assert_eq!(count_items(head_id).await?, after);
    let turns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thread_turns WHERE thread_id = ?")
        .bind(id.to_string())
        .fetch_one(pool)
        .await?;
    assert!(turns > 0, "keep the summaries used to page across segments");
    assert_eq!(tokio::fs::read(&old).await?, old_bytes);
    assert_eq!(tokio::fs::read_to_string(&head).await?, head_bytes);
    Ok(())
}
