use std::time::Duration;

use codex_app_server_protocol::ThreadStatus;
use tokio::sync::watch;

use super::*;

#[test]
fn observed_activity_restarts_ordinary_unload_timer() {
    let delay = Duration::from_secs(30 * 60);
    let idle_since = Instant::now() - delay;
    let (_subscribers_tx, subscribers) =
        watch::channel((SubscriptionState::Unsubscribed, idle_since));
    let (_thread_status_tx, thread_status_rx) = watch::channel(ThreadStatus::Idle);
    let mut unloading_state = UnloadingState::new(delay, subscribers, thread_status_rx);
    unloading_state.is_active.1 = idle_since;

    assert!(matches!(
        unloading_state.due_policy(),
        Some(ThreadEvictionPolicy::Standard)
    ));
    unloading_state.note_thread_activity_observed();
    assert!(unloading_state.due_policy().is_none());

    unloading_state.is_active.1 = idle_since;
    assert!(matches!(
        unloading_state.due_policy(),
        Some(ThreadEvictionPolicy::Standard)
    ));
}
