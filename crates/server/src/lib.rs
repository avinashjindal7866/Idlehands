//! Idlehands coordinator: job queue, scheduler, numbered leases, recovery,
//! team messages. See `store` for the rules and `scheduler` for placement.

pub mod api;
pub mod scheduler;
pub mod store;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Build the shared state from a data directory (creates it if needed).
pub fn open_state(data_dir: &Path, offline_ms: u64) -> anyhow::Result<api::Shared> {
    std::fs::create_dir_all(data_dir.join("blobs"))?;
    let mut store = store::Store::open(&data_dir.join("idlehands.db")).map_err(|e| anyhow::anyhow!(e.msg))?;
    store.offline_ms = offline_ms;
    Ok(Arc::new(api::AppState { store: Mutex::new(store), blob_dir: data_dir.join("blobs") }))
}

/// Periodically move jobs off machines that stopped sending heartbeats.
pub fn spawn_sweeper(state: api::Shared, every: Duration) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let st = state.store.lock().unwrap_or_else(|p| p.into_inner());
            match st.sweep(idlehands_proto::now_ms()) {
                Ok(n) if n > 0 => tracing::info!("requeued {n} job(s) from offline machines"),
                Err(e) => tracing::warn!("sweep failed: {}", e.msg),
                _ => {}
            }
        }
    });
}
