//! Mistral Vibe upstream HTTP/SSE transport client with retry, `Retry-After`,
//! 401 credential refresh, OIDC no-redirect safety, and stream idle timeouts.

pub mod sse;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_stream::try_stream;
use chrono::{DateTime, NaiveDateTime, Utc};
use futures_util::{Stream, StreamExt};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use reqwest::StatusCode;
use tracing::{debug, warn};

use crate::accounts::{AccountPool, SelectedAccount};
use crate::auth::{build_http_client_with_proxy, ResolvedCredential};
use crate::config::ProxyConfig;
use crate::error::{parse_upstream_error_body, ProxyError};
use crate::upstream::sse::{SseFrame, SseParser};

/// Maximum exponential backoff cap in seconds (matching Mistral Vibe `_retry.py`).
const MAX_BACKOFF_SECS: f64 = 30.0;

/// Base backoff in seconds for the first retry attempt.
const BASE_BACKOFF_SECS: f64 = 0.5;

/// Exponential backoff multiplier per attempt.
const BACKOFF_MULTIPLIER: f64 = 1.5;

/// Async credential provider trait for upstream Mistral requests.
pub trait CredentialProvider: Send + Sync {
    fn resolve<'a>(
        &'a self,
        target_url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ResolvedCredential, ProxyError>> + Send + 'a>>;

    /// Notify provider of HTTP 401; returns `Ok(true)` if credentials were refreshed and caller should retry once.
    fn on_unauthorized<'a>(
        &'a self,
        observed_revision: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ProxyError>> + Send + 'a>>;
}

/// Active upstream SSE stream along with Mistral's correlation ID and winning account ID.
pub struct UpstreamStream {
    pub correlation_id: Option<String>,
    pub account_id: Option<String>,
    pub frames: Pin<Box<dyn Stream<Item = Result<String, ProxyError>> + Send>>,
}

/// Non-streaming JSON response from Mistral along with correlation ID and winning account ID.
#[derive(Debug, Clone)]
pub struct UpstreamJson {
    pub body: serde_json::Value,
    pub correlation_id: Option<String>,
    pub account_id: Option<String>,
}

#[derive(Clone)]
enum UpstreamBackend {
    SingleCredential {
        client_follow: reqwest::Client,
        client_no_redirect: reqwest::Client,
        credentials: Arc<dyn CredentialProvider>,
    },
    AccountPool(Arc<AccountPool>),
}

/// Upstream HTTP/SSE transport client emulating Mistral Vibe's native backend.
#[derive(Clone)]
pub struct MistralUpstreamClient {
    config: ProxyConfig,
    backend: UpstreamBackend,
}

impl std::fmt::Debug for MistralUpstreamClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MistralUpstreamClient")
            .field("api_base", &self.config.api_base)
            .field("timeout", &self.config.timeout)
            .field("stream_idle_timeout", &self.config.stream_idle_timeout)
            .field("retry_max_elapsed", &self.config.retry_max_elapsed)
            .finish_non_exhaustive()
    }
}

impl MistralUpstreamClient {
    /// Construct a new upstream client with both redirect-following (API key) and
    /// no-redirect (OIDC user token) HTTP clients using a single `CredentialProvider`.
    pub fn new(
        config: ProxyConfig,
        credentials: Arc<dyn CredentialProvider>,
    ) -> Result<Self, ProxyError> {
        let client_follow = build_http_client(&config, true)?;
        let client_no_redirect = build_http_client(&config, false)?;
        Ok(Self {
            config,
            backend: UpstreamBackend::SingleCredential {
                client_follow,
                client_no_redirect,
                credentials,
            },
        })
    }

    /// Construct a new upstream client backed by a multi-account [`AccountPool`] with
    /// per-account proxy routing, automatic failover, and live telemetry.
    pub fn with_account_pool(
        config: ProxyConfig,
        pool: Arc<AccountPool>,
    ) -> Result<Self, ProxyError> {
        Ok(Self {
            config,
            backend: UpstreamBackend::AccountPool(pool),
        })
    }

    /// Resolve the upstream `/v1/chat/completions` URL from `config.api_base`.
    pub fn chat_completions_url(&self) -> String {
        chat_completions_url_from_base(&self.config.api_base)
    }

    /// Execute a non-streaming `/v1/chat/completions` request and parse the JSON response.
    pub async fn chat_completions_json(
        &self,
        payload: &serde_json::Value,
        affinity_id: Option<&str>,
    ) -> Result<UpstreamJson, ProxyError> {
        self.chat_completions_json_for_account(payload, affinity_id, None)
            .await
    }

    /// Execute a non-streaming `/v1/chat/completions` request optionally pinned to `requested_account`.
    pub async fn chat_completions_json_for_account(
        &self,
        payload: &serde_json::Value,
        affinity_id: Option<&str>,
        requested_account: Option<&str>,
    ) -> Result<UpstreamJson, ProxyError> {
        let (response, correlation_id, account_id) = self
            .send_with_retry(payload, affinity_id, false, requested_account)
            .await?;
        let raw_text = response.text().await.map_err(|err| {
            ProxyError::UpstreamTransport(format!("failed reading upstream response body: {err}"))
        })?;
        let body: serde_json::Value = serde_json::from_str(&raw_text).map_err(|err| {
            ProxyError::UpstreamTransport(format!("invalid JSON from upstream Mistral API: {err}"))
        })?;
        Ok(UpstreamJson {
            body,
            correlation_id,
            account_id,
        })
    }

