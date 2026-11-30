//! Multi-account / multi-API-key pool, per-account proxy utilities, and persistent account store.

pub mod pool;
pub mod proxy;
pub mod store;

pub use pool::{
    format_whoami_plan, is_permanent_key_failure, AccountMetrics, AccountPool, AccountSummary,
    AccountTestResult, NewAccountInput, PoolStats, SelectedAccount, UpdateAccountInput,
};
pub use proxy::{mask_api_key, redact_proxy_url, validate_proxy_url};
pub use store::{
    generate_account_id, load_store, save_store_atomic, AccountAuth, AccountRecord,
    AccountStoreFile, RoutingStrategy,
};
