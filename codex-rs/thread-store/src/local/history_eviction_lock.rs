//! Serializes a maintenance deletion with the SQLite reads that depend on it.
//! A shared lock covers both rebuilding rows and consuming them. All store
//! instances using the same SQLite home coordinate through this file.

use std::fs::File;
use std::fs::TryLockError;
use std::path::Path;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;

async fn open(sqlite_home: &Path) -> ThreadStoreResult<File> {
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(sqlite_home.join("saffron-history-eviction.lock"))
        .await
        .map_err(lock_error)?;
    Ok(file.into_std().await)
}

pub(super) async fn read(sqlite_home: &Path) -> ThreadStoreResult<File> {
    let file = open(sqlite_home).await?;
    tokio::task::spawn_blocking(move || {
        file.lock_shared().map_err(lock_error)?;
        Ok(file)
    })
    .await
    .map_err(lock_error)?
}

pub(super) async fn try_exclusive(sqlite_home: &Path) -> ThreadStoreResult<Option<File>> {
    let file = open(sqlite_home).await?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(lock_error(error)),
    }
}

fn lock_error(error: impl std::fmt::Display) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to lock paginated history for maintenance: {error}"),
    }
}