    /// Execute a streaming `/v1/chat/completions` request and return an incremental SSE frame stream.
    pub async fn chat_completions_stream(
        &self,
        payload: &serde_json::Value,
        affinity_id: Option<&str>,
    ) -> Result<UpstreamStream, ProxyError> {
        self.chat_completions_stream_for_account(payload, affinity_id, None)
            .await
    }

    /// Execute a streaming `/v1/chat/completions` request optionally pinned to `requested_account`.
    pub async fn chat_completions_stream_for_account(
        &self,
        payload: &serde_json::Value,
        affinity_id: Option<&str>,
        requested_account: Option<&str>,
    ) -> Result<UpstreamStream, ProxyError> {
        let (response, correlation_id, account_id) = self
            .send_with_retry(payload, affinity_id, true, requested_account)
            .await?;
        let idle_timeout = self.config.stream_idle_timeout;

        let stream = try_stream! {
            let mut byte_stream = response.bytes_stream();
            let mut parser = SseParser::new();

            loop {
                let next_chunk = match idle_timeout {
                    Some(timeout) => tokio::time::timeout(timeout, byte_stream.next())
                        .await
                        .map_err(|_| {
                            ProxyError::UpstreamTransport(format!(
                                "upstream stream idle timeout after {}ms",
                                timeout.as_millis()
                            ))
                        })?,
                    None => byte_stream.next().await,
                };

                match next_chunk {
                    Some(Ok(chunk)) => {
                        for frame in parser.push_bytes(&chunk) {
                            match frame {
                                SseFrame::Data(data) => yield data,
                                SseFrame::Done => return,
                            }
                        }
                    }
                    Some(Err(err)) => {
                        Err(ProxyError::IncompleteStream(format!(
                            "upstream stream interrupted: {err}"
                        )))?;
                    }
                    None => {
                        for frame in parser.finish() {
                            match frame {
                                SseFrame::Data(data) => yield data,
                                SseFrame::Done => return,
                            }
                        }
                        break;
                    }
                }
            }
        };

        Ok(UpstreamStream {
            correlation_id,
            account_id,
            frames: Box::pin(stream),
        })
    }

    async fn send_with_retry(
        &self,
        payload: &serde_json::Value,
        affinity_id: Option<&str>,
        accept_sse: bool,
        requested_account: Option<&str>,
    ) -> Result<(reqwest::Response, Option<String>, Option<String>), ProxyError> {
        let body_bytes = serde_json::to_vec(payload).map_err(|err| {
            ProxyError::Internal(format!("failed to serialize upstream payload: {err}"))
        })?;

        match &self.backend {
            UpstreamBackend::SingleCredential {
                client_follow,
                client_no_redirect,
                credentials,
            } => {
                let (resp, cid) = self
                    .send_single_credential(
                        client_follow,
                        client_no_redirect,
                        credentials.as_ref(),
                        &body_bytes,
                        affinity_id,
                        accept_sse,
                    )
                    .await?;
                Ok((resp, cid, None))
            }
            UpstreamBackend::AccountPool(pool) => {
                self.send_via_account_pool(
                    pool,
                    &body_bytes,
                    affinity_id,
                    accept_sse,
                    requested_account,
                )
                .await
            }
        }
    }

