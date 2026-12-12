#![forbid(unsafe_code)]
#![warn(clippy::all)]

pub mod import_download;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures_util::StreamExt;
use reqwest::{header, Method, StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::sync::Semaphore;

pub const MAX_REDIRECTS: u8 = 5;
pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_API_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Provider {
    Nexus,
    ModDb,
    GameBanana,
}
impl Provider {
    fn host_ok(self, h: &str) -> bool {
        let h = h.to_ascii_lowercase();
        match self {
            Self::Nexus => {
                h == "api.nexusmods.com"
                    || h.ends_with(".nexusmods.com")
                    || h.ends_with(".nexus-cdn.com")
            }
            Self::ModDb => h == "www.moddb.com" || h.ends_with(".moddb.com"),
            Self::GameBanana => h == "gamebanana.com" || h.ends_with(".gamebanana.com"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProgressEnvelope {
    pub operation_id: String,
    pub completed: u64,
    pub total: Option<u64>,
    pub current_item: Option<String>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CurrentEnvelope<T> {
    pub operation_id: String,
    pub value: T,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_unix: Option<i64>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub operation_id: Option<String>,
    pub code: String,
    pub message: String,
    pub status: Option<u16>,
    pub retry_after_ms: Option<u64>,
    pub quota: BTreeMap<String, QuotaWindow>,
}
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("invalid or unsafe URL: {0}")]
    Url(String),
    #[error("HTTP {status}: {message}")]
    Http {
        status: u16,
        message: String,
        envelope: Box<ErrorEnvelope>,
    },
    #[error("response exceeded {limit} bytes")]
    TooLarge { limit: u64 },
    #[error("operation cancelled")]
    Cancelled,
    #[error("download timed out while waiting for data")]
    DownloadTimeout,
    #[error("download is empty or incomplete")]
    IncompleteDownload,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("request: {0}")]
    Request(#[from] reqwest::Error),
    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("XML: {0}")]
    Xml(String),
    #[error("authentication is unavailable: {0}")]
    Auth(String),
    #[error("unsupported contract: {0}")]
    Unsupported(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

#[derive(Clone, Copy)]
enum Authentication<'a> {
    GameBananaCookie(&'a str),
    NexusBearer(&'a str),
}

impl Authentication<'_> {
    fn allowed_for(self, url: &Url) -> bool {
        match self {
            Self::GameBananaCookie(_) => url.host_str() == Some("gamebanana.com"),
            Self::NexusBearer(_) => url.host_str() == Some("api.nexusmods.com"),
        }
    }
}

pub trait SecretStore: Send + Sync {
    type Error: std::error::Error + Send + Sync + 'static;
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>, Self::Error>;
    fn put(&self, name: &str, value: &[u8]) -> Result<(), Self::Error>;
    fn delete(&self, name: &str) -> Result<(), Self::Error>;
}
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    max_redirects: u8,
    pace: Arc<Semaphore>,
    transfers: Arc<Semaphore>,
    min_interval: Duration,
}
impl Client {
    pub fn new(
        timeout: Duration,
        max_concurrent: u32,
        min_interval: Duration,
    ) -> Result<Self, RuntimeError> {
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(timeout)
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(30))
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .user_agent("DeltamodNetworkRuntime/0.1")
                .build()?,
            max_redirects: MAX_REDIRECTS,
            pace: Arc::new(Semaphore::new(max_concurrent.max(1) as usize)),
            transfers: Arc::new(Semaphore::new(max_concurrent.max(1) as usize)),
            min_interval,
        })
    }
    pub fn with_redirect_limit(mut self, n: u8) -> Self {
        self.max_redirects = n;
        self
    }
}

fn safe_url(provider: Provider, raw: &str) -> Result<Url, RuntimeError> {
    let u = Url::parse(raw).map_err(|e| RuntimeError::Url(e.to_string()))?;
    if u.scheme() != "https" || u.username() != "" || u.password().is_some() {
        return Err(RuntimeError::Url(
            "HTTPS URL without credentials required".into(),
        ));
    }
    let h = u
        .host_str()
        .ok_or_else(|| RuntimeError::Url("missing host".into()))?;
    if h == "localhost" || h.parse::<std::net::IpAddr>().is_ok() || !provider.host_ok(h) {
        return Err(RuntimeError::Url(format!("host not allowed: {h}")));
    }
    Ok(u)
}
fn retry_after(h: &header::HeaderMap) -> Option<u64> {
    h.get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .and_then(|s| s.checked_mul(1000))
}
fn quota(h: &header::HeaderMap) -> BTreeMap<String, QuotaWindow> {
    let mut m = BTreeMap::new();
    for (k, v) in h {
        let n = k.as_str().to_ascii_lowercase();
        if let Some(x) = n.strip_prefix("x-rl-") {
            if let Some((p, f)) = x.split_once('-') {
                if let Ok(v) = v.to_str().unwrap_or("").parse() {
                    let q = m.entry(p.to_owned()).or_insert(QuotaWindow {
                        limit: None,
                        remaining: None,
                        reset_unix: None,
                    });
                    match f {
                        "limit" => q.limit = Some(v),
                        "remaining" => q.remaining = Some(v),
                        "reset" => q.reset_unix = Some(v as i64),
                        _ => {}
                    }
                }
            }
        }
    }
    m
}
#[derive(Clone, Copy, PartialEq)]
enum RequestPolicy {
    Api,
    AllowHttpError,
    Transfer,
}

impl Client {
    async fn send(
        &self,
        provider: Provider,
        method: Method,
        start: &str,
        auth: Option<Authentication<'_>>,
        body: Option<serde_json::Value>,
    ) -> Result<reqwest::Response, RuntimeError> {
        self.send_with_error_policy(provider, method, start, auth, body, RequestPolicy::Api)
            .await
    }

    async fn send_with_error_policy(
        &self,
        provider: Provider,
        method: Method,
        start: &str,
        auth: Option<Authentication<'_>>,
        body: Option<serde_json::Value>,
        policy: RequestPolicy,
    ) -> Result<reqwest::Response, RuntimeError> {
        let permit = self
            .pace
            .acquire()
            .await
            .map_err(|_| RuntimeError::Cancelled)?;
        let mut url = safe_url(provider, start)?;
        for hop in 0..=self.max_redirects {
            let mut r = self.http.request(method.clone(), url.clone());
            if policy == RequestPolicy::Transfer {
                r = r
                    .header(header::ACCEPT_ENCODING, "identity")
                    .timeout(import_download::TRANSFER_TIMEOUT);
            }
            if provider == Provider::Nexus && url.host_str() == Some("api.nexusmods.com") {
                r = r
                    .header("application-name", "Deltamod Community")
                    .header("application-version", "2.0.3");
            }
            if let Some(auth) = auth.filter(|value| value.allowed_for(&url)) {
                r = match auth {
                    Authentication::GameBananaCookie(cookie) => r.header(header::COOKIE, cookie),
                    Authentication::NexusBearer(token) => r.bearer_auth(token),
                };
            }
            if let Some(b) = body.clone() {
                r = r.json(&b);
            }
            let response = r.send().await?;
            if response.status().is_redirection() {
                let loc = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| RuntimeError::Url("redirect without Location".into()))?;
                if hop == self.max_redirects {
                    return Err(RuntimeError::Url("redirect limit exceeded".into()));
                }
                url = safe_url(
                    provider,
                    url.join(loc)
                        .map_err(|e| RuntimeError::Url(e.to_string()))?
                        .as_str(),
                )?;
                continue;
            }
            drop(permit);
            if !response.status().is_success() && policy != RequestPolicy::AllowHttpError {
                let env = ErrorEnvelope {
                    operation_id: None,
                    code: format!("HTTP_{}", response.status().as_u16()),
                    message: response
                        .status()
                        .canonical_reason()
                        .unwrap_or("request failed")
                        .into(),
                    status: Some(response.status().as_u16()),
                    retry_after_ms: retry_after(response.headers()),
                    quota: quota(response.headers()),
                };
                return Err(RuntimeError::Http {
                    status: response.status().as_u16(),
                    message: env.message.clone(),
                    envelope: Box::new(env),
                });
            }
            return Ok(response);
        }
        Err(RuntimeError::Url("redirect loop".into()))
    }
    pub async fn json<T: for<'de> Deserialize<'de>>(
        &self,
        provider: Provider,
        url: &str,
        auth: Option<&str>,
    ) -> Result<T, RuntimeError> {
        let auth = auth.map(|value| match provider {
            Provider::Nexus => Authentication::NexusBearer(value),
            Provider::GameBanana => Authentication::GameBananaCookie(value),
            Provider::ModDb => Authentication::GameBananaCookie(value),
        });
        self.request_json(provider, Method::GET, url, auth, None)
            .await
    }

    pub async fn nexus_graphql(
        &self,
        body: serde_json::Value,
        access_token: Option<&str>,
    ) -> Result<serde_json::Value, RuntimeError> {
        self.request_json(
            Provider::Nexus,
            Method::POST,
            "https://api.nexusmods.com/v2/graphql",
            access_token.map(Authentication::NexusBearer),
            Some(body),
        )
        .await
    }

    async fn request_json<T: for<'de> Deserialize<'de>>(
        &self,
        provider: Provider,
        method: Method,
        url: &str,
        auth: Option<Authentication<'_>>,
        body: Option<serde_json::Value>,
    ) -> Result<T, RuntimeError> {
        let response = self.send(provider, method, url, auth, body).await?;
        let bytes = read_limited(response, MAX_API_RESPONSE_BYTES).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn download<F>(
        &self,
        provider: Provider,
        operation_id: String,
        url: &str,
        auth: Option<&str>,
        max_bytes: u64,
        cancel: &tokio::sync::watch::Receiver<bool>,
        mut progress: F,
    ) -> Result<PathBuf, RuntimeError>
    where
        F: FnMut(ProgressEnvelope) + Send,
    {
        let auth = auth.map(|value| match provider {
            Provider::Nexus => Authentication::NexusBearer(value),
            Provider::GameBanana => Authentication::GameBananaCookie(value),
            Provider::ModDb => Authentication::GameBananaCookie(value),
        });
        if !import_download::valid_operation_id(&operation_id) || max_bytes == 0 {
            return Err(RuntimeError::InvalidInput(
                "invalid download operation or byte limit".into(),
            ));
        }
        let url = safe_url(provider, url)?;
        import_download::cancellable(cancel, async {
            tokio::time::timeout(import_download::TRANSFER_TIMEOUT, async {
                let _permit = self
                    .transfers
                    .acquire()
                    .await
                    .map_err(|_| RuntimeError::Cancelled)?;
                let response = self
                    .send_with_error_policy(
                        provider,
                        Method::GET,
                        url.as_str(),
                        auth,
                        None,
                        RequestPolicy::Transfer,
                    )
                    .await?;
                let mut downloaded = import_download::receive_download(
                    response,
                    operation_id,
                    url,
                    max_bytes,
                    self.min_interval,
                    |mut event| {
                        event.current_item = None;
                        progress(event);
                    },
                )
                .await?;
                // This legacy API transfers temporary-file ownership to its caller.
                Ok(std::mem::take(&mut downloaded.path))
            })
            .await
            .map_err(|_| RuntimeError::DownloadTimeout)?
        })
        .await
    }
}

async fn read_limited(response: reqwest::Response, limit: u64) -> Result<Vec<u8>, RuntimeError> {
    if response.content_length().is_some_and(|size| size > limit) {
        return Err(RuntimeError::TooLarge { limit });
    }
    let mut output = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if output.len() as u64 + chunk.len() as u64 > limit {
            return Err(RuntimeError::TooLarge { limit });
        }
        output.extend_from_slice(&chunk);
    }
    Ok(output)
}

mod providers;

pub use providers::*;
