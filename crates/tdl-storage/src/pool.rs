use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use tokio::sync::Semaphore;

use crate::error::StorageError;
use crate::migrations::open_reader_connection;

/// Concurrent read-only WAL connection pool (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`).
#[derive(Debug, Clone)]
pub(crate) struct WalReadPool {
    db_path: PathBuf,
    max_conns: usize,
    semaphore: Arc<Semaphore>,
    idle: Arc<Mutex<Vec<Connection>>>,
}

impl WalReadPool {
    pub(crate) fn new(db_path: PathBuf, size: usize) -> Result<Self, StorageError> {
        let max_conns = size.clamp(1, 16);
        let mut conns = Vec::with_capacity(max_conns);
        // Eagerly open one reader connection to validate WAL reader PRAGMAs upfront.
        conns.push(open_reader_connection(&db_path)?);
        Ok(Self {
            db_path,
            max_conns,
            semaphore: Arc::new(Semaphore::new(max_conns)),
            idle: Arc::new(Mutex::new(conns)),
        })
    }

    pub(crate) async fn query<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        let db_path = self.db_path.clone();
        let idle = Arc::clone(&self.idle);
        let max_conns = self.max_conns;

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let conn = {
                let mut guard = idle.lock().unwrap_or_else(|p| p.into_inner());
                guard.pop()
            };
            let conn = match conn {
                Some(c) => c,
                None => open_reader_connection(&db_path)?,
            };

            let res = f(&conn);

            // Return connection to idle pool if healthy.
            if !matches!(res, Err(StorageError::DatabaseCorrupted(_))) {
                let mut guard = idle.lock().unwrap_or_else(|p| p.into_inner());
                if guard.len() < max_conns {
                    guard.push(conn);
                }
            }
            res
        })
        .await
        .map_err(|e| StorageError::Sqlite(format!("read task panicked: {e}")))?
    }
}
