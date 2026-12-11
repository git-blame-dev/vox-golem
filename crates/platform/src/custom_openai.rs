use futures_util::{FutureExt, StreamExt};
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{redirect, Client, StatusCode, Url};
use serde::{de, Deserialize, Deserializer};
use serde_json::Value;
use std::fmt::{Display, Formatter};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) mod envelope;
#[cfg(feature = "web-search")]
pub mod tools;
pub use envelope::{checked_request, MAX_REQUEST_BYTES};
#[cfg(test)]
mod envelope_tests;
#[cfg(test)]
mod loopback_tests;

const DEFAULT_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const DEFAULT_INSTRUCTIONS: &str = "You have no tools and must not claim to have used tools.";
const MAX_EVENT_BYTES: usize = 1024 * 1024;
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const AUTH_EXPIRY_MARGIN_MS: u64 = 60_000;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_CUSTOM_OPENAI_AUTH_BYTES: u64 = 65_536;
const MAX_SAFE_JSON_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CustomOpenAiModel {
    SolLow,
    AstraLow,
    SolMedium,
    AstraMedium,
    SolHigh,
    AstraHigh,
    SolXhigh,
    AstraXhigh,
    SolMax,
    AstraMax,
    LunaNone,
    Luna6Low,
    Luna6Medium,
    Luna6High,
    Luna6Xhigh,
    Luna6Max,
    LocalFast,
}

