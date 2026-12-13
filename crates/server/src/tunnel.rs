//! Port-forwarding relay. The machine running a job keeps a control socket per
//! job; a requester's connection is announced on it, the machine dials back on
//! a fresh socket, and the relay pipes the two together.

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use idlehands_proto::TunnelOpen;
use rand::Rng;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

#[derive(Default)]
pub struct Tunnels {
    /// job id → (generation, channel to that job's control socket)
    control: Mutex<HashMap<String, (u64, mpsc::UnboundedSender<TunnelOpen>)>>,
    /// connection id → (job id, where the lending machine's socket goes)
    pending: Mutex<HashMap<String, (String, oneshot::Sender<WebSocket>)>>,
    next_gen: Mutex<u64>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Tunnels {
    pub fn has_control(&self, job: &str) -> bool {
        lock(&self.control).contains_key(job)
    }

    /// Serve a job's control socket until it closes.
    pub async fn run_control(&self, job: String, mut ws: WebSocket) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let generation = {
            let mut g = lock(&self.next_gen);
            *g += 1;
            *g
        };
        lock(&self.control).insert(job.clone(), (generation, tx));
        loop {
            tokio::select! {
                open = rx.recv() => match open {
                    Some(o) => {
                        let text = serde_json::to_string(&o).unwrap_or_default();
                        if ws.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                msg = ws.recv() => match msg {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                },
            }
        }
        let mut c = lock(&self.control);
        if c.get(&job).is_some_and(|(g, _)| *g == generation) {
            c.remove(&job);
        }
    }

    /// Requester side: ask the job's machine for a connection to `port`, then pipe.
    pub async fn connect(&self, job: String, port: u16, client: WebSocket) {
        let conn: String = rand::thread_rng().sample_iter(&rand::distributions::Alphanumeric).take(24).map(char::from).collect();
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(conn.clone(), (job.clone(), tx));
        let sent = lock(&self.control).get(&job).map(|(_, c)| c.send(TunnelOpen { conn: conn.clone(), port }).is_ok()).unwrap_or(false);
        let worker = if sent { tokio::time::timeout(Duration::from_secs(20), rx).await.ok().and_then(Result::ok) } else { None };
        lock(&self.pending).remove(&conn);
        match worker {
            Some(w) => pipe(client, w).await,
            None => {
                let mut client = client;
                let _ = client.send(Message::Close(None)).await;
            }
        }
    }

    /// Which job a pending connection belongs to.
    pub fn pending_job(&self, conn: &str) -> Option<String> {
        lock(&self.pending).get(conn).map(|(j, _)| j.clone())
    }

    /// Lending side: hand over the socket for `conn`.
    pub fn accept(&self, conn: &str, ws: WebSocket) {
        if let Some((_, tx)) = lock(&self.pending).remove(conn) {
            let _ = tx.send(ws);
        }
    }
}

async fn pipe(a: WebSocket, b: WebSocket) {
    let (mut a_tx, mut a_rx) = a.split();
    let (mut b_tx, mut b_rx) = b.split();
    let ab = async {
        while let Some(Ok(m)) = a_rx.next().await {
            let close = matches!(m, Message::Close(_));
            if matches!(m, Message::Binary(_) | Message::Close(_)) && b_tx.send(m).await.is_err() {
                break;
            }
            if close {
                break;
            }
        }
        let _ = b_tx.close().await;
    };
    let ba = async {
        while let Some(Ok(m)) = b_rx.next().await {
            let close = matches!(m, Message::Close(_));
            if matches!(m, Message::Binary(_) | Message::Close(_)) && a_tx.send(m).await.is_err() {
                break;
            }
            if close {
                break;
            }
        }
        let _ = a_tx.close().await;
    };
    tokio::join!(ab, ba);
}