    async fn send_single_credential(
        &self,
        client_follow: &reqwest::Client,
        client_no_redirect: &reqwest::Client,
        credentials: &dyn CredentialProvider,
        body_bytes: &[u8],
        affinity_id: Option<&str>,
        accept_sse: bool,
    ) -> Result<(reqwest::Response, Option<String>), ProxyError> {
        let url = self.chat_completions_url();
        let started = Instant::now();
        let mut attempt: u32 = 0;
        let mut auth_retried = false;

        loop {
            let cred = credentials.resolve(&url).await?;
            let headers = self.build_headers(&cred, affinity_id, accept_sse)?;
            let client = if cred.follow_redirects {
                client_follow
            } else {
                client_no_redirect
            };

            let send_result = client
                .post(&url)
                .headers(headers)
                .body(body_bytes.to_vec())
                .send()
                .await;

            match send_result {
                Ok(response) => {
                    let status = response.status();
                    let correlation_id = extract_correlation_id(response.headers());

                    if status.is_success() {
                        return Ok((response, correlation_id));
                    }

                    // HTTP 401: allow one immediate credential refresh retry.
                    if status == StatusCode::UNAUTHORIZED && !auth_retried {
                        auth_retried = true;
                        let refreshed = credentials.on_unauthorized(&cred.revision).await?;
                        if refreshed {
                            debug!(
                                correlation_id = ?correlation_id,
                                "upstream returned 401; credentials refreshed, retrying once"
                            );
                            continue;
                        }
                    }

                    // Retryable upstream status codes with Retry-After / exponential backoff.
                    if is_retryable_status(status) {
                        let retry_after = parse_retry_after(response.headers());
                        attempt = attempt.saturating_add(1);
                        if let Some(delay) = compute_retry_delay(
                            attempt,
                            retry_after,
                            self.config.retry_max_elapsed,
                            started.elapsed(),
                        ) {
                            warn!(
                                status = status.as_u16(),
                                attempt,
                                delay_ms = delay.as_millis() as u64,
                                correlation_id = ?correlation_id,
                                "retryable upstream HTTP status; backing off before retry"
                            );
                            drop(response);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            continue;
                        }
                    }

                    // Terminal HTTP error: parse Mistral/OpenAI error body.
                    let raw_body = response.text().await.unwrap_or_default();
                    let (message, error_type, code) = parse_upstream_error_body(&raw_body);

                    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                        warn!(
                            status = status.as_u16(),
                            correlation_id = ?correlation_id,
                            "upstream authentication rejected"
                        );
                        return Err(ProxyError::UpstreamAuth {
                            status: status.as_u16(),
                            message,
                        });
                    }

                    return Err(ProxyError::UpstreamHttp {
                        status: status.as_u16(),
                        message,
                        error_type,
                        code,
                        correlation_id,
                    });
                }
                Err(err) => {
                    if is_retryable_transport_error(&err) {
                        attempt = attempt.saturating_add(1);
                        if let Some(delay) = compute_retry_delay(
                            attempt,
                            None,
                            self.config.retry_max_elapsed,
                            started.elapsed(),
                        ) {
                            warn!(
                                attempt,
                                delay_ms = delay.as_millis() as u64,
                                error = %err,
                                "transient upstream transport error; backing off before retry"
                            );
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            continue;
                        }
                    }
                    return Err(ProxyError::UpstreamTransport(format!(
                        "upstream request failed: {err}"
                    )));
                }
            }
        }
    }

    async fn send_via_account_pool(
        &self,
        pool: &AccountPool,
        body_bytes: &[u8],
        affinity_id: Option<&str>,
        accept_sse: bool,
        requested_account: Option<&str>,
    ) -> Result<(reqwest::Response, Option<String>, Option<String>), ProxyError> {
        let candidates = pool.select_candidates(requested_account)?;

        if candidates.len() == 1 {
            if let Some(selected) = candidates.first() {
                return self
                    .send_single_pool_account(pool, selected, body_bytes, affinity_id, accept_sse)
                    .await;
            }
        }

        // Multi-account failover: fail over immediately across healthy candidates without
        // blocking the user on backoff sleeps.
        let mut last_err: Option<ProxyError> = None;

        for selected in candidates {
            let api_base = selected
                .api_base
                .as_deref()
                .unwrap_or(&self.config.api_base);
            let url = chat_completions_url_from_base(api_base);

            let mut auth_retried = false;
            loop {
                let cred = match pool.resolve_account_credential(&selected, &url).await {
                    Ok(c) => c,
                    Err(err) => {
                        let is_auth_error = matches!(
                            err,
                            ProxyError::AuthRequired(_)
                                | ProxyError::AuthFailed(_)
                                | ProxyError::UpstreamAuth { .. }
                        );
                        pool.record_failure(
                            &selected.id,
                            None,
                            None,
                            is_auth_error,
                            err.to_string(),
                        );
                        last_err = Some(err);
                        break;
                    }
                };

                let headers = self.build_headers(&cred, affinity_id, accept_sse)?;
                let client = match pool
                    .http_client_for(selected.proxy_url.as_deref(), cred.follow_redirects)
                {
                    Ok(c) => c,
                    Err(err) => {
                        pool.record_failure(&selected.id, None, None, false, err.to_string());
                        last_err = Some(err);
                        break;
                    }
                };

                let req_started = Instant::now();
                match client
                    .post(&url)
                    .headers(headers)
                    .body(body_bytes.to_vec())
                    .send()
                    .await
                {
                    Ok(response) => {
                        let latency_ms = req_started.elapsed().as_millis() as u64;
                        let status = response.status();
                        let correlation_id = extract_correlation_id(response.headers());

                        if status.is_success() {
                            pool.record_success(&selected.id, latency_ms, status.as_u16(), 0, 0);
                            return Ok((response, correlation_id, Some(selected.id)));
                        }

                        if status == StatusCode::UNAUTHORIZED && !auth_retried {
                            auth_retried = true;
                            if pool
                                .on_account_unauthorized(&selected, &cred.revision)
                                .await
                                .unwrap_or(false)
                            {
                                debug!(
                                    account_id = %selected.id,
                                    "upstream returned 401; OIDC refreshed, retrying account once"
                                );
                                continue;
                            }
                        }

                        let retry_after = parse_retry_after(response.headers());
                        let raw_body = response.text().await.unwrap_or_default();
                        let (message, error_type, code) = parse_upstream_error_body(&raw_body);

                        // Non-retryable 4xx client errors (400, 404, 413, 422, etc.) must NOT
                        // penalize healthy accounts or fail over.
                        if status.is_client_error()
                            && !matches!(status.as_u16(), 401 | 403 | 408 | 409 | 425 | 429)
                        {
                            return Err(ProxyError::UpstreamHttp {
                                status: status.as_u16(),
                                message,
                                error_type,
                                code,
                                correlation_id,
                            });
                        }

                        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                            let is_auth_error = status == StatusCode::UNAUTHORIZED;
                            warn!(
                                account_id = %selected.id,
                                status = status.as_u16(),
                                correlation_id = ?correlation_id,
                                "account auth/access rejected; failing over to next healthy account"
                            );
                            pool.record_failure(
                                &selected.id,
                                Some(status.as_u16()),
                                None,
                                is_auth_error,
                                message.clone(),
                            );
                            last_err = Some(ProxyError::UpstreamAuth {
                                status: status.as_u16(),
                                message,
                            });
                            break;
                        }

                        warn!(
                            account_id = %selected.id,
                            status = status.as_u16(),
                            correlation_id = ?correlation_id,
                            "account upstream failure; failing over to next healthy account"
                        );
                        pool.record_failure(
                            &selected.id,
                            Some(status.as_u16()),
                            retry_after,
                            false,
                            message.clone(),
                        );
                        last_err = Some(ProxyError::UpstreamHttp {
                            status: status.as_u16(),
                            message,
                            error_type,
                            code,
                            correlation_id,
                        });
                        break;
                    }
                    Err(err) => {
                        warn!(
                            account_id = %selected.id,
                            error = %err,
                            "account transport/proxy error; failing over to next healthy account"
                        );
                        let msg = format!("upstream request failed: {err}");
                        pool.record_failure(&selected.id, None, None, false, msg.clone());
                        last_err = Some(ProxyError::UpstreamTransport(msg));
                        break;
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            ProxyError::AuthRequired("No healthy Mistral accounts available".to_owned())
        }))
    }

    async fn send_single_pool_account(
        &self,
        pool: &AccountPool,
        selected: &SelectedAccount,
        body_bytes: &[u8],
        affinity_id: Option<&str>,
        accept_sse: bool,
    ) -> Result<(reqwest::Response, Option<String>, Option<String>), ProxyError> {
        let api_base = selected
            .api_base
            .as_deref()
            .unwrap_or(&self.config.api_base);
        let url = chat_completions_url_from_base(api_base);

        let started = Instant::now();
        let mut attempt: u32 = 0;
        let mut auth_retried = false;

        loop {
            let cred = pool.resolve_account_credential(selected, &url).await?;
            let headers = self.build_headers(&cred, affinity_id, accept_sse)?;
            let client =
                pool.http_client_for(selected.proxy_url.as_deref(), cred.follow_redirects)?;

            let req_started = Instant::now();
            let send_result = client
                .post(&url)
                .headers(headers)
                .body(body_bytes.to_vec())
                .send()
                .await;

            match send_result {
                Ok(response) => {
                    let latency_ms = req_started.elapsed().as_millis() as u64;
                    let status = response.status();
                    let correlation_id = extract_correlation_id(response.headers());

                    if status.is_success() {
                        pool.record_success(&selected.id, latency_ms, status.as_u16(), 0, 0);
                        return Ok((response, correlation_id, Some(selected.id.clone())));
                    }

                    if status == StatusCode::UNAUTHORIZED && !auth_retried {
                        auth_retried = true;
                        if pool
                            .on_account_unauthorized(selected, &cred.revision)
                            .await?
                        {
                            debug!(
                                account_id = %selected.id,
                                correlation_id = ?correlation_id,
                                "upstream returned 401; credentials refreshed, retrying once"
                            );
                            continue;
                        }
                    }

                    let retry_after = parse_retry_after(response.headers());
                    if is_retryable_status(status) {
                        attempt = attempt.saturating_add(1);
                        if let Some(delay) = compute_retry_delay(
                            attempt,
                            retry_after,
                            self.config.retry_max_elapsed,
                            started.elapsed(),
                        ) {
                            warn!(
                                account_id = %selected.id,
                                status = status.as_u16(),
                                attempt,
                                delay_ms = delay.as_millis() as u64,
                                correlation_id = ?correlation_id,
                                "retryable upstream HTTP status; backing off before retry"
                            );
                            drop(response);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            continue;
                        }
                    }

                    let raw_body = response.text().await.unwrap_or_default();
                    let (message, error_type, code) = parse_upstream_error_body(&raw_body);

                    // Do not penalize account on non-retryable 4xx client errors (400, 404, 413, 422, etc.).
                    if status.is_client_error()
                        && !matches!(status.as_u16(), 401 | 403 | 408 | 409 | 425 | 429)
                    {
                        return Err(ProxyError::UpstreamHttp {
                            status: status.as_u16(),
                            message,
                            error_type,
                            code,
                            correlation_id,
                        });
                    }

                    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                        let is_auth_error = status == StatusCode::UNAUTHORIZED;
                        pool.record_failure(
                            &selected.id,
                            Some(status.as_u16()),
                            None,
                            is_auth_error,
                            message.clone(),
                        );
                        return Err(ProxyError::UpstreamAuth {
                            status: status.as_u16(),
                            message,
                        });
                    }

                    pool.record_failure(
                        &selected.id,
                        Some(status.as_u16()),
                        retry_after,
                        false,
                        message.clone(),
                    );
                    return Err(ProxyError::UpstreamHttp {
                        status: status.as_u16(),
                        message,
                        error_type,
                        code,
                        correlation_id,
                    });
                }
                Err(err) => {
                    if is_retryable_transport_error(&err) {
                        attempt = attempt.saturating_add(1);
                        if let Some(delay) = compute_retry_delay(
                            attempt,
                            None,
                            self.config.retry_max_elapsed,
                            started.elapsed(),
                        ) {
                            warn!(
                                account_id = %selected.id,
                                attempt,
                                delay_ms = delay.as_millis() as u64,
                                error = %err,
                                "transient upstream transport error; backing off before retry"
                            );
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            continue;
                        }
                    }
                    let msg = format!("upstream request failed: {err}");
                    pool.record_failure(&selected.id, None, None, false, msg.clone());
                    return Err(ProxyError::UpstreamTransport(msg));
                }
            }
        }
    }

    fn build_headers(
        &self,
        cred: &ResolvedCredential,
        affinity_id: Option<&str>,
        accept_sse: bool,
    ) -> Result<HeaderMap, ProxyError> {
        let mut headers = HeaderMap::new();
        let mut has_custom_user_agent = false;
        let mut has_custom_accept = false;

        for (k, v) in &self.config.extra_headers {
            let name = HeaderName::from_bytes(k.trim().as_bytes()).map_err(|err| {
                ProxyError::Config(format!("invalid extra header name `{k}`: {err}"))
            })?;
            let value = HeaderValue::from_str(v).map_err(|err| {
                ProxyError::Config(format!("invalid extra header value for `{k}`: {err}"))
            })?;
            if name == USER_AGENT {
                has_custom_user_agent = true;
            }
            if name == ACCEPT {
                has_custom_accept = true;
            }
            headers.insert(name, value);
        }

        for (k, v) in &cred.extra_headers {
            let name = HeaderName::from_bytes(k.trim().as_bytes()).map_err(|err| {
                ProxyError::Config(format!("invalid credential header name `{k}`: {err}"))
            })?;
            let value = HeaderValue::from_str(v).map_err(|err| {
                ProxyError::Config(format!(
                    "invalid credential header value for `{k}`: {err}"
                ))
            })?;
            headers.insert(name, value);
        }

        if !has_custom_user_agent {
            let ua = HeaderValue::from_str(&self.config.user_agent).map_err(|err| {
                ProxyError::Config(format!("invalid user-agent header value: {err}"))
            })?;
            headers.insert(USER_AGENT, ua);
        }

        if !has_custom_accept {
            let accept = if accept_sse {
                HeaderValue::from_static("text/event-stream")
            } else {
                HeaderValue::from_static("application/json")
            };
            headers.insert(ACCEPT, accept);
        }

        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        let auth_val = HeaderValue::from_str(&format!("Bearer {}", cred.bearer_token))
            .map_err(|_| ProxyError::AuthFailed("credential token contains invalid header characters".to_owned()))?;
        headers.insert(AUTHORIZATION, auth_val);

        if let Some(affinity) = affinity_id.map(str::trim).filter(|s| !s.is_empty()) {
            let val = HeaderValue::from_str(affinity).map_err(|err| {
                ProxyError::InvalidRequest(format!("invalid x-affinity header value: {err}"))
            })?;
            headers.insert(HeaderName::from_static("x-affinity"), val);
        }

        Ok(headers)
    }
}

