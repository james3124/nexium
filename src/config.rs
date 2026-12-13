use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::utils::{NxError, Result};

/// A bearer token mapped to an agent identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiTokenConfig {
    pub token: String,
    pub agent: String,
}

/// Engine configuration (TOML-compatible).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub user_agent: String,
    pub timeout_ms: u64,
    pub max_redirects: usize,
    pub max_response_bytes: usize,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub data_dir: PathBuf,
    pub storage_enabled: bool,
    /// Maximum total size of Web Storage (`localStorage` / `sessionStorage`)
    /// entries, measured per storage area as the sum of key and value sizes
    /// (see `storage_set_item`). Writes that would exceed the quota throw
    /// `QuotaExceededError` and leave storage unchanged. `0` disables
    /// enforcement (unlimited).
    pub storage_quota_bytes: usize,
    pub cookies_enabled: bool,
    pub cache_enabled: bool,
    pub cache_max_entries: usize,
    pub max_tabs: usize,
    /// Reject requests to localhost and private IP ranges (SSRF hardening).
    pub block_private_networks: bool,
    pub javascript_enabled: bool,
    pub javascript_max_runtime_ms: u64,
    /// JavaScript engine selection: `"boa"` (default) or `"v8"` (requires
    /// the `v8` Cargo feature; Phase 0/1 in `docs/V8_CDP_PLAN.md`).
    /// Unknown values fall back to Boa at the engine boundary, and
    /// selecting `"v8"` without the feature also falls back to Boa in
    /// this phase.
    pub javascript_engine: String,
    /// Per-isolate JavaScript heap limit in MiB for the V8 backend.
    /// `0` means the V8 default (no Nexium-imposed limit). Ignored by
    /// the Boa backend.
    pub javascript_heap_limit_mb: usize,
    /// HTTP proxy URL, e.g. `http://127.0.0.1:8080` (CONNECT tunneling).
    pub proxy: Option<String>,
    /// Path to a PAC (proxy auto-config) file. Its routing decisions take
    /// precedence over `proxy`; unsupported JavaScript falls through.
    pub pac_file: Option<PathBuf>,
    /// Hosts that connect directly even when `proxy` is set (`no_proxy`).
    ///
    /// Entries may be hostnames, `.suffix` / `*.wildcard` domains, exact IPs,
    /// CIDR ranges (IPv4 or IPv6), `host:port`, or `*` for everything. When
    /// empty the `NO_PROXY` / `no_proxy` environment variables are used.
    #[serde(default, deserialize_with = "deserialize_no_proxy")]
    pub no_proxy: Vec<String>,
    /// Address for the REST/WebSocket/MCP control server.
    pub api_bind: String,
    /// Bearer token required by the control server. `None` disables auth.
    /// Kept for backward compatibility; prefer `api_tokens`.
    pub api_token: Option<String>,
    /// Bearer tokens mapped to agent identities (`[{ token, agent }]`).
    pub api_tokens: Vec<ApiTokenConfig>,
    /// PEM certificate chain enabling native TLS termination for the control
    /// server (requires `api_tls_key`).
    pub api_tls_cert: Option<PathBuf>,
    /// PEM private key (PKCS#8, SEC1 or PKCS#1) for `api_tls_cert`.
    pub api_tls_key: Option<PathBuf>,
    /// Optional HTTPS bind address. When set with `api_tls_cert`/`api_tls_key`,
    /// the server listens on both `api_bind` (plain HTTP) and this address
    /// (TLS). When unset, TLS replaces HTTP on `api_bind`.
    pub api_tls_bind: Option<String>,
    /// Maximum concurrent isolated browser sessions.
    pub api_max_sessions: usize,
    /// Idle sessions older than this are removed when new sessions are created.
    pub api_session_idle_timeout_ms: u64,
    /// Sliding-window REST request budget per agent/session per minute; 0 disables.
    pub api_rate_limit_per_minute: u32,
    /// Sliding-window WebSocket command budget per agent/session per minute.
    pub api_ws_rate_limit_per_minute: u32,
    /// Number of API operations kept in the in-memory audit ring buffer.
    pub api_audit_capacity: usize,
    /// Persist API session metadata (owners, profile, viewport, defaults) to
    /// disk so sessions can be reloaded after a process restart. Explicit
    /// `session_save` calls always record metadata regardless of this flag;
    /// enabling it additionally auto-saves on create and auto-loads on
    /// startup. Defaults to `false` to preserve the historical in-memory
    /// behaviour.
    pub api_session_persistence_enabled: bool,
    /// Directory for persisted screenshot artifacts. When unset, artifacts are
    /// written under `<data_dir>/artifacts`.
    pub api_artifacts_dir: Option<PathBuf>,
    /// Maximum encoded size of a single persisted screenshot artifact. Larger
    /// payloads are rejected before writing. Defaults to 50 MiB.
    pub api_artifact_max_bytes: usize,
    /// Maximum number of persisted screenshot artifacts kept on disk. Oldest
    /// files are pruned when the limit is exceeded. `0` disables pruning.
    pub api_artifact_max_files: usize,
    /// Enable the layout-grounded vision API surface. When disabled, `/browser/vision/*`
    /// requests are rejected with `bad_request`.
    pub vision_enabled: bool,
    /// Per-channel pixel tolerance used when comparing two captures.
    pub vision_diff_threshold: u8,
    /// Minimum number of changed pixels for a region to be reported.
    pub vision_min_diff_pixels: u64,
    /// Maximum number of visual candidates returned by `find` when the caller
    /// does not supply `top_k`.
    pub vision_max_candidates: usize,
    /// Persist before/after captures for `vision_compare` by default.
    pub vision_save_artifacts: bool,
    /// Optional GitHub token for repository tools. `GITHUB_TOKEN` is used when unset.
    pub github_token: Option<String>,
    /// Largest file returned as text by repository reads. Larger files are reported as binary/metadata.
    pub repo_max_file_bytes: usize,
    /// Maximum number of entries in a repository tree or directory listing.
    pub repo_max_tree_entries: usize,
    /// Cache lifetime for GitHub API responses in seconds.
    pub repo_cache_ttl_secs: u64,
    /// Maximum cached GitHub API responses held in memory.
    pub repo_cache_max_entries: usize,
    /// Override for the GitHub REST base URL (used by local test servers).
    pub repo_api_base: Option<String>,
    /// Override for the raw file base URL (used by local test servers).
    pub repo_raw_base: Option<String>,
    /// Override for the GitHub web UI base URL (browser backend and tests).
    pub repo_web_base: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            user_agent: concat!(
                "Nexium/",
                env!("CARGO_PKG_VERSION"),
                " (independent Rust headless browser engine)"
            )
            .to_owned(),
            timeout_ms: 30_000,
            max_redirects: 10,
            max_response_bytes: 32 * 1024 * 1024,
            viewport_width: 1280,
            viewport_height: 720,
            data_dir: PathBuf::from("nexium-data"),
            storage_enabled: true,
            storage_quota_bytes: 5 * 1024 * 1024,
            cookies_enabled: true,
            cache_enabled: true,
            cache_max_entries: 128,
            max_tabs: 64,
            block_private_networks: false,
            javascript_enabled: true,
            javascript_max_runtime_ms: 2000,
            javascript_engine: "boa".to_owned(),
            javascript_heap_limit_mb: 0,
            proxy: None,
            pac_file: None,
            no_proxy: Vec::new(),
            api_bind: "127.0.0.1:9222".to_owned(),
            api_token: None,
            api_tokens: Vec::new(),
            api_tls_cert: None,
            api_tls_key: None,
            api_tls_bind: None,
            api_max_sessions: 16,
            api_session_idle_timeout_ms: 30 * 60 * 1000,
            api_rate_limit_per_minute: 600,
            api_ws_rate_limit_per_minute: 1200,
            api_audit_capacity: 256,
            api_session_persistence_enabled: false,
            api_artifacts_dir: None,
            api_artifact_max_bytes: 50 * 1024 * 1024,
            api_artifact_max_files: 200,
            vision_enabled: true,
            vision_diff_threshold: 8,
            vision_min_diff_pixels: 40,
            vision_max_candidates: 20,
            vision_save_artifacts: false,
            github_token: None,
            repo_max_file_bytes: 1024 * 1024,
            repo_max_tree_entries: 50_000,
            repo_cache_ttl_secs: 300,
            repo_cache_max_entries: 128,
            repo_api_base: None,
            repo_raw_base: None,
            repo_web_base: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| NxError::Config(format!("cannot read config {}: {e}", path.display())))?;
        toml::from_str(&text)
            .map_err(|e| NxError::Config(format!("invalid config {}: {e}", path.display())))
    }

    /// Load `path` when it exists, otherwise return defaults.
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.exists() {
            Self::load(path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }
}

/// Accept `no_proxy` as either a TOML array or a single (comma-separated)
/// string, mirroring the environment variable convention.
fn deserialize_no_proxy<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ListOrString {
        List(Vec<String>),
        One(String),
    }

    Ok(match ListOrString::deserialize(deserializer)? {
        ListOrString::List(values) => values,
        ListOrString::One(value) => vec![value],
    })
}
