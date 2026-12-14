//! Discards rebuildable SQLite payloads from immutable checkpoint predecessors.
//! Canonical rollouts and lightweight turn and session boundaries remain available to readers.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_rollout::RolloutItem;
use sqlx::Connection;
use sqlx::SqliteConnection;

use super::LocalThreadStore;
use super::history_eviction_lock;
use super::rollout_migration::find_all_rollout_paths;
use super::thread_history;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

impl LocalThreadStore {
    /// Evict item projections whose successor has held a complete checkpoint for the retention period.
    pub async fn evict_sealed_history(&self, retention: Duration) -> ThreadStoreResult<()> {
        if self.state_db.is_none() {
            return Ok(());
        }
        let Some(cutoff) = chrono::Duration::from_std(retention)
            .ok()
            .and_then(|age| Utc::now().checked_sub_signed(age))
        else {
            return Ok(());
        };
        let Some(pool) = thread_history::history_db_for_delete(self).await? else {
            return Ok(());
        };
        let heads = codex_state::read_thread_rollout_paths(&self.config.sqlite)
            .await
            .map_err(eviction_error)?;
        let selected: HashSet<_> = heads
            .iter()
            .filter_map(|(_, path)| codex_rollout::rollout_id_from_path(path))
            .collect();
        let files = physical_rollouts(&self.config.codex_home).await?;
        let owners: HashSet<_> = heads
            .into_iter()
            .filter_map(|(owner, head)| {
                let id = codex_rollout::rollout_id_from_path(&head)?;
                let file = files.get(&id)?.as_ref()?;
                (codex_rollout::thread_id_from_rollout_path(file) == Some(owner)
                    && codex_rollout::plain_rollout_path(file)
                        == codex_rollout::plain_rollout_path(&head))
                .then_some(owner)
            })
            .collect();
        let mut writer = eviction_connection(pool).await?;
        // Successful rotation publishes its successor before projecting it. Projection
        // cursors survive eviction, so this also finds former chains detached by
        // rollback or consolidation. A merely staged successor has neither receipt.
        let projected: Vec<String> =
            sqlx::query_scalar("SELECT thread_id FROM thread_history_projection_state")
                .fetch_all(&mut writer)
                .await?;
        let published: HashSet<_> = projected
            .iter()
            .filter_map(|id| ThreadId::from_string(id).ok())
            .chain(selected.iter().copied())
            .collect();
        for id in published {
            let Some(Some(file)) = files.get(&id) else {
                continue;
            };
            let Some(owner) = codex_rollout::thread_id_from_rollout_path(file) else {
                continue;
            };
            if id == owner || !owners.contains(&owner) {
                continue;
            }
            if let Err(error) = self
                .evict_predecessor(owner, file, cutoff, &selected, &files, &mut writer)
                .await
            {
                tracing::warn!(
                    "skipping sealed history for {owner} at {}: {error}",
                    file.display()
                );
            }
        }
        Ok(())
    }