impl CustomOpenAiModel {
    pub fn model_id(self) -> &'static str {
        match self {
            Self::SolLow | Self::SolMedium | Self::SolHigh | Self::SolXhigh | Self::SolMax => {
                "gpt-6.2-sol"
            }
            Self::AstraLow
            | Self::AstraMedium
            | Self::AstraHigh
            | Self::AstraXhigh
            | Self::AstraMax => "gpt-6.3-astra",
            Self::LunaNone
            | Self::Luna6Low
            | Self::Luna6Medium
            | Self::Luna6High
            | Self::Luna6Xhigh
            | Self::Luna6Max => "gpt-6-luna",
            Self::LocalFast => "local-fast",
        }
    }

    pub fn reasoning_effort(self) -> &'static str {
        match self {
            Self::SolLow | Self::AstraLow | Self::Luna6Low => "low",
            Self::SolMedium | Self::AstraMedium | Self::Luna6Medium => "medium",
            Self::SolHigh | Self::AstraHigh | Self::Luna6High => "high",
            Self::SolXhigh | Self::AstraXhigh | Self::Luna6Xhigh => "xhigh",
            Self::SolMax | Self::AstraMax | Self::Luna6Max => "max",
            Self::LunaNone | Self::LocalFast => "none",
        }
    }

    pub fn from_wire_id(id: &str) -> Option<Self> {
        match id {
            "custom-sol-low" => Some(Self::SolLow),
            "custom-astra-low" => Some(Self::AstraLow),
            "custom-sol-medium" => Some(Self::SolMedium),
            "custom-astra-medium" => Some(Self::AstraMedium),
            "custom-sol-high" => Some(Self::SolHigh),
            "custom-astra-high" => Some(Self::AstraHigh),
            "custom-sol-xhigh" => Some(Self::SolXhigh),
            "custom-astra-xhigh" => Some(Self::AstraXhigh),
            "custom-sol-max" => Some(Self::SolMax),
            "custom-astra-max" => Some(Self::AstraMax),
            "custom-luna-none" | "custom-luna56-none" => Some(Self::LunaNone),
            "custom-luna6-low" | "custom-luna-low" => Some(Self::Luna6Low),
            "custom-luna6-medium" | "custom-luna56-medium" => Some(Self::Luna6Medium),
            "custom-luna6-high" | "custom-luna56-high" => Some(Self::Luna6High),
            "custom-luna6-xhigh" | "custom-luna56-xhigh" => Some(Self::Luna6Xhigh),
            "custom-luna6-max" | "custom-luna56-max" => Some(Self::Luna6Max),
            "local-fast" => Some(Self::LocalFast),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CustomOpenAiContentType {
    OutputText,
    Refusal,
}

impl CustomOpenAiContentType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OutputText => "output_text",
            Self::Refusal => "refusal",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CustomOpenAiRole {
    User,
    Assistant,
}

impl CustomOpenAiRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomOpenAiMessage {
    pub role: CustomOpenAiRole,
    pub content_type: CustomOpenAiContentType,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct CustomOpenAiConfig {
    pub endpoint: String,
    pub auth_path: PathBuf,
    pub model: CustomOpenAiModel,
    pub fast_mode: bool,
    pub connect_timeout: Duration,
    pub idle_timeout: Duration,
    pub total_timeout: Duration,
}

impl Default for CustomOpenAiConfig {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.to_string(),
            auth_path: PathBuf::new(),
            model: CustomOpenAiModel::SolHigh,
            fast_mode: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: Duration::from_secs(30),
            total_timeout: Duration::from_secs(180),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomOpenAiPrompt {
    pub session_id: String,
    pub prompt: String,
    pub history: Vec<CustomOpenAiMessage>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomOpenAiUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomOpenAiTimings {
    pub headers_at: Duration,
    /// First HTTP dispatch to its response headers, excluding pre-dispatch preparation.
    pub dispatch_to_headers: Duration,
    pub first_text_at: Option<Duration>,
    pub completed_at: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomOpenAiResponse {
    pub text: String,
    pub content_type: CustomOpenAiContentType,
    pub model: Option<String>,
    pub service_tier: Option<String>,
    pub usage: Option<CustomOpenAiUsage>,
    pub timings: CustomOpenAiTimings,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CustomOpenAiAuthRevision {
    len: u64,
    modified_ns: u128,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomOpenAiAuthObservation {
    pub revision: Option<CustomOpenAiAuthRevision>,
    pub status: Result<(), CustomOpenAiError>,
}

/// Inspect admission using the bounded credential reader and request parser.
/// Expired managed access remains admissible when it can refresh at dispatch;
/// expired access-only credentials remain unavailable.
/// No HTTP client is constructed and no credentials or observations are retained.
pub fn observe_custom_openai_auth(path: &Path) -> CustomOpenAiAuthObservation {
    match read_credential_file(path) {
        Ok((contents, revision)) => CustomOpenAiAuthObservation {
            revision: Some(revision),
            status: match parse_request_credential(&contents, revision) {
                Err(CustomOpenAiError::AuthExpired)
                    if crate::chatgpt_auth::renewable_contents(&contents) =>
                {
                    Ok(())
                }
                result => result.map(|_| ()),
            },
        },
        Err(error) => CustomOpenAiAuthObservation {
            revision: None,
            status: Err(error),
        },
    }
}

/// A fresh path revision for fencing observations against external replacement.
pub fn custom_openai_auth_revision(path: &Path) -> Option<CustomOpenAiAuthRevision> {
    path_auth_revision(path)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CustomOpenAiError {
    InvalidConfig,
    InvalidPrompt,
    AuthUnavailable,
    AuthExpired,
    Unauthorized,
    Forbidden,
    RateLimited,
    Http(u16),
    Transport,
    Timeout,
    UnexpectedContentType,
    MalformedStream,
    MixedContent,
    EmptyResponse,
    Incomplete,
    Failed,
    TooLarge,
}

impl Display for CustomOpenAiError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidConfig => "custom provider configuration is invalid",
            Self::InvalidPrompt => "custom provider prompt is invalid",
            Self::AuthUnavailable => "Custom provider access is unavailable",
            Self::AuthExpired => "Custom provider access has expired",
            Self::Unauthorized => "Custom provider access was rejected",
            Self::Forbidden => "the selected model is unavailable",
            Self::RateLimited => "the custom provider rate limit was reached",
            Self::Http(status) => {
                return write!(formatter, "custom provider returned HTTP {status}")
            }
            Self::Transport => "custom provider transport failed",
            Self::Timeout => "custom provider request timed out",
            Self::UnexpectedContentType => "custom provider returned an unexpected content type",
            Self::MalformedStream => "custom provider returned a malformed stream",
            Self::MixedContent => "custom provider mixed incompatible output types",
            Self::EmptyResponse => "custom provider completed without visible text",
            Self::Incomplete => "custom provider response was incomplete",
            Self::Failed => "custom provider response failed",
            Self::TooLarge => "custom provider request or response exceeded safety limits",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for CustomOpenAiError {}

const PREWARM_COOLDOWN: Duration = Duration::from_secs(120);
const PREWARM_TIMEOUT: Duration = Duration::from_secs(4);

/// One active transport owner. Callers must continuously drive its Tokio runtime.
#[derive(Default)]
pub struct CustomOpenAiClientPool {
    active: std::sync::Mutex<Option<CustomOpenAiClient>>,
}

impl CustomOpenAiClientPool {
    pub fn client_for(
        &self,
        config: CustomOpenAiConfig,
    ) -> Result<CustomOpenAiClient, CustomOpenAiError> {
        let config = CustomOpenAiClient::validated_config(config)?;
        let mut active = self
            .active
            .lock()
            .map_err(|_| CustomOpenAiError::Transport)?;
        if let Some(owner) = active.as_ref() {
            if owner.config.endpoint == config.endpoint
                && owner.config.connect_timeout == config.connect_timeout
            {
                return owner.with_reused_transport(config);
            }
        }
        let client = CustomOpenAiClient::new(config)?;
        *active = Some(client.with_reused_transport(client.config.clone())?);
        Ok(client)
    }
}

#[derive(Default)]
struct TransportActivity {
    recent: Option<Instant>,
    active_attempt: Option<u64>,
    next_attempt: u64,
    probe_started: Option<Instant>,
    probe_finished: Option<(Instant, &'static str)>,
    last_skip: Option<&'static str>,
}

/// Last transport probe on this pool as observed during the first dispatch callback.
/// Ages describe the HEAD probe. Socket reuse requires a separate observation.
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrewarmSnapshot {
    prewarm_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    prewarm_skip: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prewarm_started_ago_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prewarm_finished_ago_ms: Option<u64>,
}

struct PrewarmAttempt {
    activity: std::sync::Arc<std::sync::Mutex<TransportActivity>>,
    id: u64,
    result: Option<Result<(), CustomOpenAiError>>,
}

impl Drop for PrewarmAttempt {
    fn drop(&mut self) {
        if let Ok(mut activity) = self.activity.lock() {
            if activity.active_attempt == Some(self.id) {
                let finished = Instant::now();
                let status = match &self.result {
                    Some(Ok(())) => {
                        activity.recent = Some(finished);
                        "response_received"
                    }
                    Some(Err(CustomOpenAiError::Timeout)) => "timed_out",
                    Some(Err(_)) => "failed",
                    None => "cancelled",
                };
                activity.probe_finished = Some((finished, status));
                activity.active_attempt = None;
            }
        }
    }
}

pub struct CustomOpenAiClient {
    config: CustomOpenAiConfig,
    client: Client,
    activity: std::sync::Arc<std::sync::Mutex<TransportActivity>>,
}

impl CustomOpenAiClient {
    pub fn new(config: CustomOpenAiConfig) -> Result<Self, CustomOpenAiError> {
        let config = Self::validated_config(config)?;
        let client = Self::transport(&config)?;
        Ok(Self {
            config,
            client,
            activity: Default::default(),
        })
    }

    /// Reuse this owner's pool with fresh request configuration and credentials.
    /// The owner must keep the pool on the same continuously driven Tokio runtime.
    pub fn with_reused_transport(
        &self,
        config: CustomOpenAiConfig,
    ) -> Result<Self, CustomOpenAiError> {
        let config = Self::validated_config(config)?;
        if config.endpoint != self.config.endpoint
            || config.connect_timeout != self.config.connect_timeout
        {
            return Err(CustomOpenAiError::InvalidConfig);
        }
        Ok(Self {
            config,
            client: self.client.clone(),
            activity: self.activity.clone(),
        })
    }

    pub fn config(&self) -> &CustomOpenAiConfig {
        &self.config
    }

    pub(crate) fn record_transport_active(&self) {
        if let Ok(mut guard) = self.activity.lock() {
            guard.recent = Some(Instant::now());
        }
    }

    /// A contended observation stays missing so diagnostics never queue the foreground send.
    pub fn prewarm_snapshot(&self) -> Option<PrewarmSnapshot> {
        let activity = self.activity.try_lock().ok()?;
        let now = Instant::now();
        let age_ms = |instant| {
            now.duration_since(instant)
                .as_millis()
                .min(u64::MAX as u128) as u64
        };
        Some(PrewarmSnapshot {
            prewarm_state: if activity.active_attempt.is_some() {
                "in_flight"
            } else {
                activity
                    .probe_finished
                    .map_or("unobserved", |(_, status)| status)
            },
            prewarm_skip: activity.last_skip,
            prewarm_started_ago_ms: activity.probe_started.map(age_ms),
            prewarm_finished_ago_ms: activity.probe_finished.map(|(at, _)| age_ms(at)),
        })
    }

    pub async fn prewarm(&self) -> Result<(), CustomOpenAiError> {
        if self.config.model == CustomOpenAiModel::LocalFast {
            return Ok(());
        }
        let timeout = self.config.connect_timeout.min(PREWARM_TIMEOUT);
        let deadline = tokio::time::Instant::now() + timeout;
        let attempt = {
            let mut guard = self
                .activity
                .lock()
                .map_err(|_| CustomOpenAiError::Transport)?;
            let now = Instant::now();
            guard.last_skip = if guard.active_attempt.is_some() {
                Some("in_flight")
            } else if guard
                .recent
                .is_some_and(|instant| now.duration_since(instant) < PREWARM_COOLDOWN)
            {
                Some("recent_activity")
            } else {
                None
            };
            if guard.last_skip.is_some() {
                None
            } else {
                guard.probe_started = Some(now);
                guard.probe_finished = None;
                guard.next_attempt = guard.next_attempt.wrapping_add(1);
                let id = guard.next_attempt;
                guard.active_attempt = Some(id);
                Some(PrewarmAttempt {
                    activity: self.activity.clone(),
                    id,
                    result: None,
                })
            }
        };
        let auth_check = async {
            tokio::time::timeout_at(
                deadline,
                crate::chatgpt_auth::ensure_fresh(&self.config.auth_path),
            )
            .await
            .map_err(|_| CustomOpenAiError::Timeout)??;
            let credential = load_request_credential(&self.config.auth_path)?;
            credential.validate_endpoint(&self.config.endpoint)?;
            Ok::<(), CustomOpenAiError>(())
        };
        let Some(attempt) = attempt else {
            return auth_check.await;
        };
        let transport_warm = async {
            let mut attempt = attempt;
            let result = tokio::time::timeout_at(deadline, async {
                #[cfg(feature = "app-benchmark")]
                crate::app_benchmark::validate_generation(&self.config)?;
                let response = self
                    .client
                    .head(&self.config.endpoint)
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(map_transport_error)?;
                response.bytes().await.map_err(map_transport_error)?;
                Ok(())
            })
            .await
            .unwrap_or(Err(CustomOpenAiError::Timeout));
            attempt.result = Some(result.clone());
            result
        };
        let (auth_result, transport_result) = tokio::join!(auth_check, transport_warm);
        auth_result?;
        transport_result
    }

    fn validated_config(
        config: CustomOpenAiConfig,
    ) -> Result<CustomOpenAiConfig, CustomOpenAiError> {
        #[cfg(feature = "app-benchmark")]
        crate::app_benchmark::validate_generation(&config)?;
        let endpoint = config.endpoint.trim().to_string();
        if !valid_endpoint(&endpoint)
            || config.connect_timeout.is_zero()
            || config.idle_timeout.is_zero()
            || config.total_timeout.is_zero()
        {
            return Err(CustomOpenAiError::InvalidConfig);
        }
        let endpoint = Url::parse(&endpoint)
            .map_err(|_| CustomOpenAiError::InvalidConfig)?
            .to_string();
        Ok(CustomOpenAiConfig { endpoint, ..config })
    }

    pub(crate) fn transport(config: &CustomOpenAiConfig) -> Result<Client, CustomOpenAiError> {
        let endpoint =
            Url::parse(&config.endpoint).map_err(|_| CustomOpenAiError::InvalidConfig)?;
        #[allow(unused_mut)]
        let mut client_builder = if endpoint.scheme() == "http" {
            // validated_config admits HTTP only for numeric loopback endpoints.
            crate::owned_loopback::client_builder()
        } else {
            Client::builder()
        };
        #[cfg(all(feature = "custom-openai-webpki", not(feature = "custom-openai")))]
        {
            let root_store = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let tls_config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(|_| CustomOpenAiError::Transport)?
            .with_root_certificates(root_store)
            .with_no_client_auth();
            client_builder = client_builder.use_preconfigured_tls(tls_config);
        }
        #[cfg(not(all(feature = "custom-openai-webpki", not(feature = "custom-openai"))))]
        {
            client_builder = client_builder.use_rustls_tls();
        }
        #[cfg(feature = "app-benchmark")]
        {
            client_builder = client_builder.retry(reqwest::retry::never());
        }
        client_builder
            .redirect(redirect::Policy::none())
            .connect_timeout(config.connect_timeout)
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Some(Duration::from_secs(300)))
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .build()
            .map_err(|_| CustomOpenAiError::Transport)
    }

    pub async fn respond<F>(
        &self,
        prompt: &CustomOpenAiPrompt,
        on_delta: F,
    ) -> Result<CustomOpenAiResponse, CustomOpenAiError>
    where
        F: FnMut(&str),
    {
        self.respond_with_instructions(prompt, None, on_delta).await
    }

    pub fn check_auth(&self) -> Result<(), CustomOpenAiError> {
        if self.config.model == CustomOpenAiModel::LocalFast {
            return Ok(());
        }
        self.observe_auth().status
    }

    pub fn auth_revision(&self) -> Option<CustomOpenAiAuthRevision> {
        if self.config.model == CustomOpenAiModel::LocalFast {
            return Some(CustomOpenAiAuthRevision::default());
        }
        custom_openai_auth_revision(&self.config.auth_path)
    }

    pub fn observe_auth(&self) -> CustomOpenAiAuthObservation {
        if self.config.model == CustomOpenAiModel::LocalFast {
            return CustomOpenAiAuthObservation {
                revision: Some(CustomOpenAiAuthRevision::default()),
                status: Ok(()),
            };
        }
        observe_custom_openai_auth(&self.config.auth_path)
    }

    pub async fn respond_with_instructions<F>(
        &self,
        prompt: &CustomOpenAiPrompt,
        instructions: Option<&str>,
        on_delta: F,
    ) -> Result<CustomOpenAiResponse, CustomOpenAiError>
    where
        F: FnMut(&str),
    {
        self.respond_with_auth_revision(prompt, instructions, on_delta, |_| {})
            .await
    }

    pub async fn respond_with_auth_revision<F, R>(
        &self,
        prompt: &CustomOpenAiPrompt,
        instructions: Option<&str>,
        on_delta: F,
        on_auth_revision: R,
    ) -> Result<CustomOpenAiResponse, CustomOpenAiError>
    where
        F: FnMut(&str),
        R: FnOnce(CustomOpenAiAuthRevision),
    {
        self.respond_with_auth_revision_and_dispatch(
            prompt,
            instructions,
            on_delta,
            on_auth_revision,
            |_| {},
        )
        .await
    }

    /// Observe dispatch after body preparation, without changing legacy timing origins.
    pub async fn respond_with_auth_revision_and_dispatch<F, R, D>(
        &self,
        prompt: &CustomOpenAiPrompt,
        instructions: Option<&str>,
        mut on_delta: F,
        on_auth_revision: R,
        on_dispatch: D,
    ) -> Result<CustomOpenAiResponse, CustomOpenAiError>
    where
        F: FnMut(&str),
        R: FnOnce(CustomOpenAiAuthRevision),
        D: FnOnce(Instant),
    {
        if prompt.session_id.len() > MAX_REQUEST_BYTES || prompt.prompt.len() > MAX_REQUEST_BYTES {
            return Err(CustomOpenAiError::TooLarge);
        }
        if prompt.session_id.trim().is_empty() || prompt.prompt.trim().is_empty() {
            return Err(CustomOpenAiError::InvalidPrompt);
        }
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + self.config.total_timeout;
        let request = checked_request(&self.config, prompt, instructions)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(CustomOpenAiError::Timeout);
        }
        let credential = if self.config.model == CustomOpenAiModel::LocalFast {
            None
        } else {
            tokio::time::timeout_at(
                deadline,
                crate::chatgpt_auth::ensure_fresh(&self.config.auth_path),
            )
            .await
            .map_err(|_| CustomOpenAiError::Timeout)??;
            let credential = load_request_credential(&self.config.auth_path)?;
            credential.validate_endpoint(&self.config.endpoint)?;
            Some(credential)
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(CustomOpenAiError::Timeout);
        }
        let mut request_builder = self
            .client
            .post(&self.config.endpoint)
            .header(ACCEPT, "text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .header("Originator", "opencode")
            .header("session-id", &prompt.session_id)
            .timeout(remaining);
        if let Some(credential) = credential {
            on_auth_revision(credential.revision);
            request_builder = request_builder.header(AUTHORIZATION, credential.authorization);
            if let Some(account_id) = credential.account_id {
                request_builder = request_builder.header("ChatGPT-Account-Id", account_id);
            }
        }
        let request_builder = request_builder.body(request);
        let dispatched = Instant::now();
        on_dispatch(dispatched);
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(CustomOpenAiError::Timeout);
        }
        #[cfg(feature = "app-benchmark")]
        crate::app_benchmark::before_generation(&self.config)?;
        let response = request_builder
            .timeout(remaining)
            .send()
            .await
            .map_err(map_transport_error)?;
        let headers = Instant::now();
        self.record_transport_active();
        if !response.status().is_success() {
            return Err(map_http_status(response.status()));
        }
        if !supported_stream_content_type(response.headers().get(CONTENT_TYPE)) {
            return Err(CustomOpenAiError::UnexpectedContentType);
        }

        let mut stream = response.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut stream_bytes = 0_usize;
        let mut accumulator = OutputAccumulator::default();
        let mut first_text_at = None;

        let (returned_model, service_tier, usage, completed_at) = 'response: loop {
            if started.elapsed() > self.config.total_timeout {
                return Err(CustomOpenAiError::Timeout);
            }
            let next = tokio::time::timeout(self.config.idle_timeout, stream.next())
                .await
                .map_err(|_| CustomOpenAiError::Timeout)?;
            let Some(chunk) = next else {
                return Err(CustomOpenAiError::Incomplete);
            };
            let chunk = chunk.map_err(map_transport_error)?;
            stream_bytes = stream_bytes
                .checked_add(chunk.len())
                .ok_or(CustomOpenAiError::TooLarge)?;
            if stream_bytes > MAX_STREAM_BYTES {
                return Err(CustomOpenAiError::TooLarge);
            }
            decoder.push(&chunk);
            while let Some(data) = decoder.next_data()? {
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let event: WireEvent =
                    serde_json::from_str(&data).map_err(|_| CustomOpenAiError::MalformedStream)?;
                if let Some((delta, kind)) = text_delta(&event.kind, event.delta.as_deref())? {
                    accumulator.push(delta, kind)?;
                    if !delta.is_empty() {
                        record_first_visible_text(&mut first_text_at, started, delta);
                        on_delta(delta);
                    }
                }
                match event.kind.as_str() {
                    "response.completed" | "response.done" => {
                        let metadata = event.response.ok_or(CustomOpenAiError::MalformedStream)?;
                        metadata.validate()?;
                        let terminal = accumulator
                            .reconcile(metadata.output.as_deref().unwrap_or_default())?;
                        let suffix = terminal_suffix(&accumulator.text, &terminal.text);
                        if !suffix.is_empty() {
                            record_first_visible_text(&mut first_text_at, started, suffix);
                            on_delta(suffix);
                        }
                        accumulator = terminal;
                        break 'response (
                            metadata.model,
                            metadata.service_tier,
                            metadata.usage.map(Into::into),
                            started.elapsed(),
                        );
                    }
                    "response.failed" | "error" => return Err(CustomOpenAiError::Failed),
                    "response.incomplete" => return Err(CustomOpenAiError::Incomplete),
                    _ => {}
                }
            }
        };

        drain_completed_response(&mut stream, true).await;
        self.record_transport_active();

        let (text, content_type) = accumulator.finish()?;
        Ok(CustomOpenAiResponse {
            text,
            content_type,
            model: returned_model,
            service_tier,
            usage,
            timings: CustomOpenAiTimings {
                headers_at: headers.duration_since(started),
                dispatch_to_headers: headers.duration_since(dispatched),
                first_text_at,
                completed_at,
            },
        })
    }
}

// Bound opportunistic connection reuse by one deadline and byte budget. Final tool
// answers only consume ready data: yielding for cleanup could lose validated success
// to the enclosing round/search deadline. Intermediate rounds may wait for pool reuse.
async fn drain_completed_response<S, B, E>(stream: &mut S, wait_for_tail: bool)
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_millis(5);
    let mut remaining = 16 * 1024_usize;
    while remaining > 0 && tokio::time::Instant::now() < deadline {
        let next = if wait_for_tail {
            tokio::time::timeout_at(deadline, stream.next()).await.ok()
        } else {
            stream.next().now_or_never()
        };
        match next {
            Some(Some(Ok(chunk))) => remaining = remaining.saturating_sub(chunk.as_ref().len()),
            _ => break,
        }
    }
}

fn record_first_visible_text(first_text_at: &mut Option<Duration>, started: Instant, delta: &str) {
    if first_text_at.is_none() && delta.chars().any(|character| !character.is_whitespace()) {
        *first_text_at = Some(started.elapsed());
    }
}

fn text_delta<'a>(
    kind: &str,
    delta: Option<&'a str>,
) -> Result<Option<(&'a str, CustomOpenAiContentType)>, CustomOpenAiError> {
    let content_type = match kind {
        "response.output_text.delta" => CustomOpenAiContentType::OutputText,
        "response.refusal.delta" => CustomOpenAiContentType::Refusal,
        _ => return Ok(None),
    };
    Ok(Some((
        delta.ok_or(CustomOpenAiError::MalformedStream)?,
        content_type,
    )))
}

fn terminal_suffix<'a>(streamed: &str, terminal: &'a str) -> &'a str {
    terminal.strip_prefix(streamed).unwrap_or_else(|| {
        if streamed.trim().is_empty() {
            terminal
        } else {
            ""
        }
    })
}

pub(crate) fn valid_endpoint(endpoint: &str) -> bool {
    let Ok(url) = Url::parse(endpoint.trim()) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => {
            matches!(
                (url.host_str(), url.path()),
                (Some("chatgpt.com"), "/backend-api/codex/responses")
                    | (Some("api.openai.com"), "/v1/responses")
            ) && url.port_or_known_default() == Some(443)
                && url.query().is_none()
                && url.fragment().is_none()
        }
        "http" => url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
        }),
        _ => false,
    }
}

