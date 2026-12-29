//! Restores the physical rollout backing a requested item range. Turn metadata
//! stays indexed after eviction, so looking up an ordinal or shadowed turn
//! never requires replaying the item payloads in unrelated segments.

use super::super::LocalThreadStore;
use super::super::rollout_lineage::RolloutLineageSegment;
use super::RolloutProjectionState;
use super::projection_state;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

/// The caller keeps the shared eviction lock through the consuming SQL query.
pub(in crate::local) async fn ensure(
    store: &LocalThreadStore,
    segment: &RolloutLineageSegment,
) -> ThreadStoreResult<()> {
    ensure_for_turn(store, segment, None).await
}

pub(super) async fn ensure_for_turn(
    store: &LocalThreadStore,
    segment: &RolloutLineageSegment,
    turn_id: Option<&str>,
) -> ThreadStoreResult<()> {
    let Some(end) = segment.end else {
        // The selected writer owns its current projection and cannot be evicted.
        return Ok(());
    };
    let covers = |state: RolloutProjectionState| {
        state.next_byte_offset >= end.end_byte_offset
            && state.next_ordinal >= end.end_ordinal_exclusive
    };
    // Eviction rewinds an existing projection. Keep native handling of
    // rollouts that have never published a projection cursor.
    if projection_state(store, segment.rollout_id)
        .await?
        .is_none_or(covers)
    {
        return Ok(());
    }
    if let Some(turn_id) = turn_id {
        // A middle piece of a split turn may have no lifecycle row. Eviction
        // retains its first local item so this membership check also finds it.
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM thread_turns WHERE thread_id = ?1 AND turn_id = ?2)
                 OR EXISTS(SELECT 1 FROM thread_items WHERE thread_id = ?1 AND turn_id = ?2)",
        )
        .bind(segment.rollout_id.to_string())
        .bind(turn_id)
        .fetch_one(store.thread_history_db().await?)
        .await?;
        if !present {
            return Ok(());
        }
    }
    segment.project_prefix(store, end).await?;
    if projection_state(store, segment.rollout_id)
        .await?
        .is_some_and(covers)
    {
        Ok(())
    } else {
        Err(ThreadStoreError::Internal {
            message: format!(
                "incomplete history projection for rollout {}",
                segment.rollout_id
            ),
        })
    }
}