    async fn evict_predecessor(
        &self,
        owner: ThreadId,
        successor: &Path,
        cutoff: DateTime<Utc>,
        selected: &HashSet<ThreadId>,
        files: &HashMap<ThreadId, Option<PathBuf>>,
        writer: &mut SqliteConnection,
    ) -> ThreadStoreResult<()> {
        let mut reader = codex_rollout::open_rollout_line_reader(successor)
            .await
            .map_err(eviction_error)?;
        let Some(header) = reader.next_line().await.map_err(eviction_error)? else {
            return Ok(());
        };
        let header = codex_rollout::parse_rollout_line(&header).map_err(eviction_error)?;
        let RolloutItem::SessionMeta(meta) = header.item else {
            return Ok(());
        };
        let Some(base) = meta.meta.history_base else {
            return Ok(());
        };
        let Some(Some(parent)) = files.get(&base.thread_id) else {
            return Ok(());
        };
        // The envelope dates this file. The embedded session timestamp is copied
        // forward from the original thread and can predate rotation by months.
        if meta.meta.id != owner
            || meta.meta.history_mode != ThreadHistoryMode::Paginated
            || DateTime::parse_from_rfc3339(&header.timestamp).map_err(eviction_error)? > cutoff
            || header.ordinal != Some(base.end_ordinal_exclusive)
            || selected.contains(&base.thread_id)
            || codex_rollout::thread_id_from_rollout_path(parent) != Some(owner)
            || parent == successor
        {
            return Ok(());
        }
        let Some(projection) = thread_history::projection_state(self, base.thread_id).await? else {
            return Ok(());
        };
        // A native rotation can publish only after projection reaches the sealed EOF.
        // A later fork read can advance the rewound cursor part way through that file.
        if projection.next_byte_offset > base.end_byte_offset
            || projection.next_ordinal > base.end_ordinal_exclusive
            || projection.next_byte_offset == 0
                && next_batch(writer, &base.thread_id.to_string(), 1)
                    .await?
                    .is_none()
        {
            return Ok(());
        }
        let Some(line) = reader.next_line().await.map_err(eviction_error)? else {
            return Ok(());
        };
        let checkpoint = codex_rollout::parse_rollout_line(&line).map_err(eviction_error)?;
        if DateTime::parse_from_rfc3339(&checkpoint.timestamp).map_err(eviction_error)? > cutoff
            || checkpoint.ordinal != header.ordinal.and_then(|ordinal| ordinal.checked_add(1))
            || !matches!(checkpoint.item, RolloutItem::Compacted(item)
                if item.window_number.is_some() && item.replacement_history.is_some())
        {
            return Ok(());
        }
        let meta = codex_rollout::read_session_meta_line(parent)
            .await
            .map_err(eviction_error)?
            .meta;
        if meta.id != owner || meta.history_mode != ThreadHistoryMode::Paginated {
            return Ok(());
        }
        if !is_sealed_at(parent, base.end_byte_offset).await? {
            return Ok(());
        }
        let Some(state) = self.state_db.as_ref() else {
            return Ok(());
        };
        let Some(current) = state.get_thread(owner).await.map_err(eviction_error)? else {
            return Ok(());
        };
        if codex_rollout::rollout_id_from_path(&current.rollout_path)
            .is_none_or(|id| id == base.thread_id)
        {
            return Ok(());
        }
        let initial_ordinal = meta
            .history_base
            .map_or(0, |parent| parent.end_ordinal_exclusive);
        self.evict_payloads(
            writer,
            base.thread_id,
            initial_ordinal,
            projection.next_byte_offset,
        )
        .await
    }

    async fn evict_payloads(
        &self,
        writer: &mut SqliteConnection,
        id: ThreadId,
        initial_ordinal: u64,
        mut expected_offset: u64,
    ) -> ThreadStoreResult<()> {
        loop {
            {
                let Some(_pages) =
                    history_eviction_lock::try_exclusive(self.config.sqlite.home()).await?
                else {
                    break;
                };
                let Ok(_writer) = self.thread_history_writer.try_acquire() else {
                    break;
                };
                if !evict_batch(writer, id, initial_ordinal, expected_offset).await? {
                    break;
                }
            }
            // A reader may have rebuilt this segment while the locks were released.
            // Resume this eviction only if the native cursor is still rewound.
            expected_offset = 0;
            tokio::task::yield_now().await;
        }
        Ok(())
    }
}

/// A fork or revert bookmark can name only a prefix of a physical file. Eviction
/// requires its whole immutable range, even when the SQLite cursor is now shorter.
async fn is_sealed_at(path: &Path, end: u64) -> ThreadStoreResult<bool> {
    if path.extension().is_some_and(|ext| ext == "jsonl") {
        return Ok(tokio::fs::metadata(path)
            .await
            .map_err(eviction_error)?
            .len()
            == end);
    }
    let Some(past_end) = end.checked_add(1) else {
        return Ok(false);
    };
    let path = path.to_owned();
    let (stop, running) = tokio::sync::oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || {
        let contains = |n| codex_rollout::rollout_contains_prefix(&path, n, || stop.is_closed());
        Ok::<_, std::io::Error>(contains(end)? && !contains(past_end)?)
    })
    .await
    .map_err(eviction_error)?
    .map_err(eviction_error)?;
    drop(running);
    Ok(result)
}

async fn eviction_connection(pool: &sqlx::SqlitePool) -> Result<SqliteConnection, sqlx::Error> {
    // Preserve the configured pool's journal checks and durability settings. Detach
    // before disabling busy waits so the foreground never inherits a zero timeout.
    let mut writer = pool.acquire().await?.detach();
    sqlx::query("PRAGMA busy_timeout = 0")
        .execute(&mut writer)
        .await?;
    Ok(writer)
}

/// Locate representations once per sweep. A duplicate physical ID is ambiguous.
async fn physical_rollouts(home: &Path) -> ThreadStoreResult<HashMap<ThreadId, Option<PathBuf>>> {
    let mut files = HashMap::new();
    for file in find_all_rollout_paths(home).await? {
        if let Some(id) = codex_rollout::rollout_id_from_path(&file) {
            files
                .entry(id)
                .and_modify(|p| *p = None)
                .or_insert(Some(file));
        }
    }
    Ok(files)
}

