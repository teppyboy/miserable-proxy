//! Typed error hierarchy and OpenAI-compatible HTTP error serialization.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;

/// Unified library error type for `miserable-proxy`.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    /// No valid Mistral credential could be resolved.
    #[error("authentication required: {0}")]
    AuthRequired(String),

    /// Authentication flow or credential validation failed.
    #[error("authentication failed: {0}")]
    AuthFailed(String),

    /// Upstream Mistral rejected credentials (HTTP 401/403).
    #[error("upstream authentication rejected ({status}): {message}")]
    UpstreamAuth { status: u16, message: String },

    /// Invalid client request payload or parameters.
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// Requested model was not found.
    #[error("model not found: {0}")]
    ModelNotFound(String),

    /// Requested resource (account, session, etc.) was not found.
    #[error("not found: {0}")]
    NotFound(String),

    /// Too many concurrent requests or local rate limit exceeded.
    #[error("too many requests: {0}")]
    TooManyRequests(String),

    /// Upstream returned an HTTP error status.
    #[error("upstream error ({status}): {message}")]
    UpstreamHttp {
        status: u16,
        message: String,
        error_type: Option<String>,
        code: Option<String>,
        correlation_id: Option<String>,
    },

    /// Transport, DNS, TLS, timeout, or stream interruption talking to upstream.
    #[error("upstream transport error: {0}")]
    UpstreamTransport(String),

    /// Upstream stream aborted or terminated before completion.
    #[error("incomplete upstream stream: {0}")]
    IncompleteStream(String),

    /// Configuration or local storage error.
    #[error("configuration error: {0}")]
    Config(String),

    /// Unexpected internal error.
    #[error("internal error: {0}")]
    Internal(String),
}

/// Standard OpenAI error envelope.
#[derive(Debug, Serialize)]
pub struct OpenAiErrorEnvelope {
    pub error: OpenAiErrorBody,
}

/// Inner OpenAI error object.
#[derive(Debug, Serialize)]
pub struct OpenAiErrorBody {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
    pub param: Option<String>,
    pub code: Option<String>,
}

impl ProxyError {
    /// Map this error to an HTTP status code and OpenAI error body.
    pub fn to_http_parts(&self) -> (StatusCode, OpenAiErrorEnvelope, Option<&str>) {
        match self {
            Self::AuthRequired(msg) | Self::AuthFailed(msg) => (
                StatusCode::UNAUTHORIZED,
                OpenAiErrorEnvelope {
                    error: OpenAiErrorBody {
                        message: msg.clone(),
                        error_type: "authentication_error".to_owned(),
                        param: None,
                        code: Some("authentication_required".to_owned()),
                    },
                },
                None,
            ),
            Self::UpstreamAuth { status, message } => {
                let code = StatusCode::from_u16(*status).unwrap_or(StatusCode::UNAUTHORIZED);
                (
                    code,
                    OpenAiErrorEnvelope {
                        error: OpenAiErrorBody {
                            message: message.clone(),
                            error_type: "authentication_error".to_owned(),
                            param: None,
                            code: Some("upstream_auth_error".to_owned()),
                        },
                    },
                    None,
                )
            }
            Self::InvalidRequest(msg) => (
                StatusCode::BAD_REQUEST,
                OpenAiErrorEnvelope {
                    error: OpenAiErrorBody {
                        message: msg.clone(),
                        error_type: "invalid_request_error".to_owned(),
                        param: None,
                        code: Some("invalid_request".to_owned()),
                    },
                },
                None,
            ),
            Self::ModelNotFound(model) => (
                StatusCode::NOT_FOUND,
                OpenAiErrorEnvelope {
                    error: OpenAiErrorBody {
                        message: format!("The model `{model}` does not exist"),
                        error_type: "invalid_request_error".to_owned(),
                        param: Some("model".to_owned()),
                        code: Some("model_not_found".to_owned()),
                    },
                },
                None,
            ),
            Self::NotFound(msg) => (
                StatusCode::NOT_FOUND,
                OpenAiErrorEnvelope {
                    error: OpenAiErrorBody {
                        message: msg.clone(),
                        error_type: "not_found_error".to_owned(),
                        param: None,
                        code: Some("not_found".to_owned()),
                    },
                },
                None,
            ),
            Self::TooManyRequests(msg) => (
                StatusCode::TOO_MANY_REQUESTS,
                OpenAiErrorEnvelope {
                    error: OpenAiErrorBody {
                        message: msg.clone(),
                        error_type: "rate_limit_error".to_owned(),
                        param: None,
                        code: Some("rate_limit_exceeded".to_owned()),
                    },
                },
                None,
            ),
            Self::UpstreamHttp {
                status,
                message,
                error_type,
                code,
                correlation_id,
            } => {
                let http_status =
                    StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY);
                let default_type = match http_status.as_u16() {
                    400 | 422 => "invalid_request_error",
                    401 | 403 => "authentication_error",
                    404 => "not_found_error",
                    429 => "rate_limit_error",
                    _ => "api_error",
                };
                (
                    http_status,
                    OpenAiErrorEnvelope {
                        error: OpenAiErrorBody {
                            message: message.clone(),
                            error_type: error_type
                                .clone()
                                .unwrap_or_else(|| default_type.to_owned()),
                            param: None,
                            code: code.clone(),
                        },
                    },
                    correlation_id.as_deref(),
                )
            }
            Self::UpstreamTransport(msg) | Self::IncompleteStream(msg) => (
                StatusCode::BAD_GATEWAY,
                OpenAiErrorEnvelope {
                    error: OpenAiErrorBody {
                        message: msg.clone(),
                        error_type: "api_error".to_owned(),
                        param: None,
                        code: Some("upstream_error".to_owned()),
                    },
                },
                None,
            ),
            Self::Config(msg) | Self::Internal(msg) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                OpenAiErrorEnvelope {
                    error: OpenAiErrorBody {
                        message: msg.clone(),
                        error_type: "server_error".to_owned(),
                        param: None,
                        code: Some("internal_error".to_owned()),
                    },
                },
                None,
            ),
        }
    }
}

impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        let (status, body, correlation_id) = self.to_http_parts();
        let mut resp = (status, Json(body)).into_response();
        if let Some(cid) = correlation_id {
            if let Ok(val) = axum::http::HeaderValue::from_str(cid) {
                resp.headers_mut().insert("mistral-correlation-id", val);
            }
        }
        resp
    }
}

/// Extract a human-readable error message, type, and code from a Mistral or OpenAI JSON error body.
pub fn parse_upstream_error_body(raw_body: &str) -> (String, Option<String>, Option<String>) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_body) else {
        let trimmed = raw_body.trim();
        let msg = if trimmed.is_empty() {
            "Upstream returned an empty error response".to_owned()
        } else {
            trimmed.chars().take(500).collect()
        };
        return (msg, None, None);
    };

    // OpenAI-shaped: { "error": { "message": ..., "type": ..., "code": ... } }
    if let Some(err) = val.get("error").and_then(|v| v.as_object()) {
        let msg = err
            .get("message")
            .map(value_to_message)
            .unwrap_or_else(|| raw_body.to_owned());
        let etype = err
            .get("type")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let code = err.get("code").map(scalar_to_string);
        return (msg, etype, code);
    }

    // Mistral-shaped: { "message": ... | { "detail": [...] }, "type": ..., "code": ... }
    if let Some(msg_val) = val.get("message") {
        let msg = value_to_message(msg_val);
        let etype = val
            .get("type")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let code = val.get("code").and_then(|v| {
            if v.is_null() {
                None
            } else {
                Some(scalar_to_string(v))
            }
        });
        return (msg, etype, code);
    }

    // FastAPI/Pydantic validation error: { "detail": [...] }
    if let Some(detail) = val.get("detail") {
        return (
            value_to_message(detail),
            Some("invalid_request_error".to_owned()),
            None,
        );
    }

    (raw_body.chars().take(500).collect(), None, None)
}

fn value_to_message(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn scalar_to_string(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_openai_shaped_error_body() {
        let raw = r#"{"error":{"message":"Invalid model","type":"invalid_request_error","code":"model_not_found"}}"#;
        let (msg, etype, code) = parse_upstream_error_body(raw);
        assert_eq!(msg, "Invalid model");
        assert_eq!(etype.as_deref(), Some("invalid_request_error"));
        assert_eq!(code.as_deref(), Some("model_not_found"));
    }

    #[test]
    fn parse_mistral_shaped_error_body() {
        let raw = r#"{"object":"error","message":"reasoning_effort none is not supported","type":"invalid_request_invalid_args","code":"3051"}"#;
        let (msg, etype, code) = parse_upstream_error_body(raw);
        assert_eq!(msg, "reasoning_effort none is not supported");
        assert_eq!(etype.as_deref(), Some("invalid_request_invalid_args"));
        assert_eq!(code.as_deref(), Some("3051"));
    }

    #[test]
    fn parse_fastapi_detail_error_body() {
        let raw = r#"{"detail":[{"type":"extra_forbidden","loc":["body","store"],"msg":"Extra inputs are not permitted"}]}"#;
        let (msg, etype, code) = parse_upstream_error_body(raw);
        assert!(msg.contains("extra_forbidden"));
        assert_eq!(etype.as_deref(), Some("invalid_request_error"));
        assert!(code.is_none());
    }

    #[test]
    fn parse_plain_text_and_empty_error_body() {
        let (msg, etype, code) = parse_upstream_error_body("502 Bad Gateway");
        assert_eq!(msg, "502 Bad Gateway");
        assert!(etype.is_none());
        assert!(code.is_none());

        let (empty_msg, _, _) = parse_upstream_error_body("   ");
        assert!(empty_msg.contains("empty error response"));
    }
}

