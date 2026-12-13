//! HTTP client for the coordinator API.

use anyhow::{Result, anyhow};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::time::Duration;

#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    pub msg: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (HTTP {})", self.msg, self.status)
    }
}

impl std::error::Error for HttpError {}

/// The HTTP status of an error from [`Client`], if it was an API error.
pub fn status_of(e: &anyhow::Error) -> Option<u16> {
    e.downcast_ref::<HttpError>().map(|h| h.status)
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    /// Shared by every clone, so a team that moved (new address) is followed everywhere at once.
    base: std::sync::Arc<std::sync::RwLock<String>>,
    token: Option<String>,
}

impl Client {
    pub fn new(base: &str, token: Option<&str>) -> Self {
        Self::with_timeout(base, token, Duration::from_secs(30))
    }

    pub fn with_timeout(base: &str, token: Option<&str>, timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(concat!("idlehands/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("http client");
        Self { http, base: std::sync::Arc::new(std::sync::RwLock::new(base.trim_end_matches('/').to_string())), token: token.map(String::from) }
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn base(&self) -> String {
        self.base.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Point this client (and all its clones) at a new server address.
    pub fn set_base(&self, base: &str) {
        *self.base.write().unwrap_or_else(|p| p.into_inner()) = base.trim_end_matches('/').to_string();
    }

    fn req(&self, m: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(m, format!("{}{}", self.base(), path));
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }

    async fn finish<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
        let status = resp.status();
        let bytes = resp.bytes().await?;
        if !status.is_success() {
            let msg = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v["error"].as_str().map(String::from))
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned());
            return Err(HttpError { status: status.as_u16(), msg }.into());
        }
        serde_json::from_slice(&bytes).map_err(|e| anyhow!("bad response from server: {e}"))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        Self::finish(self.req(reqwest::Method::GET, path).send().await?).await
    }

    pub async fn post<B: Serialize + ?Sized, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        Self::finish(self.req(reqwest::Method::POST, path).json(body).send().await?).await
    }

    pub async fn put_blob(&self, bytes: Vec<u8>) -> Result<String> {
        let v: Value = Self::finish(
            self.req(reqwest::Method::POST, "/v1/blobs").timeout(Duration::from_secs(600)).body(bytes).send().await?,
        )
        .await?;
        v["id"].as_str().map(String::from).ok_or_else(|| anyhow!("no blob id"))
    }

    pub async fn get_blob(&self, id: &str) -> Result<Vec<u8>> {
        let resp = self.req(reqwest::Method::GET, &format!("/v1/blobs/{id}")).timeout(Duration::from_secs(600)).send().await?;
        if !resp.status().is_success() {
            return Err(HttpError { status: resp.status().as_u16(), msg: "blob download failed".into() }.into());
        }
        Ok(resp.bytes().await?.to_vec())
    }
}