// Middle pieces of a split turn may have items but no local turn row. One native
// item preserves indexed membership of that turn without a second metadata store.
async fn next_batch(
    writer: &mut SqliteConnection,
    id: &str,
    max_rows: i64,
) -> Result<Option<(&'static str, Vec<i64>)>, sqlx::Error> {
    const MAX_BYTES: i64 = 1024 * 1024;
    let batches = [
        (
            "SELECT i.rowid, octet_length(i.item_json) FROM thread_items i
             WHERE i.thread_id = ? AND (
               EXISTS (SELECT 1 FROM thread_turns t
                         WHERE t.thread_id = i.thread_id AND t.turn_id = i.turn_id)
               OR EXISTS (SELECT 1 FROM thread_items earlier
                            WHERE earlier.thread_id = i.thread_id AND earlier.turn_id = i.turn_id
                              AND earlier.rollout_ordinal < i.rollout_ordinal)
             ) ORDER BY i.rollout_ordinal LIMIT ?",
            "DELETE FROM thread_items WHERE rowid IN (SELECT value FROM json_each(?))",
        ),
        (
            "SELECT rowid, octet_length(item_json) FROM thread_realtime_items
             WHERE thread_id = ? AND item_type NOT IN ('realtime_session_started','realtime_session_closed')
             ORDER BY rollout_ordinal LIMIT ?",
            "DELETE FROM thread_realtime_items WHERE rowid IN (SELECT value FROM json_each(?))",
        ),
    ];
    for (sizes, delete) in batches {
        let rows: Vec<(i64, i64)> = sqlx::query_as(sizes)
            .bind(id)
            .bind(max_rows)
            .fetch_all(&mut *writer)
            .await?;
        let mut ids = Vec::new();
        let mut bytes = 0;
        for (row, size) in rows {
            bytes += size;
            if !ids.is_empty() && bytes > MAX_BYTES {
                break;
            }
            ids.push(row);
        }
        if !ids.is_empty() {
            return Ok(Some((delete, ids)));
        }
    }
    Ok(None)
}

// Keep the SQLite writer lock for at most one small batch, or one oversized
// record. Rollout ordinals are unique within each physical segment and table.
async fn evict_batch(
    writer: &mut SqliteConnection,
    segment: ThreadId,
    initial_ordinal: u64,
    expected_offset: u64,
) -> ThreadStoreResult<bool> {
    let mut tx = writer.begin_with("BEGIN IMMEDIATE").await?;
    let id = segment.to_string();
    let Some((delete, rows)) = next_batch(&mut tx, &id, 64).await? else {
        tx.rollback().await?;
        return Ok(false);
    };
    // Rewind to the native starting position. Deleting the cursor would also delete
    // the realtime boundary rows that a current timeline needs for session lookup.
    let rewound = sqlx::query(
        "UPDATE thread_history_projection_state
         SET next_rollout_byte_offset = 0, next_rollout_ordinal = ?
         WHERE thread_id = ? AND next_rollout_byte_offset = ?",
    )
    .bind(i64::try_from(initial_ordinal).map_err(eviction_error)?)
    .bind(&id)
    .bind(i64::try_from(expected_offset).map_err(eviction_error)?)
    .execute(&mut *tx)
    .await?;
    if rewound.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(false);
    }

    sqlx::query(delete)
        .bind(sqlx::types::Json(rows))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

fn eviction_error(error: impl std::fmt::Display) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to evict sealed history: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::eviction_connection;
    use crate::local::test_support::test_config;
    use sqlx::Connection;

    #[tokio::test]
    async fn eviction_connection_preserves_delete_journal_durability()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::TempDir::new()?;
        let config = test_config(home.path()).sqlite;
        let pool = codex_state::open_thread_history_db(&config).await?;
        let mut connection = pool.acquire().await?.detach();
        pool.close().await;
        sqlx::query("PRAGMA journal_mode = DELETE")
            .execute(&mut connection)
            .await?;
        connection.close().await?;

        let pool = codex_state::open_thread_history_db(&config).await?;
        let mut writer = eviction_connection(&pool).await?;
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut writer)
            .await?;
        let sync: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&mut writer)
            .await?;
        let busy: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&mut writer)
            .await?;
        let foreground_busy: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&pool)
            .await?;
        assert_eq!(journal, "delete");
        assert_eq!(sync, 3, "DELETE requires EXTRA synchronization");
        assert_eq!(busy, 0);
        assert!(foreground_busy > 0);
        Ok(())
    }
}
