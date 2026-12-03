//! Mistral billing reads (`/v1/billing/subscription` and `/v1/billing/budget`).
//!
//! Vibe shows the plan name from `subscription` and the monthly Vibe Code allowance from
//! `budget`; both are optional reads, so an unavailable endpoint is not an error.

use serde::{Deserialize, Serialize};

use crate::auth::ResolvedCredential;
use crate::error::ProxyError;

/// One billing budget (`vibe_budget` or `api_budget`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BudgetDetail {
    /// Percentage of the allowance already spent.
    #[serde(default)]
    pub usage_percentage: f64,
    /// Allowance in `currency` units (USD).
    #[serde(default)]
    pub initial_budget: f64,
    #[serde(default)]
    pub currency: Option<String>,
    /// ISO-8601 timestamp of the next reset.
    #[serde(default)]
    pub reset_at: Option<String>,
    /// Whether past-allowance usage is billed instead of paused.
    #[serde(default)]
    pub payg_enabled: Option<bool>,
}

impl BudgetDetail {
    /// Allowance already spent, in `currency` units.
    pub fn used(&self) -> f64 {
        self.initial_budget * self.usage_percentage / 100.0
    }

    /// Remaining share of the allowance, clamped to `0.0..=1.0`.
    pub fn remaining_fraction(&self) -> f64 {
        (1.0 - self.usage_percentage / 100.0).clamp(0.0, 1.0)
    }
}

/// `GET /v1/billing/subscription` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Subscription {
    #[serde(default)]
    pub plan_name: Option<String>,
    #[serde(default)]
    pub vibe_payg_enabled: Option<bool>,
    #[serde(default)]
    pub payg_enabled: Option<bool>,
}

/// `GET /v1/billing/budget` payload; newer API versions split the plan allowance from API spend.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Budget {
    #[serde(default)]
    pub vibe_budget: Option<BudgetDetail>,
    #[serde(default)]
    pub api_budget: Option<BudgetDetail>,
}

/// Both optional billing reads for one credential.
#[derive(Debug, Clone, Default)]
pub struct BillingRead {
    pub subscription: Option<Subscription>,
    pub budget: Option<Budget>,
}

async fn get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    cred: &ResolvedCredential,
    user_agent: &str,
) -> Result<Option<T>, ProxyError> {
    let mut req = client
        .get(url)
        .bearer_auth(&cred.bearer_token)
        .header(reqwest::header::USER_AGENT, user_agent);
    for (name, value) in &cred.extra_headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let resp = req
        .send()
        .await
        .map_err(|err| ProxyError::UpstreamTransport(format!("Failed to call `{url}`: {err}")))?;
    if !resp.status().is_success() {
        // 403 without the usage permission and 404 on platforms without billing are expected.
        tracing::debug!(url, status = %resp.status(), "billing read unavailable");
        return Ok(None);
    }
    resp.json::<T>()
        .await
        .map(Some)
        .map_err(|err| ProxyError::UpstreamTransport(format!("Invalid billing response: {err}")))
}

/// Fetch the plan and both budgets for `api_base` (for example `https://api.mistral.ai/v1`).
pub async fn fetch_billing(
    client: &reqwest::Client,
    api_base: &str,
    cred: &ResolvedCredential,
    user_agent: &str,
) -> Result<BillingRead, ProxyError> {
    let base = api_base.trim_end_matches('/');
    let subscription = get_json::<Subscription>(
        client,
        &format!("{base}/billing/subscription"),
        cred,
        user_agent,
    )
    .await?;
    let budget =
        get_json::<Budget>(client, &format!("{base}/billing/budget"), cred, user_agent).await?;
    Ok(BillingRead {
        subscription,
        budget,
    })
}

/// Response of `/api/admin/usage` and `/v1/usage`.
///
/// Also carries the normalized quota shape used by CLIProxyAPI's declarative
/// `quota_probe`, so a probe pointed at `/v1/usage` needs no field mapping.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageResponse {
    pub available: bool,
    pub error: Option<String>,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
    /// Vibe plan label (`Student`, `Pro`, `Team`, `PAYG API`, ...).
    pub plan: Option<String>,
    /// Raw billing plan name (`EDU`, `INDIVIDUAL`, `TEAM`, ...).
    pub plan_name: Option<String>,
    pub payg_enabled: Option<bool>,
    pub vibe_payg_enabled: Option<bool>,
    pub vibe_budget: Option<BudgetDetail>,
    pub api_budget: Option<BudgetDetail>,
    pub fetched_at_unix: u64,
    pub subscription: Option<serde_json::Value>,
    pub summary: Vec<serde_json::Value>,
    pub groups: Vec<serde_json::Value>,
}

impl UsageResponse {
    /// Build a response for one account; `plan` is the account's `/whoami` label.
    pub fn from_read(
        account_id: &str,
        account_label: &str,
        plan: Option<String>,
        read: BillingRead,
    ) -> Self {
        let plan_name = read
            .subscription
            .as_ref()
            .and_then(|s| s.plan_name.clone())
            .or_else(|| plan.clone());
        let mut summary = Vec::new();
        let mut groups = Vec::new();
        for (label, detail) in [
            (
                "Vibe allowance",
                read.budget.as_ref().and_then(|b| b.vibe_budget.as_ref()),
            ),
            (
                "API usage",
                read.budget.as_ref().and_then(|b| b.api_budget.as_ref()),
            ),
        ] {
            let Some(detail) = detail else { continue };
            let currency = detail.currency.clone().unwrap_or_else(|| "USD".to_owned());
            groups.push(serde_json::json!({
                "displayName": label,
                "buckets": [{
                    "window": "month",
                    "remainingFraction": detail.remaining_fraction(),
                    "resetTime": detail.reset_at,
                    "description": format!(
                        "{:.2} of {:.2} {currency} used ({:.1}%)",
                        detail.used(),
                        detail.initial_budget,
                        detail.usage_percentage
                    ),
                }],
            }));
            summary.push(serde_json::json!({
                "key": format!("{}_used_percent", label.to_ascii_lowercase().replace(' ', "_")),
                "label": format!("{label} used"),
                "value": detail.usage_percentage,
                "unit": "%",
                "format": "number",
            }));
            summary.push(serde_json::json!({
                "key": format!("{}_remaining", label.to_ascii_lowercase().replace(' ', "_")),
                "label": format!("{label} remaining"),
                "value": detail.initial_budget - detail.used(),
                "format": "currency",
                "currency": currency,
            }));
        }
        let subscription = plan
            .clone()
            .or_else(|| plan_name.clone())
            .map(|plan| serde_json::json!({ "plan": plan, "tierName": plan_name }));
        Self {
            available: true,
            error: None,
            account_id: Some(account_id.to_owned()),
            account_label: Some(account_label.to_owned()),
            plan,
            plan_name,
            payg_enabled: read.subscription.as_ref().and_then(|s| s.payg_enabled),
            vibe_payg_enabled: read.subscription.as_ref().and_then(|s| s.vibe_payg_enabled),
            vibe_budget: read.budget.as_ref().and_then(|b| b.vibe_budget.clone()),
            api_budget: read.budget.as_ref().and_then(|b| b.api_budget.clone()),
            fetched_at_unix: chrono::Utc::now().timestamp().max(0) as u64,
            subscription,
            summary,
            groups,
        }
    }

    /// A response for a failed or unavailable read.
    pub fn unavailable(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            fetched_at_unix: chrono::Utc::now().timestamp().max(0) as u64,
            ..Self::default()
        }
    }
}