#[cfg(any(test, feature = "web-search"))]
fn build_request(
    config: &CustomOpenAiConfig,
    prompt: &CustomOpenAiPrompt,
    instructions: Option<&str>,
) -> Value {
    envelope::initial_value(config, prompt, instructions)
}

#[derive(Deserialize)]
struct AuthFile {
    openai: OAuthCredential,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OAuthCredential {
    access: String,
    account_id: Option<String>,
    #[serde(deserialize_with = "deserialize_expiry")]
    expires: u64,
}

fn deserialize_expiry<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    struct ExpiryVisitor;
    impl de::Visitor<'_> for ExpiryVisitor {
        type Value = u64;

        fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a non-negative safe integer")
        }
        fn visit_u64<E: de::Error>(self, value: u64) -> Result<u64, E> {
            if value <= MAX_SAFE_JSON_INTEGER {
                Ok(value)
            } else {
                Err(E::custom("expiry exceeds the safe integer range"))
            }
        }
        fn visit_i64<E: de::Error>(self, value: i64) -> Result<u64, E> {
            let value = u64::try_from(value).map_err(|_| E::custom("expiry is negative"))?;
            self.visit_u64(value)
        }
        fn visit_f64<E: de::Error>(self, value: f64) -> Result<u64, E> {
            if value.is_finite()
                && value >= 0.0
                && value.fract() == 0.0
                && value <= MAX_SAFE_JSON_INTEGER as f64
            {
                Ok(value as u64)
            } else {
                Err(E::custom("expiry is not a safe integer"))
            }
        }
    }
    deserializer.deserialize_any(ExpiryVisitor)
}

struct RequestCredential {
    authorization: HeaderValue,
    account_id: Option<HeaderValue>,
    revision: CustomOpenAiAuthRevision,
    managed: bool,
}

impl RequestCredential {
    fn validate_endpoint(&self, endpoint: &str) -> Result<(), CustomOpenAiError> {
        if self.managed && endpoint != DEFAULT_ENDPOINT {
            return Err(CustomOpenAiError::InvalidConfig);
        }
        Ok(())
    }
}

fn metadata_auth_revision(metadata: &std::fs::Metadata) -> Option<CustomOpenAiAuthRevision> {
    if !metadata.is_file() {
        return None;
    }
    let modified_ns = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(CustomOpenAiAuthRevision {
            len: metadata.len(),
            modified_ns,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(CustomOpenAiAuthRevision {
            len: metadata.len(),
            modified_ns,
        })
    }
}

fn path_auth_revision(path: &Path) -> Option<CustomOpenAiAuthRevision> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() {
        return None;
    }
    metadata_auth_revision(&metadata)
}

fn read_credential_file(
    path: &Path,
) -> Result<(Vec<u8>, CustomOpenAiAuthRevision), CustomOpenAiError> {
    let file = std::fs::File::open(path).map_err(|_| CustomOpenAiError::AuthUnavailable)?;
    let metadata = file
        .metadata()
        .map_err(|_| CustomOpenAiError::AuthUnavailable)?;
    let revision = metadata_auth_revision(&metadata).ok_or(CustomOpenAiError::AuthUnavailable)?;
    if revision.len > MAX_CUSTOM_OPENAI_AUTH_BYTES {
        return Err(CustomOpenAiError::AuthUnavailable);
    }
    let mut contents = Vec::new();
    file.take(MAX_CUSTOM_OPENAI_AUTH_BYTES + 1)
        .read_to_end(&mut contents)
        .map_err(|_| CustomOpenAiError::AuthUnavailable)?;
    if contents.len() as u64 > MAX_CUSTOM_OPENAI_AUTH_BYTES {
        return Err(CustomOpenAiError::AuthUnavailable);
    }
    Ok((contents, revision))
}

fn parse_request_credential(
    contents: &[u8],
    revision: CustomOpenAiAuthRevision,
) -> Result<RequestCredential, CustomOpenAiError> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| CustomOpenAiError::AuthUnavailable)?
        .as_millis() as u64;
    let credential = parse_credential(contents, now_ms)?;
    let mut authorization = HeaderValue::from_str(&format!("Bearer {}", credential.access))
        .map_err(|_| CustomOpenAiError::AuthUnavailable)?;
    authorization.set_sensitive(true);
    let account_id = credential
        .account_id
        .map(|value| {
            let mut header =
                HeaderValue::from_str(&value).map_err(|_| CustomOpenAiError::AuthUnavailable)?;
            header.set_sensitive(true);
            Ok(header)
        })
        .transpose()?;
    Ok(RequestCredential {
        authorization,
        account_id,
        revision,
        managed: crate::chatgpt_auth::marked_contents(contents),
    })
}

