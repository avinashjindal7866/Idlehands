//! Idlehands coordinator: job queue, scheduler, numbered leases, recovery,
//! team messages. See `store` for the rules and `scheduler` for placement.

pub mod api;
pub mod scheduler;
pub mod store;
pub mod tunnel;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Build the shared state from a data directory (creates it if needed).
pub fn open_state(data_dir: &Path, offline_ms: u64) -> anyhow::Result<api::Shared> {
    std::fs::create_dir_all(data_dir.join("blobs"))?;
    let mut store = store::Store::open(&data_dir.join("idlehands.db")).map_err(|e| anyhow::anyhow!(e.msg))?;
    store.offline_ms = offline_ms;
    Ok(Arc::new(api::AppState { store: Mutex::new(store), blob_dir: data_dir.join("blobs"), tunnels: Default::default() }))
}

/// Periodically move jobs off machines that stopped sending heartbeats.
pub fn spawn_sweeper(state: api::Shared, every: Duration) -> tokio::task::JoinHandle<()> {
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
    })
}

/// A running coordinator (used by the desktop app to host a team).
pub struct Running {
    pub state: api::Shared,
    pub addr: std::net::SocketAddr,
    pub task: tokio::task::JoinHandle<()>,
    /// Requeues jobs from silent machines; holds the database too.
    pub sweeper: tokio::task::JoinHandle<()>,
}

impl Running {
    /// Stop serving and close the database (so its files can be deleted, also on Windows).
    pub async fn stop(self) {
        self.task.abort();
        self.sweeper.abort();
        let _ = self.task.await;
        let _ = self.sweeper.await;
        drop(self.state);
    }
}

/// Open `data_dir` and serve the API on `listen` (e.g. "0.0.0.0:8787"; port 0 picks one).
pub async fn start(data_dir: &Path, listen: &str, offline_ms: u64) -> anyhow::Result<Running> {
    let state = open_state(data_dir, offline_ms)?;
    state.store.lock().unwrap_or_else(|p| p.into_inner()).startup_grace(idlehands_proto::now_ms()).map_err(|e| anyhow::anyhow!(e.msg))?;
    let sweeper = spawn_sweeper(state.clone(), Duration::from_secs(5));
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let app = api::router(state.clone());
    let task = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("coordinator stopped: {e}");
        }
    });
    Ok(Running { state, addr, task, sweeper })
}