fn build_http_client(
    config: &ProxyConfig,
    follow_redirects: bool,
) -> Result<reqwest::Client, ProxyError> {
    build_http_client_with_proxy(
        config.timeout,
        config.enable_system_trust_store,
        follow_redirects,
        None,
    )
}

/// Resolve `{api_base}` into the full `/chat/completions` URL.
///
/// - `https://api.mistral.ai/v1` -> `https://api.mistral.ai/v1/chat/completions`
/// - `https://api.mistral.ai` -> `https://api.mistral.ai/v1/chat/completions`
/// - `http://127.0.0.1:12345/v1` -> `http://127.0.0.1:12345/v1/chat/completions`
/// - `https://proxy.example.com/custom/v2` -> `https://proxy.example.com/custom/v2/chat/completions`
pub fn chat_completions_url_from_base(api_base: &str) -> String {
    let trimmed = api_base.trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        return trimmed.to_owned();
    }
    if ends_with_version_segment(trimmed) {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

fn ends_with_version_segment(url_str: &str) -> bool {
    let path = url::Url::parse(url_str)
        .map(|u| u.path().trim_end_matches('/').to_owned())
        .unwrap_or_else(|_| url_str.trim_end_matches('/').to_owned());
    let Some(last_segment) = path.rsplit('/').next() else {
        return false;
    };
    let Some(digits) = last_segment.strip_prefix('v') else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn extract_correlation_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("mistral-correlation-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// HTTP statuses retried by Mistral Vibe (`_retry.py`).
pub fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status.as_u16(),
        408 | 409 | 425 | 429 | 500 | 502 | 503 | 504 | 520 | 529
    )
}

fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    !err.is_builder() && !err.is_redirect()
}

