//! Schedules eviction of sealed history indexes for persistent local stores.
//! A lock and the last successful sweep time share one file under the Codex home
//! so opening another client does not start another scan of the same rollouts.

use codex_thread_store::LocalThreadStore;
use std::env;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use tracing::warn;

const RETENTION: &str = "SAFFRODEX_HISTORY_RETENTION_SECONDS";
const SWEEP_INTERVAL: &str = "SAFFRODEX_HISTORY_SWEEP_INTERVAL_SECONDS";

pub(crate) fn start(store: &Arc<LocalThreadStore>, home: PathBuf) {
    let policy = match Policy::from_env() {
        Ok(policy) => policy,
        Err(name) => {
            warn!("{name} must be a positive number of seconds; skipping history eviction");
            return;
        }
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let store = Arc::downgrade(store);
    runtime.spawn(async move {
        loop {
            let delay = {
                let Some(store) = store.upgrade() else { return };
                match policy.sweep_if_due(&store, &home).await {
                    Ok(delay) => delay,
                    Err(err) => {
                        warn!("sealed history eviction failed: {err}");
                        policy.interval
                    }
                }
            };
            tokio::time::sleep(delay).await;
        }
    });
}

struct Policy {
    retention: Duration,
    interval: Duration,
}

impl Policy {
    fn from_env() -> Result<Self, &'static str> {
        Ok(Self {
            retention: seconds(RETENTION, 24 * 60 * 60)?,
            interval: seconds(SWEEP_INTERVAL, 60 * 60)?,
        })
    }

    async fn sweep_if_due(
        &self,
        store: &LocalThreadStore,
        home: &Path,
    ) -> anyhow::Result<Duration> {
        let directory = home.join(".tmp");
        tokio::fs::create_dir_all(&directory).await?;
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("saffrodex-history-eviction.lock"))
            .await?
            .into_std()
            .await;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(self.interval),
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
        if let Some(delay) = self.delay_since_success(&file, SystemTime::now())? {
            return Ok(delay);
        }
        store.evict_sealed_history(self.retention).await?;
        // A nonempty marker records success; writing it also refreshes its mtime.
        file.write_all(b"1")?;
        Ok(self.interval)
    }

    fn delay_since_success(&self, file: &File, now: SystemTime) -> io::Result<Option<Duration>> {
        let metadata = file.metadata()?;
        if metadata.len() > 0
            && let Ok(elapsed) = now.duration_since(metadata.modified()?)
            && elapsed < self.interval
        {
            return Ok(Some(self.interval - elapsed));
        }
        Ok(None)
    }
}

fn seconds(name: &'static str, default: u64) -> Result<Duration, &'static str> {
    let value = match env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or(name)?,
        Err(env::VarError::NotPresent) => default,
        Err(env::VarError::NotUnicode(_)) => return Err(name),
    };
    Ok(Duration::from_secs(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_recent_completed_sweep_delays_another_client() -> io::Result<()> {
        let policy = Policy {
            retention: Duration::from_secs(86400),
            interval: Duration::from_secs(3600),
        };
        let mut file = tempfile::tempfile()?;
        assert_eq!(policy.delay_since_success(&file, SystemTime::now())?, None);
        file.write_all(b"1")?;
        let completed = file.metadata()?.modified()?;
        assert_eq!(
            policy.delay_since_success(&file, completed + Duration::from_secs(300))?,
            Some(Duration::from_secs(3300))
        );
        assert_eq!(
            policy.delay_since_success(&file, completed + policy.interval)?,
            None
        );
        Ok(())
    }
}