fn load_request_credential(path: &Path) -> Result<RequestCredential, CustomOpenAiError> {
    let (contents, revision) = read_credential_file(path)?;
    parse_request_credential(&contents, revision)
}

fn parse_credential(contents: &[u8], now_ms: u64) -> Result<OAuthCredential, CustomOpenAiError> {
    let auth: AuthFile =
        serde_json::from_slice(contents).map_err(|_| CustomOpenAiError::AuthUnavailable)?;
    if auth.openai.access.is_empty()
        || auth
            .openai
            .account_id
            .as_ref()
            .is_some_and(String::is_empty)
    {
        return Err(CustomOpenAiError::AuthUnavailable);
    }
    let expires_ms = if auth.openai.expires < 10_000_000_000 {
        auth.openai.expires.saturating_mul(1000)
    } else {
        auth.openai.expires
    };
    if expires_ms <= now_ms.saturating_add(AUTH_EXPIRY_MARGIN_MS) {
        return Err(CustomOpenAiError::AuthExpired);
    }
    Ok(auth.openai)
}

#[derive(Deserialize)]
struct WireEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    response: Option<ResponseMetadata>,
}

#[derive(Deserialize)]
struct ResponseMetadata {
    #[serde(default, deserialize_with = "deserialize_present_status")]
    status: Option<Value>,
    #[serde(default)]
    output: Option<Vec<Value>>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    service_tier: Option<String>,
    #[serde(default)]
    usage: Option<TokenUsage>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    incomplete_details: Option<Value>,
}

fn deserialize_present_status<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    // Missing status is a legacy-compatible omission; an explicit null or
    // non-completed value must not be mistaken for a successful terminal event.
    Value::deserialize(deserializer).map(Some)
}

impl ResponseMetadata {
    fn validate(&self) -> Result<(), CustomOpenAiError> {
        if self.error.is_some()
            || self.incomplete_details.is_some()
            || self
                .status
                .as_ref()
                .is_some_and(|status| status != "completed")
        {
            return Err(CustomOpenAiError::Incomplete);
        }
        if self
            .model
            .as_ref()
            .is_some_and(|model| model.len() > 256 || model.trim().is_empty())
        {
            return Err(CustomOpenAiError::MalformedStream);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Deserialize)]
struct TokenUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    total_tokens: Option<u64>,
    #[serde(default)]
    input_tokens_details: Option<InputTokenDetails>,
}

#[derive(Clone, Copy, Deserialize)]
struct InputTokenDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

impl From<TokenUsage> for CustomOpenAiUsage {
    fn from(usage: TokenUsage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            cached_input_tokens: usage
                .input_tokens_details
                .and_then(|details| details.cached_tokens),
        }
    }
}

#[derive(Default)]
struct OutputAccumulator {
    text: String,
    content_type: Option<CustomOpenAiContentType>,
}

impl OutputAccumulator {
    /// Terminal output is authoritative; streamed deltas are a fallback for
    /// providers which omit output. Opaque reasoning/continuation items stay opaque.
    fn reconcile(&self, output: &[Value]) -> Result<Self, CustomOpenAiError> {
        let mut terminal = Self::default();
        for item in output.iter().filter(|item| item["type"] == "message") {
            if item
                .get("status")
                .is_some_and(|status| status != "completed")
            {
                return Err(CustomOpenAiError::Incomplete);
            }
            let content = item["content"]
                .as_array()
                .ok_or(CustomOpenAiError::MalformedStream)?;
            for content in content {
                let (field, kind) = match content["type"].as_str() {
                    Some("output_text") => ("text", CustomOpenAiContentType::OutputText),
                    Some("refusal") => ("refusal", CustomOpenAiContentType::Refusal),
                    _ => continue,
                };
                terminal.push(
                    content[field]
                        .as_str()
                        .ok_or(CustomOpenAiError::MalformedStream)?,
                    kind,
                )?;
            }
        }
        if self
            .content_type
            .zip(terminal.content_type)
            .is_some_and(|(streamed, final_kind)| streamed != final_kind)
        {
            return Err(CustomOpenAiError::MixedContent);
        }
        if terminal.text.is_empty() {
            terminal.text.clone_from(&self.text);
            terminal.content_type = self.content_type;
        }
        Ok(terminal)
    }

    fn push(
        &mut self,
        delta: &str,
        content_type: CustomOpenAiContentType,
    ) -> Result<(), CustomOpenAiError> {
        if self
            .content_type
            .is_some_and(|existing| existing != content_type)
        {
            return Err(CustomOpenAiError::MixedContent);
        }
        self.content_type.get_or_insert(content_type);
        let next_len = self
            .text
            .len()
            .checked_add(delta.len())
            .ok_or(CustomOpenAiError::TooLarge)?;
        if next_len > MAX_OUTPUT_BYTES {
            return Err(CustomOpenAiError::TooLarge);
        }
        self.text.push_str(delta);
        Ok(())
    }

    fn finish(self) -> Result<(String, CustomOpenAiContentType), CustomOpenAiError> {
        if self.text.trim().is_empty() {
            return Err(CustomOpenAiError::EmptyResponse);
        }
        Ok((
            self.text,
            self.content_type.ok_or(CustomOpenAiError::EmptyResponse)?,
        ))
    }
}

#[derive(Default)]
pub(crate) struct SseDecoder {
    buffer: Vec<u8>,
    boundary: crate::sse::Boundary,
}

impl SseDecoder {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
    }

    pub(crate) fn next_data(&mut self) -> Result<Option<String>, CustomOpenAiError> {
        let Some((position, separator_len)) = self.boundary.separator(&mut self.buffer) else {
            if self.buffer.len() > MAX_EVENT_BYTES {
                return Err(CustomOpenAiError::TooLarge);
            }
            return Ok(None);
        };
        if position > MAX_EVENT_BYTES {
            return Err(CustomOpenAiError::TooLarge);
        }
        let record = self.buffer[..position].to_vec();
        self.buffer.drain(..position + separator_len);
        let record = String::from_utf8(record).map_err(|_| CustomOpenAiError::MalformedStream)?;
        Ok(Some(crate::sse::data(&record)))
    }
}

fn supported_stream_content_type(value: Option<&HeaderValue>) -> bool {
    value.is_none_or(|value| {
        value.to_str().ok().is_some_and(|content_type| {
            content_type.split(';').next().is_some_and(|media_type| {
                media_type.trim().eq_ignore_ascii_case("text/event-stream")
            })
        })
    })
}

fn map_http_status(status: StatusCode) -> CustomOpenAiError {
    match status {
        StatusCode::UNAUTHORIZED => CustomOpenAiError::Unauthorized,
        StatusCode::FORBIDDEN => CustomOpenAiError::Forbidden,
        StatusCode::TOO_MANY_REQUESTS => CustomOpenAiError::RateLimited,
        _ => CustomOpenAiError::Http(status.as_u16()),
    }
}

