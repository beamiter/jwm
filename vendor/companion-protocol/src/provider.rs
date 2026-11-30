//! Public configuration metadata for an admitted host. Providers, credentials
//! and all request construction remain in the coordinator.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Fast,
    #[default]
    Work,
    Deep,
}

impl ModelRole {
    pub const ALL: [Self; 3] = [Self::Fast, Self::Work, Self::Deep];
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum CloudMode {
    Local,
    OnDemand,
    Limited,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    Environment,
    SecretService,
    File,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CredentialStatus {
    #[default]
    Unchecked,
    Available,
    Missing,
    Unsafe,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelView {
    pub role: ModelRole,
    pub model: String,
    pub input_micro_usd_per_mtok: u64,
    pub output_micro_usd_per_mtok: u64,
    pub price_version: String,
    pub max_output_tokens: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderView {
    pub mode: CloudMode,
    pub maximum_mode: CloudMode,
    pub credential_source: Option<CredentialSource>,
    pub credential_status: CredentialStatus,
    pub models: Vec<ModelView>,
    pub remaining_today_micro_usd: u64,
    pub remaining_month_micro_usd: Option<u64>,
    pub unknown_billing: u32,
    pub connection_test_limit_micro_usd: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConnectionTestView {
    pub role: ModelRole,
    pub phase: ConnectionPhase,
    pub status: String,
    pub estimated_micro_usd: Option<u64>,
    pub usage_reported: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPhase {
    Checking,
    Finished,
}