/// Parse HTTP `Retry-After` header (non-negative seconds or HTTP-date).
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    parse_retry_after_value(raw, Utc::now())
}

fn parse_retry_after_value(raw: &str, now: DateTime<Utc>) -> Option<Duration> {
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some(Duration::from_secs_f64(secs));
        }
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(raw) {
        let delta = dt.with_timezone(&Utc).signed_duration_since(now);
        return Some(delta.to_std().unwrap_or(Duration::ZERO));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%a, %d %b %Y %H:%M:%S GMT") {
        let dt = naive.and_utc();
        let delta = dt.signed_duration_since(now);
        return Some(delta.to_std().unwrap_or(Duration::ZERO));
    }
    None
}

fn compute_retry_delay(
    attempt: u32,
    retry_after: Option<Duration>,
    max_elapsed: Duration,
    elapsed: Duration,
) -> Option<Duration> {
    if max_elapsed.is_zero() || elapsed >= max_elapsed {
        return None;
    }
    let remaining = max_elapsed.saturating_sub(elapsed);
    let delay = match retry_after {
        Some(ra) => ra.min(remaining),
        None => {
            let exp = attempt.saturating_sub(1).min(30) as i32;
            let base = BASE_BACKOFF_SECS * BACKOFF_MULTIPLIER.powi(exp);
            let with_jitter = (base + jitter_unit()).min(MAX_BACKOFF_SECS);
            Duration::from_secs_f64(with_jitter).min(remaining)
        }
    };
    Some(delay)
}