fn map_transport_error(error: reqwest::Error) -> CustomOpenAiError {
    if error.is_timeout() {
        CustomOpenAiError::Timeout
    } else {
        CustomOpenAiError::Transport
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn astra_request_uses_selected_reasoning_effort() {
        for effort in ["low", "medium", "high", "xhigh", "max"] {
            let model = CustomOpenAiModel::from_wire_id(&format!("custom-astra-{effort}")).unwrap();
            assert_eq!(model.model_id(), "gpt-6.3-astra");
            assert_eq!(model.reasoning_effort(), effort);
        }
        assert!(CustomOpenAiModel::from_wire_id("custom-astra-none").is_none());
    }

    #[test]
    fn synthetic_access_only_accepts_loopback_but_managed_credentials_remain_fixed_route() {
        let dir = crate::test_support::TestDir::new("synthetic-endpoint-contract");
        let path = dir.path().join("auth.json");
        std::fs::write(
            &path,
            br#"{"openai":{"access":"synthetic-benchmark-access","expires":4102444800000}}"#,
        )
        .unwrap();
        let credential = load_request_credential(&path).unwrap();
        assert!(!credential.managed);
        assert!(credential
            .validate_endpoint("http://127.0.0.1:32123/responses")
            .is_ok());
        std::fs::write(&path, br#"{"voxgolemChatgpt":1,"openai":{"access":"synthetic-benchmark-access","expires":4102444800000}}"#).unwrap();
        let credential = load_request_credential(&path).unwrap();
        assert!(credential.managed);
        assert!(matches!(
            credential.validate_endpoint("http://127.0.0.1:32123/responses"),
            Err(CustomOpenAiError::InvalidConfig)
        ));
        assert!(matches!(
            credential.validate_endpoint("https://synthetic.invalid/responses"),
            Err(CustomOpenAiError::InvalidConfig)
        ));
        assert!(credential.validate_endpoint(DEFAULT_ENDPOINT).is_ok());
    }

    #[test]
    fn managed_expired_access_remains_admissible_for_dispatch_refresh() {
        let dir = crate::test_support::TestDir::new("renewable-auth");
        let path = dir.path().join("auth.json");
        std::fs::write(&path, br#"{"voxgolemChatgpt":1,"openai":{"access":"synthetic-expired","refresh":"synthetic-renewable","expires":1}}"#).unwrap();
        assert_eq!(observe_custom_openai_auth(&path).status, Ok(()));
    }

    fn prompt() -> CustomOpenAiPrompt {
        CustomOpenAiPrompt {
            session_id: "session-1".to_string(),
            prompt: "Say hello".to_string(),
            history: vec![CustomOpenAiMessage {
                role: CustomOpenAiRole::Assistant,
                content_type: CustomOpenAiContentType::Refusal,
                text: "No.".to_string(),
            }],
        }
    }

    async fn fixture(
        status: u16,
        content_type: &str,
        chunks: Vec<Vec<u8>>,
        idle: Duration,
    ) -> (
        Vec<u8>,
        String,
        Result<CustomOpenAiResponse, CustomOpenAiError>,
    ) {
        fixture_with_account(status, content_type, chunks, idle, Some("test-account")).await
    }

    async fn fixture_with_account(
        status: u16,
        content_type: &str,
        chunks: Vec<Vec<u8>>,
        idle: Duration,
        account_id: Option<&str>,
    ) -> (
        Vec<u8>,
        String,
        Result<CustomOpenAiResponse, CustomOpenAiError>,
    ) {
        fixture_with_model(
            status,
            content_type,
            chunks,
            idle,
            account_id,
            CustomOpenAiModel::SolHigh,
        )
        .await
    }

    async fn fixture_with_model(
        status: u16,
        content_type: &str,
        chunks: Vec<Vec<u8>>,
        idle: Duration,
        account_id: Option<&str>,
        model: CustomOpenAiModel,
    ) -> (
        Vec<u8>,
        String,
        Result<CustomOpenAiResponse, CustomOpenAiError>,
    ) {
        let content_type = content_type.to_string();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
        let address = listener.local_addr().expect("address");
        let request = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(8), async move {
                let (mut socket, _) = listener.accept().await.expect("connection");
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = socket.read(&mut buffer).await.expect("request");
                    assert_ne!(count, 0, "EOF before complete request");
                    bytes.extend_from_slice(&buffer[..count]);
                    assert!(bytes.len() <= MAX_REQUEST_BYTES + 16 * 1024);
                    if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                        let headers_end = bytes
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                            .unwrap()
                            + 4;
                        let headers = String::from_utf8_lossy(&bytes[..headers_end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .expect("content-length");
                        if bytes.len() >= headers_end + length {
                            break;
                        }
                    }
                }
                let content_type = if content_type.is_empty() {
                    String::new()
                } else {
                    format!("Content-Type: {content_type}\r\n")
                };
                let response =
                    format!("HTTP/1.1 {status} Test\r\n{content_type}Connection: close\r\n\r\n");
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("response headers");
                for chunk in chunks {
                    if socket.write_all(&chunk).await.is_err() {
                        break;
                    }
                    if socket.flush().await.is_err() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                bytes
            })
            .await
            .expect("fixture request/response deadline (including pre-dispatch failure)")
        });
        let auth_dir = crate::test_support::TestDir::new("auth");
        let path = auth_dir.path().join("auth.json");
        let expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let account_id = account_id
            .map(|value| format!(r#","accountId":"{value}""#))
            .unwrap_or_default();
        std::fs::write(
            &path,
            format!(r#"{{"openai":{{"access":"test-access"{account_id},"expires":{expiry}}}}}"#),
        )
        .unwrap();
        let config = CustomOpenAiConfig {
            endpoint: format!("http://{address}"),
            auth_path: path.clone(),
            idle_timeout: idle,
            total_timeout: Duration::from_secs(5),
            model,
            ..Default::default()
        };
        let client = CustomOpenAiClient::new(config).expect("client");
        let deltas = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen = deltas.clone();
        let result = client
            .respond_with_auth_revision(
                &prompt(),
                None,
                |delta| seen.lock().unwrap().push_str(delta),
                |_| {
                    assert_ne!(
                        model,
                        CustomOpenAiModel::LocalFast,
                        "local response must not observe a cloud auth revision"
                    )
                },
            )
            .await;
        let request = request.await.expect("server");
        let captured_deltas = deltas.lock().unwrap().clone();
        (request, captured_deltas, result)
    }

    fn sse(events: &[&str]) -> Vec<Vec<u8>> {
        events
            .iter()
            .flat_map(|event| {
                let bytes = format!("data: {event}\n\n").into_bytes();
                bytes.chunks(3).map(Vec::from).collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn local_auth_observation_does_not_touch_a_cloud_file() {
        let client = CustomOpenAiClient::new(CustomOpenAiConfig {
            model: CustomOpenAiModel::LocalFast,
            auth_path: PathBuf::from("/synthetic/missing/cloud-auth.json"),
            ..Default::default()
        })
        .unwrap();
        assert!(client.check_auth().is_ok());
    }

    #[tokio::test]
    async fn local_dispatch_never_forwards_cloud_credentials_or_revision() {
        let (request, _, result) = fixture_with_model(
            200,
            "text/event-stream",
            sse(&[
                r#"{"type":"response.output_text.delta","delta":"Synthetic local answer"}"#,
                r#"{"type":"response.completed","response":{}}"#,
            ]),
            Duration::from_secs(2),
            Some("synthetic-cloud-account"),
            CustomOpenAiModel::LocalFast,
        )
        .await;
        assert_eq!(result.unwrap().text, "Synthetic local answer");
        let headers = String::from_utf8(request).unwrap().to_ascii_lowercase();
        assert!(!headers.contains("authorization:"));
        assert!(!headers.contains("chatgpt-account-id:"));
        assert!(!headers.contains("test-access"));
    }

    #[test]
    fn review_sse_all_line_ending_pairs_across_every_split() {
        for line in ["\n", "\r", "\r\n"] {
            for blank in ["\n", "\r", "\r\n"] {
                // CR followed immediately by LF is ONE CRLF newline, not a blank line.
                let extra = if line == "\r" && blank == "\n" {
                    "\n"
                } else {
                    ""
                };
                let separator = format!("{line}{blank}{extra}");
                let wire = format!("data: Synthetic é 🧪{separator}data: terminal{separator}")
                    .into_bytes();
                for split in 0..=wire.len() {
                    let mut decoder = SseDecoder::default();
                    let mut events = Vec::new();
                    for chunk in [&wire[..split], &wire[split..]] {
                        decoder.push(chunk);
                        while let Some(data) = decoder.next_data().unwrap() {
                            events.push(data);
                        }
                    }
                    assert_eq!(
                        events,
                        ["Synthetic é 🧪", "terminal"],
                        "line {line:?}, blank {blank:?}, split {split}"
                    );
                }
            }
        }
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: Synthetic\r");
        assert!(decoder.next_data().unwrap().is_none());
        decoder.push(b"\n");
        assert!(
            decoder.next_data().unwrap().is_none(),
            "CR+LF is one line ending, not a blank line"
        );
        decoder.push(b"\n");
        assert_eq!(decoder.next_data().unwrap().as_deref(), Some("Synthetic"));
    }

    #[test]
    fn sse_separator_preserves_wire_order_across_line_endings_and_partitions() {
        let wire = b"data: first\n\ndata: second\r\n\r\ndata: third\r\r";
        for split in 0..=wire.len() {
            let mut decoder = SseDecoder::default();
            let mut events = Vec::new();
            for chunk in [&wire[..split], &wire[split..]] {
                decoder.push(chunk);
                while let Some(data) = decoder.next_data().unwrap() {
                    events.push(data);
                }
            }
            assert_eq!(events, ["first", "second", "third"], "split {split}");
        }
    }

    #[tokio::test]
    async fn direct_and_local_protocol_partition_matrix_keeps_terminal_suffix_exactly_once() {
        let wire = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Synthetic é\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"reasoning\",\"encrypted_content\":\"synthetic-opaque\"},{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Synthetic é 🧪\"}]}]}}\r\n\r\n"
        ).as_bytes();
        for model in [CustomOpenAiModel::SolHigh, CustomOpenAiModel::LocalFast] {
            for width in [1, 2, 3, 7, wire.len()] {
                let (_, deltas, result) = fixture_with_model(
                    200,
                    "text/event-stream",
                    wire.chunks(width).map(Vec::from).collect(),
                    Duration::from_secs(2),
                    Some("synthetic-account"),
                    model,
                )
                .await;
                assert_eq!(
                    result.unwrap().text,
                    "Synthetic é 🧪",
                    "model {model:?}, width {width}"
                );
                assert_eq!(
                    deltas, "Synthetic é 🧪",
                    "terminal text must extend, not duplicate, streamed text"
                );
            }
        }
    }

    #[tokio::test]
    async fn review_direct_and_local_transport_accept_all_sse_ending_pairs() {
        for (_, separator) in crate::test_support::sse_ending_pairs() {
            for model in [CustomOpenAiModel::SolHigh, CustomOpenAiModel::LocalFast] {
                let delta =
                    serde_json::json!({"type":"response.output_text.delta","delta":"Synthetic é"});
                let terminal = serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"Synthetic é 🧪"}]}]}});
                let wire = format!("data: {delta}{separator}data: {terminal}{separator}");
                let (_, deltas, result) = fixture_with_model(
                    200,
                    "text/event-stream",
                    wire.as_bytes().chunks(1).map(Vec::from).collect(),
                    Duration::from_secs(2),
                    None,
                    model,
                )
                .await;
                assert_eq!(result.unwrap().text, "Synthetic é 🧪");
                assert_eq!(deltas, "Synthetic é 🧪");
            }
        }
    }

    #[tokio::test]
    async fn direct_terminal_reconciles_text_refusal_and_status_without_duplicate_deltas() {
        for (kind, field, expected_kind) in [
            ("output_text", "text", CustomOpenAiContentType::OutputText),
            ("refusal", "refusal", CustomOpenAiContentType::Refusal),
        ] {
            let terminal = serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":kind,field:"Synthetic 🧪 answer"}]}]}}).to_string();
            let (_, deltas, result) = fixture(
                200,
                "text/event-stream",
                sse(&[&terminal]),
                Duration::from_secs(2),
            )
            .await;
            let response = result.unwrap();
            assert_eq!(response.text, "Synthetic 🧪 answer");
            assert_eq!(response.content_type, expected_kind);
            assert_eq!(deltas, response.text);
            let delta = serde_json::json!({"type":format!("response.{kind}.delta"),"delta":"Synthetic 🧪 answer"}).to_string();
            let (_, deltas, result) = fixture(
                200,
                "text/event-stream",
                sse(&[&delta, &terminal]),
                Duration::from_secs(2),
            )
            .await;
            assert_eq!(result.unwrap().text, deltas);
        }
        for terminal in [
            r#"{"type":"response.completed","response":{"status":"failed"}}"#,
            r#"{"type":"response.completed","response":{"status":null}}"#,
        ] {
            let (_, _, result) = fixture(
                200,
                "text/event-stream",
                sse(&[
                    r#"{"type":"response.output_text.delta","delta":"Synthetic"}"#,
                    terminal,
                ]),
                Duration::from_secs(2),
            )
            .await;
            assert_eq!(result, Err(CustomOpenAiError::Incomplete));
        }
    }

    #[test]
    fn first_visible_text_clock_ignores_leading_whitespace_deltas() {
        let started = Instant::now();
        let mut first = None;
        super::record_first_visible_text(&mut first, started, " \n");
        assert_eq!(first, None);
        std::thread::sleep(Duration::from_millis(8));
        super::record_first_visible_text(&mut first, started, "Ready");
        let visible_at = first.expect("visible text should start the clock");
        assert!(visible_at >= Duration::from_millis(8));
        super::record_first_visible_text(&mut first, started, " again");
        assert_eq!(first, Some(visible_at));
    }

    async fn pool_server(
        listener: TcpListener,
        accepted: std::sync::Arc<AtomicU64>,
        observed: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        close_after_head: bool,
    ) {
        let mut workers = tokio::task::JoinSet::new();
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            accepted.fetch_add(1, Ordering::Relaxed);
            let observed = observed.clone();
            workers.spawn(async move {
                loop {
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    let headers = loop {
                        let count = socket.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                            let length = headers.lines().find_map(|line| {
                                line.strip_prefix("content-length:")?.trim().parse::<usize>().ok()
                            }).unwrap_or(0);
                            if request.len() >= end + 4 + length {
                                break headers;
                            }
                        }
                    };
                    if headers.starts_with("head ") {
                        observed.lock().unwrap().push(headers);
                        let connection = if close_after_head { "close" } else { "keep-alive" };
                        let response = format!("HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: {connection}\r\n\r\n");
                        socket.write_all(response.as_bytes()).await.unwrap();
                        if close_after_head {
                            return;
                        }
                        continue;
                    }
                    assert!(headers.starts_with("post "));
                    observed.lock().unwrap().push(headers.lines().find(|line| {
                        line.starts_with("authorization:")
                    }).unwrap().to_string());
                    let body = concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Synthetic answer\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{}}\n\n"
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(), body
                    );
                    if socket.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    }

    #[test]
    fn independent_clients_do_not_share_idle_connections_across_suspended_runtimes() {
        let connections = std::sync::Arc::new(AtomicU64::new(0));
        let accepted = connections.clone();
        let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        // The server keeps running independently while client runtime A is suspended.
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                address_tx.send(listener.local_addr().unwrap()).unwrap();
                let task = tokio::spawn(pool_server(listener, accepted, Default::default(), false));
                let _ = stop_rx.await;
                task.abort();
                let _ = task.await;
            });
        });
        let endpoint = format!("http://{}", address_rx.recv().unwrap());
        let auth_dir = crate::test_support::TestDir::new("runtime-auth");
        let path = auth_dir.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"openai":{"access":"synthetic-runtime","expires":4102444800}}"#,
        )
        .unwrap();
        let config = CustomOpenAiConfig {
            endpoint,
            auth_path: path.clone(),
            total_timeout: Duration::from_secs(1),
            ..Default::default()
        };
        let runtime_a = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client_a = CustomOpenAiClient::new(config.clone()).unwrap();
        let first = runtime_a.block_on(async {
            let response = client_a.respond(&prompt(), |_| {}).await;
            tokio::task::yield_now().await;
            response
        });
        assert!(
            first.is_ok(),
            "runtime A must establish an idle connection: {first:?}"
        );
        let runtime_b = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client_b = CustomOpenAiClient::new(config).unwrap();
        let second = runtime_b.block_on(client_b.respond(&prompt(), |_| {}));
        stop_tx.send(()).unwrap();
        server.join().unwrap();
        assert!(
            second.is_ok(),
            "runtime B must not depend on suspended runtime A: {second:?}"
        );
        assert_eq!(
            connections.load(Ordering::Relaxed),
            2,
            "independent clients must own separate pools"
        );
        drop(client_a);
        drop(runtime_a);
    }

    #[tokio::test]
    async fn explicitly_owned_clients_reuse_connection_without_reusing_request_credentials() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let connections = std::sync::Arc::new(AtomicU64::new(0));
        let authorizations = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = tokio::spawn(pool_server(
            listener,
            connections.clone(),
            authorizations.clone(),
            false,
        ));
        let auth_dir = crate::test_support::TestDir::new("pool-auth");
        let path = auth_dir.path().join("auth.json");
        let config = CustomOpenAiConfig {
            endpoint,
            auth_path: path.clone(),
            total_timeout: Duration::from_secs(3),
            ..Default::default()
        };
        let owner = CustomOpenAiClientPool::default();
        let mut revisions = Vec::new();
        for access in ["synthetic-first", "synthetic-second"] {
            std::fs::write(
                &path,
                format!(r#"{{"openai":{{"access":"{access}","expires":4102444800}}}}"#),
            )
            .unwrap();
            let client = owner.client_for(config.clone()).unwrap();
            assert_eq!(
                client
                    .respond_with_auth_revision(
                        &prompt(),
                        None,
                        |_| {},
                        |revision| revisions.push(revision)
                    )
                    .await
                    .unwrap()
                    .text,
                "Synthetic answer"
            );
        }
        server.abort();
        let _ = server.await;
        assert_eq!(
            *authorizations.lock().unwrap(),
            vec![
                "authorization: bearer synthetic-first",
                "authorization: bearer synthetic-second"
            ]
        );
        assert_eq!(
            connections.load(Ordering::Relaxed),
            1,
            "sequential requests should retain the existing HTTP connection pool"
        );
        assert_ne!(revisions[0], revisions[1]);
    }

    #[test]
    fn explicit_reuse_validates_policy_but_accepts_new_request_configuration() {
        let config = CustomOpenAiConfig {
            connect_timeout: Duration::from_secs(2),
            ..Default::default()
        };
        let owner = CustomOpenAiClient::new(config.clone()).unwrap();
        let mut request_config = config.clone();
        request_config.endpoint = format!(" {} ", request_config.endpoint);
        request_config.auth_path = PathBuf::from("/synthetic/new-auth.json");
        request_config.model = CustomOpenAiModel::LunaNone;
        request_config.idle_timeout = Duration::from_secs(4);
        request_config.total_timeout = Duration::from_secs(6);
        let request_client = owner.with_reused_transport(request_config).unwrap();
        assert_eq!(
            request_client.config.auth_path,
            PathBuf::from("/synthetic/new-auth.json")
        );
        assert_eq!(request_client.config.model, CustomOpenAiModel::LunaNone);
        assert_eq!(request_client.config.idle_timeout, Duration::from_secs(4));
        assert_eq!(request_client.config.total_timeout, Duration::from_secs(6));
        for invalid in [
            CustomOpenAiConfig {
                endpoint: "http://127.0.0.1:8080".into(),
                ..config.clone()
            },
            CustomOpenAiConfig {
                endpoint: "https://example.test/responses".into(),
                ..config.clone()
            },
            CustomOpenAiConfig {
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                ..config.clone()
            },
            CustomOpenAiConfig {
                connect_timeout: Duration::ZERO,
                ..config.clone()
            },
            CustomOpenAiConfig {
                idle_timeout: Duration::ZERO,
                ..config.clone()
            },
            CustomOpenAiConfig {
                total_timeout: Duration::ZERO,
                ..config.clone()
            },
        ] {
            assert!(matches!(
                owner.with_reused_transport(invalid),
                Err(CustomOpenAiError::InvalidConfig)
            ));
        }
        assert!(
            owner.with_reused_transport(config).is_ok(),
            "a rejected configuration must not poison the owner"
        );
    }

    #[cfg(feature = "web-search")]
    #[tokio::test]
    async fn dispatch_observers_exclude_preparation_but_preserve_legacy_timing_origins() {
        use std::cell::Cell;
        use tools::{ModelEvent, RoundOptions, RoundRequest};
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(pool_server(
            listener,
            Default::default(),
            observed.clone(),
            false,
        ));
        let auth_dir = crate::test_support::TestDir::new("dispatch-auth");
        let path = auth_dir.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"openai":{"access":"synthetic-dispatch","expires":4102444800}}"#,
        )
        .unwrap();
        let config = CustomOpenAiConfig {
            endpoint,
            auth_path: path.clone(),
            total_timeout: Duration::from_secs(3),
            ..Default::default()
        };
        let client = CustomOpenAiClient::new(config.clone()).unwrap();
        let mut prompt = prompt();
        prompt.prompt = "Synthetic preparation ".repeat(8000);
        for tool_route in [false, true] {
            let dispatch = Cell::new(None);
            let visible = Cell::new(None);
            let prepared = Cell::new(None);
            let before = observed.lock().unwrap().len();
            let prepare = || {
                std::thread::sleep(Duration::from_millis(80));
                prepared.set(Some(Instant::now()));
            };
            let on_dispatch = |instant: Instant| {
                assert!(dispatch.replace(Some(instant)).is_none());
                assert!(instant >= prepared.get().unwrap());
                assert_eq!(
                    observed.lock().unwrap().len(),
                    before,
                    "send must not be polled before dispatch"
                );
            };
            let on_text = |text: &str| {
                if !text.trim().is_empty() && visible.get().is_none() {
                    visible.set(Some(
                        dispatch.get().expect("dispatch before text").elapsed(),
                    ));
                }
            };
            let response = if tool_route {
                let input = tools::initial_input(&config, &prompt);
                client
                    .tool_round_with_events(
                        RoundRequest {
                            session_id: &prompt.session_id,
                            input: &input,
                            instructions: "Synthetic policy",
                            tools: &[],
                        },
                        RoundOptions {
                            deadline: tokio::time::Instant::now() + Duration::from_secs(3),
                            expected_auth_revision: None,
                        },
                        |event| {
                            match event {
                                ModelEvent::AuthRevision(_) => prepare(),
                                ModelEvent::RequestDispatched(instant) => on_dispatch(instant),
                                ModelEvent::TextDelta { text, .. } => on_text(text),
                            }
                            Ok(())
                        },
                    )
                    .await
                    .unwrap()
                    .response
            } else {
                client
                    .respond_with_auth_revision_and_dispatch(
                        &prompt,
                        None,
                        on_text,
                        |_| prepare(),
                        on_dispatch,
                    )
                    .await
                    .unwrap()
            };
            assert!(
                response.timings.first_text_at.unwrap()
                    >= visible.get().unwrap() + Duration::from_millis(80),
                "legacy clock must still include preparation"
            );
            assert!(
                response.timings.headers_at
                    >= response.timings.dispatch_to_headers + Duration::from_millis(80)
            );
            assert!(response.timings.completed_at >= response.timings.first_text_at.unwrap());
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn respond_streams_text_and_sends_sensitive_compatible_request() {
        let events = sse(&[
            r#"{"type":"response.output_text.delta","delta":"hel"}"#,
            r#"{"type":"response.output_text.delta","delta":"lo"}"#,
            r#"{"type":"response.completed","response":{"model":"gpt-6.2-sol","service_tier":"default","usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12,"input_tokens_details":{"cached_tokens":3}}}}"#,
        ]);
        let (request, deltas, result) = fixture(
            200,
            "text/event-stream; charset=utf-8",
            events,
            Duration::from_secs(1),
        )
        .await;
        let request_text = String::from_utf8_lossy(&request);
        let request_text = request_text.to_ascii_lowercase();
        assert!(request_text.contains("authorization: bearer test-access"));
        assert!(request_text.contains("chatgpt-account-id: test-account"));
        assert!(request_text.contains("originator: opencode"));
        let body = request_text.split("\r\n\r\n").nth(1).unwrap();
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["model"], "gpt-6.2-sol");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["store"], false);
        assert!(body.get("tools").is_none());
        let response = result.expect("response");
        assert_eq!(response.text, "hello");
        assert_eq!(deltas, "hello");
        assert_eq!(response.usage.unwrap().cached_input_tokens, Some(3));
        assert!(response.timings.first_text_at.is_some());
        assert!(response.timings.headers_at <= response.timings.first_text_at.unwrap());
        assert!(response.timings.first_text_at.unwrap() <= response.timings.completed_at);
    }

    #[tokio::test]
    async fn respond_omits_account_header_when_oauth_record_has_no_account() {
        let (request, _, result) = fixture_with_account(
            200,
            "text/event-stream",
            sse(&[
                r#"{"type":"response.output_text.delta","delta":"ok"}"#,
                r#"{"type":"response.completed","response":{"model":"gpt-5.6-sol"}}"#,
            ]),
            Duration::from_secs(1),
            None,
        )
        .await;
        let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
        assert!(request.contains("authorization: bearer test-access"));
        assert!(!request.contains("chatgpt-account-id:"));
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn respond_covers_refusal_and_terminal_errors() {
        let refusal = sse(&[
            r#"{"type":"response.refusal.delta","delta":"no"}"#,
            r#"{"type":"response.done","response":{"model":"m"}}"#,
        ]);
        let (_, deltas, result) =
            fixture(200, "text/event-stream", refusal, Duration::from_secs(1)).await;
        assert_eq!(
            result.unwrap().content_type,
            CustomOpenAiContentType::Refusal
        );
        assert_eq!(deltas, "no");
        for (event, expected) in [
            ("response.failed", CustomOpenAiError::Failed),
            ("response.incomplete", CustomOpenAiError::Incomplete),
        ] {
            let (_, _, result) = fixture(
                200,
                "text/event-stream",
                sse(&[&format!(r#"{{"type":"{event}"}}"#)]),
                Duration::from_secs(1),
            )
            .await;
            assert_eq!(result, Err(expected));
        }
    }

    #[tokio::test]
    async fn respond_maps_http_content_and_stream_failures() {
        for (status, expected) in [
            (401, CustomOpenAiError::Unauthorized),
            (403, CustomOpenAiError::Forbidden),
            (429, CustomOpenAiError::RateLimited),
        ] {
            let (_, _, result) =
                fixture(status, "text/event-stream", vec![], Duration::from_secs(1)).await;
            assert_eq!(result, Err(expected));
        }
        let (_, _, result) = fixture(200, "application/json", vec![], Duration::from_secs(1)).await;
        assert_eq!(result, Err(CustomOpenAiError::UnexpectedContentType));
        let (_, _, result) = fixture(
            200,
            "text/event-stream",
            sse(&[r#"{"type":"bad""#]),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(result, Err(CustomOpenAiError::MalformedStream));
        let (_, _, result) = fixture(
            200,
            "text/event-stream",
            vec![b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n".to_vec()],
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(result, Err(CustomOpenAiError::Incomplete));
    }

    #[tokio::test]
    async fn respond_accepts_valid_sse_without_content_type() {
        let (_, _, result) = fixture(
            200,
            "",
            sse(&[
                r#"{"type":"response.output_text.delta","delta":"hello"}"#,
                r#"{"type":"response.completed","response":{}}"#,
            ]),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(result.unwrap().text, "hello");
    }

    #[tokio::test]
    async fn respond_rejects_non_sse_body_without_content_type() {
        let (_, _, result) = fixture(
            200,
            "",
            vec![br#"{"error":"not an event stream"}"#.to_vec()],
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(result, Err(CustomOpenAiError::Incomplete));
    }

    #[test]
    fn maps_sol_and_luna_without_substitution() {
        assert_eq!(CustomOpenAiModel::SolHigh.model_id(), "gpt-6.2-sol");
        assert_eq!(CustomOpenAiModel::SolHigh.reasoning_effort(), "high");
        assert_eq!(CustomOpenAiModel::Luna6Low.model_id(), "gpt-6-luna");
        assert_eq!(CustomOpenAiModel::Luna6Low.reasoning_effort(), "low");
    }

    #[test]
    fn direct_sol_without_reasoning_preserves_the_custom_request_contract() {
        let config = CustomOpenAiConfig {
            model: CustomOpenAiModel::SolLow,
            ..CustomOpenAiConfig::default()
        };
        let request = build_request(&config, &prompt(), None);
        assert_eq!(request["model"], "gpt-6.2-sol");
        assert_eq!(request["reasoning"]["effort"], "low");
        assert_eq!(request["store"], false);
        assert!(request.get("tools").is_none());
    }

    #[test]
    fn direct_gpt6_luna_without_reasoning_sends_exact_model_and_effort() {
        let config = CustomOpenAiConfig {
            model: CustomOpenAiModel::LunaNone,
            ..CustomOpenAiConfig::default()
        };
        let request = build_request(&config, &prompt(), None);
        assert_eq!(request["model"], "gpt-6-luna");
        assert_eq!(request["reasoning"]["effort"], "none");
        assert_eq!(request["store"], false);
        assert!(request.get("tools").is_none());
    }

    #[test]
    fn request_contains_history_reasoning_and_no_tools() {
        let config = CustomOpenAiConfig {
            model: CustomOpenAiModel::Luna6Low,
            ..CustomOpenAiConfig::default()
        };
        let request = build_request(&config, &prompt(), None);

        assert_eq!(request["model"], "gpt-6-luna");
        assert_eq!(request["reasoning"]["effort"], "low");
        assert_eq!(request["stream"], true);
        assert_eq!(request["store"], false);
        assert!(request.get("tools").is_none());
        assert_eq!(
            request["instructions"],
            voxgolem_core::response_style::compose_instructions(DEFAULT_INSTRUCTIONS)
        );
        assert_eq!(request["input"][0]["content"][0]["type"], "refusal");
        assert_eq!(request["input"][1]["content"][0]["text"], "Say hello");
    }

    #[test]
    fn stage_instructions_replace_instant_defaults_without_inheriting_prose() {
        let config = CustomOpenAiConfig::default();
        let request = build_request(
            &config,
            &prompt(),
            Some("Return strict JSON only: {\"answer\": string}"),
        );
        assert_eq!(
            request["instructions"],
            voxgolem_core::response_style::compose_instructions(
                "Return strict JSON only: {\"answer\": string}"
            )
        );
        assert!(!request["instructions"]
            .as_str()
            .unwrap()
            .contains("First line"));
    }

    #[test]
    fn historical_user_messages_are_input_text() {
        let config = CustomOpenAiConfig::default();
        let mut prompt = prompt();
        prompt.history = vec![CustomOpenAiMessage {
            role: CustomOpenAiRole::User,
            content_type: CustomOpenAiContentType::Refusal,
            text: "Earlier question".to_string(),
        }];
        let request = build_request(&config, &prompt, None);
        assert_eq!(request["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(
            request["input"][0]["content"][0]["text"],
            "Earlier question"
        );
        assert!(request["input"][0]["content"][0].get("refusal").is_none());
    }

    #[test]
    fn endpoint_validation_restricts_access_to_paired_official_routes_or_loopback() {
        for endpoint in [
            "https://chatgpt.com/backend-api/codex/responses",
            "https://chatgpt.com:443/backend-api/codex/responses",
            "https://CHATGPT.COM/backend-api/codex/responses",
            "https://api.openai.com/v1/responses",
            "https://api.openai.com:443/v1/responses",
            "https://API.OPENAI.COM/v1/responses",
            "http://127.0.0.1:8080/responses",
            "http://[::1]:8080/responses",
            "http://127.0.0.2:8080/other?local=1#local",
        ] {
            assert!(
                valid_endpoint(endpoint),
                "expected valid endpoint: {endpoint}"
            );
            assert!(
                CustomOpenAiClient::new(CustomOpenAiConfig {
                    endpoint: endpoint.into(),
                    ..CustomOpenAiConfig::default()
                })
                .is_ok(),
                "expected client to accept endpoint: {endpoint}"
            );
        }
        for endpoint in [
            "",
            "not a url",
            "file:///tmp/credentials",
            "ftp://example.test/responses",
            "http://localhost:8080/responses",
            "http://example.test/responses",
            "https://api.example.test/responses",
            "https://chatgpt.com/other",
            "https://chatgpt.com/v1/responses",
            "https://api.openai.com/backend-api/codex/responses",
            "https://api.openai.com/v1/responses/",
            "https://api.openai.com/v1/responses/extra",
            "https://api.openai.com/v1/%72esponses",
            "http://api.openai.com/v1/responses",
            "https://api.openai.com:444/v1/responses",
            "https://chatgpt.com:444/backend-api/codex/responses",
            "https://sub.api.openai.com/v1/responses",
            "https://api.openai.com.example.test/v1/responses",
            "https://api.openai.com./v1/responses",
            "https://sub.chatgpt.com/backend-api/codex/responses",
            "https://chatgpt.com.example.test/backend-api/codex/responses",
            "https://user@api.openai.com/v1/responses",
            "https://:password@api.openai.com/v1/responses",
            "https://api.openai.com@example.test/v1/responses",
            "https://api.openai.com/v1/responses?redirect=1",
            "https://api.openai.com/v1/responses?",
            "https://api.openai.com/v1/responses#fragment",
            "https://api.openai.com/v1/responses#",
            "https://chatgpt.com/backend-api/codex/responses#fragment",
            "https://chatgpt.com/backend-api/codex/responses?redirect=1",
            "https://example.test:bad/responses",
            "http://user:password@127.0.0.1:8080/responses",
            "https://user@example.test/responses",
        ] {
            assert!(
                !valid_endpoint(endpoint),
                "expected invalid endpoint: {endpoint}"
            );
            assert!(
                matches!(
                    CustomOpenAiClient::new(CustomOpenAiConfig {
                        endpoint: endpoint.into(),
                        ..CustomOpenAiConfig::default()
                    }),
                    Err(CustomOpenAiError::InvalidConfig)
                ),
                "expected client to reject endpoint: {endpoint}"
            );
        }
    }

    #[test]
    fn client_stores_normalized_endpoint() {
        let mut config = CustomOpenAiConfig::default();
        config.endpoint = format!("  {}  ", config.endpoint);

        let client = CustomOpenAiClient::new(config).expect("trimmed endpoint should be valid");

        assert_eq!(client.config.endpoint, DEFAULT_ENDPOINT);
    }

    #[test]
    fn stream_content_type_may_be_absent_but_present_type_must_be_event_stream() {
        assert!(supported_stream_content_type(None));
        assert!(supported_stream_content_type(Some(
            &HeaderValue::from_static("text/event-stream; charset=utf-8")
        )));
        assert!(!supported_stream_content_type(Some(
            &HeaderValue::from_static("application/json")
        )));
        assert!(!supported_stream_content_type(Some(
            &HeaderValue::from_static("text/event-streamx")
        )));
    }

    #[test]
    fn parses_camel_case_auth_and_enforces_expiry_margin() {
        let valid =
            br#"{"openai":{"access":"secret","accountId":"account-id","expires":1000000000000}}"#;
        let credential = parse_credential(valid, 1).expect("credential should be valid");
        assert_eq!(credential.account_id.as_deref(), Some("account-id"));
        assert!(matches!(
            parse_credential(valid, 999_999_940_000),
            Err(CustomOpenAiError::AuthExpired)
        ));
        for expiry in ["4102444800.0", "4.1024448e9"] {
            let value = format!(
                r#"{{"openai":{{"access":"secret","accountId":"account-id","expires":{expiry}}}}}"#
            );
            assert!(parse_credential(value.as_bytes(), 1).is_ok());
        }
        assert!(parse_credential(
            br#"{"other":{"type":"api"},"openai":{"type":"oauth","refresh":"refresh-secret","access":"secret","expires":4102444800,"accountId":"account-id"}}"#,
            1,
        )
        .is_ok());
        assert!(parse_credential(
            br#"{"openai":{"type":"oauth","refresh":"refresh-secret","access":"secret","expires":4102444800}}"#,
            1,
        )
        .is_ok());
    }

    #[test]
    fn transport_independent_auth_observation_reads_replacements_and_bounds() {
        let auth_dir = crate::test_support::TestDir::new("auth-observation");
        let path = auth_dir.path().join("auth.json");
        let absent = observe_custom_openai_auth(&path);
        assert_eq!(absent.status, Err(CustomOpenAiError::AuthUnavailable));
        assert_eq!(absent.revision, None);
        std::fs::write(
            &path,
            r#"{"openai":{"access":"synthetic-access","expires":4102444800000}}"#,
        )
        .unwrap();
        let ready = observe_custom_openai_auth(&path);
        assert_eq!(ready.status, Ok(()));
        assert_eq!(ready.revision, custom_openai_auth_revision(&path));
        assert_eq!(
            load_request_credential(&path).unwrap().revision,
            ready.revision.unwrap()
        );
        let replacement = path.with_extension("replacement");
        std::fs::write(
            &replacement,
            r#"{"openai":{"access":"synthetic-expired-access","expires":1}}"#,
        )
        .unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let expired = observe_custom_openai_auth(&path);
        assert_eq!(expired.status, Err(CustomOpenAiError::AuthExpired));
        assert_ne!(expired.revision, ready.revision);
        assert!(matches!(
            load_request_credential(&path),
            Err(CustomOpenAiError::AuthExpired)
        ));
        for invalid in [
            br#"{"openai":{"access":"synthetic\ninvalid-header","expires":4102444800000}}"#
                .to_vec(),
            br#"{"_assistant":{"generation":"0"}}"#.to_vec(),
            vec![b'x'; MAX_CUSTOM_OPENAI_AUTH_BYTES as usize + 1],
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert_eq!(
                observe_custom_openai_auth(&path).status,
                Err(CustomOpenAiError::AuthUnavailable)
            );
        }
    }

    #[test]
    fn check_auth_reports_valid_missing_and_expired_records() {
        let auth_dir = crate::test_support::TestDir::new("check-auth");
        let path = auth_dir.path().join("auth.json");
        let config = CustomOpenAiConfig {
            auth_path: path.clone(),
            ..Default::default()
        };
        let client = CustomOpenAiClient::new(config).expect("client");

        assert_eq!(client.check_auth(), Err(CustomOpenAiError::AuthUnavailable));
        let expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        std::fs::write(
            &path,
            format!(
                r#"{{"openai":{{"access":"secret","accountId":"account","expires":{expiry}}}}}"#
            ),
        )
        .unwrap();
        assert_eq!(client.check_auth(), Ok(()));
        for invalid in [
            format!(
                r#"{{"openai":{{"access":"bad\nvalue","accountId":"account","expires":{expiry}}}}}"#
            ),
            format!(
                r#"{{"openai":{{"access":"secret","accountId":"bad\rvalue","expires":{expiry}}}}}"#
            ),
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert_eq!(client.check_auth(), Err(CustomOpenAiError::AuthUnavailable));
        }
        std::fs::write(
            &path,
            r#"{"openai":{"access":"secret","accountId":"account","expires":1}}"#,
        )
        .unwrap();
        assert_eq!(client.check_auth(), Err(CustomOpenAiError::AuthExpired));
        std::fs::write(
            &path,
            vec![b'x'; (MAX_CUSTOM_OPENAI_AUTH_BYTES + 1) as usize],
        )
        .unwrap();
        assert_eq!(client.check_auth(), Err(CustomOpenAiError::AuthUnavailable));
    }

    #[test]
    fn access_errors_identify_the_custom_provider_not_the_credential_source() {
        for (error, expected) in [
            (
                CustomOpenAiError::AuthUnavailable,
                "Custom provider access is unavailable",
            ),
            (
                CustomOpenAiError::AuthExpired,
                "Custom provider access has expired",
            ),
            (
                CustomOpenAiError::Unauthorized,
                "Custom provider access was rejected",
            ),
        ] {
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn error_messages_never_include_credentials() {
        for error in [
            CustomOpenAiError::AuthUnavailable,
            CustomOpenAiError::AuthExpired,
            CustomOpenAiError::Unauthorized,
            CustomOpenAiError::Forbidden,
            CustomOpenAiError::Transport,
        ] {
            let message = error.to_string();
            assert!(!message.contains("secret"));
            assert!(!message.contains("account-id"));
        }
    }

    #[test]
    fn decoder_frames_utf8_crlf_and_multiple_data_lines() {
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: {\"delta\":\"h");
        assert_eq!(decoder.next_data(), Ok(None));
        decoder.push(b"e\"}\r\ndata: second\r\n\r\n");
        assert_eq!(
            decoder.next_data(),
            Ok(Some("{\"delta\":\"he\"}\nsecond".to_string()))
        );
    }

    #[test]
    fn accumulator_rejects_mixed_text_and_refusal() {
        let mut output = OutputAccumulator::default();
        output
            .push("answer", CustomOpenAiContentType::OutputText)
            .expect("first output should be accepted");
        assert_eq!(
            output.push("refusal", CustomOpenAiContentType::Refusal),
            Err(CustomOpenAiError::MixedContent)
        );
    }

    #[test]
    fn completion_metadata_maps_usage_and_cached_tokens() {
        let event: WireEvent = serde_json::from_str(
            r#"{"type":"response.completed","response":{"model":"gpt-6-luna","service_tier":"default","usage":{"input_tokens":10,"output_tokens":4,"total_tokens":14,"input_tokens_details":{"cached_tokens":3}}}}"#,
        )
        .expect("completion event");
        let metadata = event.response.expect("metadata");
        let usage: CustomOpenAiUsage = metadata.usage.expect("usage").into();
        assert_eq!(metadata.model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(4));
        assert_eq!(usage.total_tokens, Some(14));
        assert_eq!(usage.cached_input_tokens, Some(3));
    }

    #[test]
    fn decoder_rejects_oversized_unterminated_record() {
        let mut decoder = SseDecoder::default();
        decoder.push(&vec![b'x'; MAX_EVENT_BYTES + 1]);
        assert_eq!(decoder.next_data(), Err(CustomOpenAiError::TooLarge));
    }

    #[test]
    fn maps_http_status_without_response_body() {
        assert_eq!(
            map_http_status(StatusCode::UNAUTHORIZED),
            CustomOpenAiError::Unauthorized
        );
        assert_eq!(
            map_http_status(StatusCode::FORBIDDEN),
            CustomOpenAiError::Forbidden
        );
        assert_eq!(
            map_http_status(StatusCode::TOO_MANY_REQUESTS),
            CustomOpenAiError::RateLimited
        );
        assert_eq!(
            map_http_status(StatusCode::BAD_GATEWAY),
            CustomOpenAiError::Http(502)
        );
    }

    #[tokio::test]
    async fn prewarm_socket_is_reused_for_first_model_request() {
        verify_first_request_after_prewarm(false).await;
    }

    #[tokio::test]
    async fn first_model_request_reconnects_after_prewarm_socket_is_closed() {
        verify_first_request_after_prewarm(true).await;
    }

    async fn verify_first_request_after_prewarm(close_after_head: bool) {
        let dir = crate::test_support::TestDir::new("prewarm-auth");
        let auth_path = dir.path().join("auth.json");
        std::fs::write(
            &auth_path,
            br#"{"openai":{"access":"synthetic-prewarm-token","expires":4102444800000,"accountId":"synthetic-account"}}"#,
        )
        .unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(AtomicU64::new(0));
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = tokio::spawn(pool_server(
            listener,
            accepted.clone(),
            observed.clone(),
            close_after_head,
        ));
        let config = CustomOpenAiConfig {
            endpoint: endpoint.clone(),
            auth_path: auth_path.clone(),
            model: CustomOpenAiModel::Luna6Low,
            ..Default::default()
        };
        let client = CustomOpenAiClient::new(config).unwrap();
        client.prewarm().await.unwrap();

        let reused = client
            .with_reused_transport(CustomOpenAiConfig {
                endpoint,
                auth_path,
                model: CustomOpenAiModel::SolHigh,
                ..Default::default()
            })
            .unwrap();
        reused.prewarm().await.unwrap();
        let probe = reused.prewarm_snapshot().unwrap();
        assert_eq!(probe.prewarm_state, "response_received");
        assert_eq!(probe.prewarm_skip, Some("recent_activity"));
        assert!(probe.prewarm_finished_ago_ms.is_some());
        assert_eq!(
            reused.respond(&prompt(), |_| {}).await.unwrap().text,
            "Synthetic answer"
        );
        let requests = observed.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("head /v1/responses "));
        assert!(!requests[0].contains("authorization:"));
        assert!(!requests[0].contains("chatgpt-account-id:"));
        assert_eq!(requests[1], "authorization: bearer synthetic-prewarm-token");
        assert_eq!(
            accepted.load(Ordering::Relaxed),
            if close_after_head { 2 } else { 1 }
        );
        server.abort();
    }
}
