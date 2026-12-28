use codex_protocol::ThreadId;
use codex_state::SqliteConfig;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;
use sqlx::SqlSafeStr;
use sqlx::migrate::Migration;
use sqlx::migrate::MigrationType;

use super::*;

#[tokio::test]
async fn saffron_migrations_have_an_independent_ledger() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let state =
        codex_state::StateRuntime::init(sqlite.clone(), "test-provider".to_string()).await?;
    let state_versions_before = migration_versions(state.sqlite().state_db_path(), &sqlite).await?;

    let store = SaffronStore::open(&sqlite).await?;
    let has_exclusions: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'executor_exclusions')",
    )
    .fetch_one(&store.pool)
    .await?;
    assert!(!has_exclusions);

    assert_eq!(
        migration_versions(home.path().join(SAFFRON_DB_FILENAME), &sqlite).await?,
        vec![1, 2, 3, 5]
    );
    assert_eq!(
        migration_versions(state.sqlite().state_db_path(), &sqlite).await?,
        state_versions_before
    );
    Ok(())
}

#[tokio::test]
async fn retired_executor_migration_preserves_existing_rows() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let path = home.path().join(SAFFRON_DB_FILENAME);
    let pool = sqlite.open_read_write_pool(&path).await?;
    let mut migrations: Vec<_> = SAFFRON_MIGRATOR
        .iter()
        .take_while(|m| m.version < 4)
        .cloned()
        .collect();
    migrations.push(Migration::new(
        4,
        "executor exclusions".into(),
        MigrationType::Simple,
        "CREATE TABLE executor_exclusions (
    thread_id TEXT NOT NULL,
    environment_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    selection_json TEXT NOT NULL,
    PRIMARY KEY (thread_id, environment_id)
);
"
        .into_sql_str(),
        false,
    ));
    SqliteConfig::run_migrations(
        &pool,
        &Migrator {
            migrations: migrations.into(),
            ..Migrator::DEFAULT
        },
    )
    .await?;
    sqlx::query("INSERT INTO executor_exclusions VALUES ('thread', 'laptop', 1, '{}')")
        .execute(&pool)
        .await?;
    pool.close().await;

    // Open across the upgrade, then open the already upgraded database.
    for _ in 0..2 {
        let store = SaffronStore::open(&sqlite).await?;
        let row: (String, i64, String) = sqlx::query_as(
            "SELECT environment_id, position, selection_json FROM executor_exclusions WHERE thread_id = 'thread'",
        ).fetch_one(&store.pool).await?;
        assert_eq!(row, ("laptop".into(), 1, "{}".into()));
        store.pool.close().await;
    }
    Ok(())
}

#[tokio::test]
async fn supervisor_continuity_round_trips_snooze_context() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let store = SaffronStore::open(&sqlite).await?;
    let continuity = GoalSupervisorContinuity {
        thread_id: ThreadId::new(),
        goal_id: "goal-a".to_string(),
        action: GoalSupervisorAction::Snooze {
            delay_seconds: 1_477,
            reason: "release build is still running".to_string(),
        },
        action_at_ms: 1_787_288_448_000,
        snooze_count: 3,
        snoozed_seconds: 2_377,
    };

    store.set_goal_supervisor_continuity(&continuity).await?;

    assert_eq!(
        store
            .reconcile_goal_supervisor_continuity(continuity.thread_id, &continuity.goal_id)
            .await?,
        Some(continuity)
    );
    Ok(())
}

#[tokio::test]
async fn supervisor_continuity_is_scoped_to_the_current_goal() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let store = SaffronStore::open(&sqlite).await?;
    let thread_id = ThreadId::new();
    let previous = GoalSupervisorContinuity {
        thread_id,
        goal_id: "goal-a".to_string(),
        action: GoalSupervisorAction::Followup {
            delivered_message: Some("continue the accepted implementation".to_string()),
        },
        action_at_ms: 10,
        snooze_count: 1,
        snoozed_seconds: 60,
    };
    let replacement = GoalSupervisorContinuity {
        thread_id,
        goal_id: "goal-b".to_string(),
        action: GoalSupervisorAction::Compact,
        action_at_ms: 20,
        snooze_count: 0,
        snoozed_seconds: 0,
    };

    store.set_goal_supervisor_continuity(&previous).await?;
    assert_eq!(
        store
            .reconcile_goal_supervisor_continuity(thread_id, &replacement.goal_id)
            .await?,
        None
    );

    store.set_goal_supervisor_continuity(&replacement).await?;
    assert!(
        !store
            .clear_goal_supervisor_continuity_for_goal(thread_id, &previous.goal_id)
            .await?
    );
    assert_eq!(
        store
            .reconcile_goal_supervisor_continuity(thread_id, &replacement.goal_id)
            .await?,
        Some(replacement)
    );
    Ok(())
}

#[tokio::test]
async fn supervisor_continuity_clears_when_no_goal_remains() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let store = SaffronStore::open(&sqlite).await?;
    let continuity = GoalSupervisorContinuity {
        thread_id: ThreadId::new(),
        goal_id: "completed-goal".to_string(),
        action: GoalSupervisorAction::Followup {
            delivered_message: Some("continue the release".to_string()),
        },
        action_at_ms: 10,
        snooze_count: 0,
        snoozed_seconds: 0,
    };

    store.set_goal_supervisor_continuity(&continuity).await?;
    assert!(
        store
            .clear_goal_supervisor_continuity(continuity.thread_id)
            .await?
    );
    assert_eq!(
        store
            .reconcile_goal_supervisor_continuity(continuity.thread_id, &continuity.goal_id)
            .await?,
        None
    );
    Ok(())
}

#[tokio::test]
async fn replacement_and_conditional_cleanup_preserve_the_newest_wake() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let store = SaffronStore::open(&sqlite).await?;
    let thread_id = ThreadId::new();
    let old = GoalWake {
        thread_id,
        goal_id: "old-goal".to_string(),
        goal_objective: "old objective".to_string(),
        goal_updated_at_ms: 10,
        wake_at_ms: 100,
    };
    let replacement = GoalWake {
        thread_id,
        goal_id: "new-goal".to_string(),
        goal_objective: "new objective".to_string(),
        goal_updated_at_ms: 20,
        wake_at_ms: 200,
    };

    store.set_goal_wake(&old).await?;
    store.set_goal_wake(&replacement).await?;

    assert!(!store.clear_goal_wake(&old).await?);
    assert_eq!(
        store.get_goal_wake(thread_id).await?,
        Some(replacement.clone())
    );
    assert!(store.clear_goal_wake(&replacement).await?);
    assert_eq!(store.get_goal_wake(thread_id).await?, None);
    Ok(())
}

async fn migration_versions(
    path: std::path::PathBuf,
    sqlite: &SqliteConfig,
) -> anyhow::Result<Vec<i64>> {
    let pool = sqlite.open_read_write_pool(&path).await?;
    let versions = sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
        .fetch_all(&pool)
        .await?;
    pool.close().await;
    Ok(versions)
}