fn jitter_unit() -> f64 {
    let mut buf = [0u8; 8];
    if getrandom::fill(&mut buf).is_ok() {
        let bits = u64::from_le_bytes(buf) >> 11;
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    } else {
        0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{HeaderMap as AxumHeaderMap, StatusCode as AxumStatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::Router;
    use bytes::Bytes;
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    use crate::auth::{CredentialKind, CredentialSource};

    struct MockCredentialProvider {
        current_token: Mutex<String>,
        current_revision: Mutex<String>,
        refreshed_token: Option<String>,
        kind: CredentialKind,
        extra_headers: Vec<(String, String)>,
        follow_redirects: bool,
        unauthorized_calls: AtomicUsize,
    }

    impl MockCredentialProvider {
        fn api_key(token: &str) -> Self {
            Self {
                current_token: Mutex::new(token.to_owned()),
                current_revision: Mutex::new("rev-1".to_owned()),
                refreshed_token: None,
                kind: CredentialKind::ApiKey,
                extra_headers: Vec::new(),
                follow_redirects: true,
                unauthorized_calls: AtomicUsize::new(0),
            }
        }

        fn with_refresh(mut self, next_token: &str) -> Self {
            self.refreshed_token = Some(next_token.to_owned());
            self
        }

        fn oidc(token: &str, org_id: &str, ws_id: &str) -> Self {
            Self {
                current_token: Mutex::new(token.to_owned()),
                current_revision: Mutex::new("oidc-rev-1".to_owned()),
                refreshed_token: None,
                kind: CredentialKind::OidcIdToken,
                extra_headers: vec![
                    ("x-external-organization-id".to_owned(), org_id.to_owned()),
                    ("x-external-workspace-id".to_owned(), ws_id.to_owned()),
                ],
                follow_redirects: false,
                unauthorized_calls: AtomicUsize::new(0),
            }
        }
    }

    impl CredentialProvider for MockCredentialProvider {
        fn resolve<'a>(
            &'a self,
            _target_url: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<ResolvedCredential, ProxyError>> + Send + 'a>>
        {
            Box::pin(async move {
                let token = self.current_token.lock().await.clone();
                let revision = self.current_revision.lock().await.clone();
                Ok(ResolvedCredential {
                    kind: self.kind,
                    bearer_token: token,
                    extra_headers: self.extra_headers.clone(),
                    follow_redirects: self.follow_redirects,
                    source: CredentialSource::CliFlag,
                    revision,
                })
            })
        }

        fn on_unauthorized<'a>(
            &'a self,
            _observed_revision: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<bool, ProxyError>> + Send + 'a>> {
            Box::pin(async move {
                self.unauthorized_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(ref next) = self.refreshed_token {
                    *self.current_token.lock().await = next.clone();
                    *self.current_revision.lock().await = "rev-2".to_owned();
                    Ok(true)
                } else {
                    Ok(false)
                }
            })
        }
    }

    fn test_config(base_url: String) -> ProxyConfig {
        let mut cfg = ProxyConfig::load_default();
        cfg.api_base = base_url;
        cfg.timeout = Duration::from_secs(10);
        cfg.stream_idle_timeout = Some(Duration::from_secs(5));
        cfg.retry_max_elapsed = Duration::from_secs(5);
        cfg.extra_headers.clear();
        cfg
    }

    async fn spawn_mock_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/v1")
    }

    #[test]
    fn chat_completions_url_variants() {
        assert_eq!(
            chat_completions_url_from_base("https://api.mistral.ai/v1"),
            "https://api.mistral.ai/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url_from_base("https://api.mistral.ai/v1/"),
            "https://api.mistral.ai/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url_from_base("https://api.mistral.ai"),
            "https://api.mistral.ai/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url_from_base("http://127.0.0.1:12345/v1"),
            "http://127.0.0.1:12345/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url_from_base("https://proxy.internal/api/v2"),
            "https://proxy.internal/api/v2/chat/completions"
        );
    }

    #[test]
    fn parses_retry_after_seconds_and_http_date() {
        let now = DateTime::parse_from_rfc2822("Wed, 21 Oct 2026 07:28:00 GMT")
            .expect("valid ref time")
            .with_timezone(&Utc);
        assert_eq!(
            parse_retry_after_value("7", now),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            parse_retry_after_value("0", now),
            Some(Duration::from_secs(0))
        );
        assert_eq!(
            parse_retry_after_value("Wed, 21 Oct 2026 07:28:15 GMT", now),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            parse_retry_after_value("Wed, 21 Oct 2026 07:27:00 GMT", now),
            Some(Duration::ZERO)
        );
    }

    type CapturedHeaders = Arc<Mutex<Vec<(String, String)>>>;

    #[tokio::test]
    async fn attaches_exact_headers_and_captures_correlation_id() {
        let captured_headers: CapturedHeaders = Arc::new(Mutex::new(Vec::new()));
        let state = captured_headers.clone();

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |State(store): State<CapturedHeaders>, headers: AxumHeaderMap| async move {
                        let mut guard = store.lock().await;
                        for (k, v) in &headers {
                            if let Ok(vs) = v.to_str() {
                                guard.push((k.as_str().to_owned(), vs.to_owned()));
                            }
                        }
                        Response::builder()
                            .status(AxumStatusCode::OK)
                            .header("content-type", "application/json")
                            .header("mistral-correlation-id", "corr-abc-123")
                            .body(Body::from(r#"{"id":"cmpl-1","choices":[]}"#))
                            .expect("valid response")
                    },
                ),
            )
            .with_state(state);

        let base_url = spawn_mock_server(app).await;
        let mut cfg = test_config(base_url);
        cfg.extra_headers
            .insert("x-affinity".to_owned(), "old-affinity".to_owned());
        cfg.extra_headers
            .insert("x-custom-trace".to_owned(), "trace-9".to_owned());

        let creds = Arc::new(MockCredentialProvider::oidc("oidc-secret-jwt", "org-42", "ws-7"));
        let client = MistralUpstreamClient::new(cfg.clone(), creds).expect("build client");

        let res = client
            .chat_completions_json(&serde_json::json!({"model":"devstral-2"}), Some("sess-99"))
            .await
            .expect("json request succeeded");

        assert_eq!(res.correlation_id.as_deref(), Some("corr-abc-123"));
        assert_eq!(res.body["id"], "cmpl-1");

        let hdrs = captured_headers.lock().await;
        let find = |name: &str| {
            hdrs.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(find("authorization"), Some("Bearer oidc-secret-jwt"));
        assert_eq!(find("user-agent"), Some(cfg.user_agent.as_str()));
        assert_eq!(find("x-affinity"), Some("sess-99"));
        assert_eq!(find("x-external-organization-id"), Some("org-42"));
        assert_eq!(find("x-external-workspace-id"), Some("ws-7"));
        assert_eq!(find("x-custom-trace"), Some("trace-9"));
        assert_eq!(find("content-type"), Some("application/json"));
    }

    #[tokio::test]
    async fn retries_429_with_retry_after_and_503() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let state = attempts.clone();

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|State(counter): State<Arc<AtomicUsize>>| async move {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    match n {
                        0 => Response::builder()
                            .status(AxumStatusCode::TOO_MANY_REQUESTS)
                            .header("retry-after", "0")
                            .body(Body::from(r#"{"message":"rate limited"}"#))
                            .expect("resp"),
                        1 => Response::builder()
                            .status(AxumStatusCode::SERVICE_UNAVAILABLE)
                            .header("retry-after", "0")
                            .body(Body::from(r#"{"message":"unavailable"}"#))
                            .expect("resp"),
                        _ => Response::builder()
                            .status(AxumStatusCode::OK)
                            .header("content-type", "application/json")
                            .header("mistral-correlation-id", "corr-ok")
                            .body(Body::from(r#"{"ok":true}"#))
                            .expect("resp"),
                    }
                }),
            )
            .with_state(state);

        let base_url = spawn_mock_server(app).await;
        let client = MistralUpstreamClient::new(
            test_config(base_url),
            Arc::new(MockCredentialProvider::api_key("k1")),
        )
        .expect("client");

        let res = client
            .chat_completions_json(&serde_json::json!({}), None)
            .await
            .expect("should succeed on 3rd try");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(res.body["ok"], true);
        assert_eq!(res.correlation_id.as_deref(), Some("corr-ok"));
    }

    #[tokio::test]
    async fn refreshes_credentials_once_on_401() {
        let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));
        let state = seen_auth.clone();

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |State(log): State<Arc<Mutex<Vec<String>>>>, headers: AxumHeaderMap| async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        log.lock().await.push(auth.clone());
                        if auth == "Bearer refreshed-token" {
                            Response::builder()
                                .status(AxumStatusCode::OK)
                                .body(Body::from(r#"{"ok":true}"#))
                                .expect("resp")
                        } else {
                            Response::builder()
                                .status(AxumStatusCode::UNAUTHORIZED)
                                .body(Body::from(r#"{"message":"expired token"}"#))
                                .expect("resp")
                        }
                    },
                ),
            )
            .with_state(state);

        let base_url = spawn_mock_server(app).await;
        let creds = Arc::new(
            MockCredentialProvider::api_key("stale-token").with_refresh("refreshed-token"),
        );
        let mut cfg = test_config(base_url);
        // Even with retry_max_elapsed = 0, single 401 refresh must still occur.
        cfg.retry_max_elapsed = Duration::ZERO;

        let client = MistralUpstreamClient::new(cfg, creds.clone()).expect("client");
        let res = client
            .chat_completions_json(&serde_json::json!({}), None)
            .await
            .expect("should succeed after 401 refresh");

        assert_eq!(res.body["ok"], true);
        assert_eq!(creds.unauthorized_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *seen_auth.lock().await,
            vec![
                "Bearer stale-token".to_owned(),
                "Bearer refreshed-token".to_owned()
            ]
        );
    }

    #[tokio::test]
    async fn does_not_retry_422_and_preserves_correlation_id() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let state = attempts.clone();

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|State(counter): State<Arc<AtomicUsize>>| async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Response::builder()
                        .status(AxumStatusCode::UNPROCESSABLE_ENTITY)
                        .header("mistral-correlation-id", "corr-422")
                        .body(Body::from(
                            r#"{"message":"context length exceeded","type":"invalid_request_error","code":"3000"}"#,
                        ))
                        .expect("resp")
                }),
            )
            .with_state(state);

        let base_url = spawn_mock_server(app).await;
        let client = MistralUpstreamClient::new(
            test_config(base_url),
            Arc::new(MockCredentialProvider::api_key("k1")),
        )
        .expect("client");

        let err = client
            .chat_completions_json(&serde_json::json!({}), None)
            .await
            .expect_err("422 must fail immediately");

        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        match err {
            ProxyError::UpstreamHttp {
                status,
                message,
                error_type,
                code,
                correlation_id,
            } => {
                assert_eq!(status, 422);
                assert_eq!(message, "context length exceeded");
                assert_eq!(error_type.as_deref(), Some("invalid_request_error"));
                assert_eq!(code.as_deref(), Some("3000"));
                assert_eq!(correlation_id.as_deref(), Some("corr-422"));
            }
            other => panic!("expected UpstreamHttp, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn oidc_does_not_follow_redirects() {
        let redirect_target_hits = Arc::new(AtomicUsize::new(0));
        let state = redirect_target_hits.clone();

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async move {
                    Response::builder()
                        .status(AxumStatusCode::TEMPORARY_REDIRECT)
                        .header("location", "/evil")
                        .body(Body::from("redirecting"))
                        .expect("resp")
                }),
            )
            .route(
                "/evil",
                post(|State(hits): State<Arc<AtomicUsize>>| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    AxumStatusCode::OK.into_response()
                }),
            )
            .with_state(state);

        let base_url = spawn_mock_server(app).await;
        let creds = Arc::new(MockCredentialProvider::oidc("oidc-tok", "org", "ws"));
        let client = MistralUpstreamClient::new(test_config(base_url), creds).expect("client");

        let err = client
            .chat_completions_json(&serde_json::json!({}), None)
            .await
            .expect_err("redirect must not be followed for OIDC");

        assert_eq!(redirect_target_hits.load(Ordering::SeqCst), 0);
        match err {
            ProxyError::UpstreamHttp { status, .. } => assert_eq!(status, 307),
            other => panic!("expected 307 UpstreamHttp, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn streams_sse_frames_and_enforces_idle_timeout() {
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async move {
                    let body_stream = async_stream::stream! {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: {\"delta\":\"hi\"}\n\n"));
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
                    };
                    Response::builder()
                        .status(AxumStatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .header("mistral-correlation-id", "corr-sse-1")
                        .body(Body::from_stream(body_stream))
                        .expect("resp")
                }),
            );

        let base_url = spawn_mock_server(app).await;
        let mut cfg = test_config(base_url.clone());
        cfg.stream_idle_timeout = Some(Duration::from_millis(60));

        let client = MistralUpstreamClient::new(
            cfg,
            Arc::new(MockCredentialProvider::api_key("k1")),
        )
        .expect("client");

        let mut stream = client
            .chat_completions_stream(&serde_json::json!({"stream":true}), None)
            .await
            .expect("stream opened");
        assert_eq!(stream.correlation_id.as_deref(), Some("corr-sse-1"));

        let first = stream
            .frames
            .next()
            .await
            .expect("first frame")
            .expect("valid frame");
        assert_eq!(first, r#"{"delta":"hi"}"#);

        let second = stream.frames.next().await.expect("timeout error");
        match second {
            Err(ProxyError::UpstreamTransport(msg)) => {
                assert!(msg.contains("idle timeout"), "unexpected msg: {msg}");
            }
            other => panic!("expected idle timeout error, got {other:?}"),
        }

        // Also test normal completion when idle timeout is generous.
        let mut cfg_ok = test_config(base_url);
        cfg_ok.stream_idle_timeout = Some(Duration::from_secs(2));
        let client_ok = MistralUpstreamClient::new(
            cfg_ok,
            Arc::new(MockCredentialProvider::api_key("k1")),
        )
        .expect("client");
        let mut stream_ok = client_ok
            .chat_completions_stream(&serde_json::json!({"stream":true}), None)
            .await
            .expect("stream opened");

        let mut received = Vec::new();
        while let Some(item) = stream_ok.frames.next().await {
            received.push(item.expect("valid sse frame"));
        }
        assert_eq!(received, vec![r#"{"delta":"hi"}"#.to_owned()]);
    }

    #[tokio::test]
    async fn respects_custom_user_agent_and_stops_after_single_401_refresh() {
        let captured: CapturedHeaders = Arc::new(Mutex::new(Vec::new()));
        let state = captured.clone();

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |State(store): State<CapturedHeaders>, headers: AxumHeaderMap| async move {
                        let ua = headers
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        store.lock().await.push(("user-agent".to_owned(), ua));
                        Response::builder()
                            .status(AxumStatusCode::UNAUTHORIZED)
                            .body(Body::from(r#"{"message":"still invalid"}"#))
                            .expect("resp")
                    },
                ),
            )
            .with_state(state);

        let base_url = spawn_mock_server(app).await;
        let mut cfg = test_config(base_url);
        cfg.extra_headers
            .insert("User-Agent".to_owned(), "Custom-Agent/1.0".to_owned());

        let creds =
            Arc::new(MockCredentialProvider::api_key("tok-1").with_refresh("tok-2"));
        let client = MistralUpstreamClient::new(cfg, creds.clone()).expect("client");

        let err = client
            .chat_completions_json(&serde_json::json!({}), None)
            .await
            .expect_err("persistent 401 should fail after single refresh");

        assert_eq!(creds.unauthorized_calls.load(Ordering::SeqCst), 1);
        match err {
            ProxyError::UpstreamAuth { status, message } => {
                assert_eq!(status, 401);
                assert_eq!(message, "still invalid");
            }
            other => panic!("expected UpstreamAuth, got {other:?}"),
        }

        let hdrs = captured.lock().await;
        assert_eq!(hdrs.len(), 2);
        assert_eq!(hdrs[0].1, "Custom-Agent/1.0");
        assert_eq!(hdrs[1].1, "Custom-Agent/1.0");
    }
}
