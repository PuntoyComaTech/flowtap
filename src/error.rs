//! Typed errors. Every error says whether credits may have been spent (`charged`) and what
//! the caller should do next (`next_action`), so a daemon can decide without parsing text.

use serde::Serialize;

/// Whether a failed operation may have spent Flow credits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Charged {
    /// Nothing billable reached Flow, or Flow refused it before accepting.
    No,
    /// The billable request left this process; Flow may have accepted and billed it.
    Maybe,
}

/// What a caller should do after an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NextAction {
    /// Safe to call again as is.
    Retry,
    /// Wait (rate limit, refusal window) and retry later.
    Wait,
    /// Do not resend: check the job (`flowtap job status`) or the project in Flow first.
    Reconcile,
    /// Fix the input or the configuration.
    FixInput,
    /// A human must act (sign in, accept upload terms, capture a request shape).
    Owner,
    /// Nothing to do; the condition is final.
    None,
}

/// All flowtap errors.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no usable Google session: {0}")]
    NoSession(String),
    #[error("Google session expired or signed out: {0}")]
    SessionExpired(String),
    #[error("the owner must act: {0}")]
    NeedsOwner(String),
    #[error("Flow's upload terms are not accepted in flowtap's profile: {0}")]
    UploadTermsRequired(String),
    #[error("Flow refused the request as unusual activity (reCAPTCHA/WAF): {detail}")]
    Captcha { detail: String, charged: Charged },
    #[error("not enough credits: need {needed:?}, balance {balance:?}")]
    InsufficientCredits {
        needed: Option<u32>,
        balance: Option<u32>,
    },
    #[error("rate limited by Flow: {detail}")]
    RateLimited { detail: String, retry_after_s: u64 },
    #[error("Flow refused the content: {0}")]
    PolicyRefusal(String),
    #[error("timed out: {detail}")]
    Timeout { detail: String, charged: Charged },
    #[error("spend cap: {0}")]
    SpendCap(String),
    #[error("another generation is running: {0}")]
    Busy(String),
    #[error("request shape for {rpc} is not verified: {hint}")]
    UnverifiedShape { rpc: String, hint: String },
    #[error("outcome unknown, not resent: {detail}")]
    Indeterminate { detail: String },
    #[error("Flow rejected the request (code {code:?}, reasons {reasons:?}): {detail}")]
    Rejected {
        code: Option<i64>,
        reasons: Vec<String>,
        detail: String,
        charged: Charged,
    },
    #[error("the generation failed in Flow: {0}")]
    GenerationFailed(String),
    #[error("Flow's wire format changed: {0}")]
    WireFormat(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("browser: {0}")]
    Browser(String),
    #[error("UI automation: {0}")]
    Ui(String),
    #[error("cookie store: {0}")]
    CookieStore(String),
    #[error("secret service: {0}")]
    Keyring(String),
    #[error("ledger: {0}")]
    Ledger(String),
    #[error("network: {detail}")]
    Network { detail: String, charged: Charged },
    #[error("config: {0}")]
    Config(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Ledger(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::WireFormat(format!("json: {e}"))
    }
}

/// Result alias.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// Stable machine name of the error kind.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Error::NoSession(_) => "no_session",
            Error::SessionExpired(_) => "session_expired",
            Error::NeedsOwner(_) => "needs_owner",
            Error::UploadTermsRequired(_) => "upload_terms_required",
            Error::Captcha { .. } => "captcha",
            Error::InsufficientCredits { .. } => "insufficient_credits",
            Error::RateLimited { .. } => "rate_limited",
            Error::PolicyRefusal(_) => "policy_refusal",
            Error::Timeout { .. } => "timeout",
            Error::SpendCap(_) => "spend_cap",
            Error::Busy(_) => "busy",
            Error::UnverifiedShape { .. } => "unverified_shape",
            Error::Indeterminate { .. } => "indeterminate",
            Error::Rejected { .. } => "rejected",
            Error::GenerationFailed(_) => "generation_failed",
            Error::WireFormat(_) => "wire_format",
            Error::NotFound(_) => "not_found",
            Error::InvalidInput(_) => "invalid_input",
            Error::Unsupported(_) => "unsupported",
            Error::Browser(_) => "browser",
            Error::Ui(_) => "ui",
            Error::CookieStore(_) => "cookie_store",
            Error::Keyring(_) => "keyring",
            Error::Ledger(_) => "ledger",
            Error::Network { .. } => "network",
            Error::Config(_) => "config",
            Error::Io(_) => "io",
        }
    }

    /// Whether credits may have been spent.
    #[must_use]
    pub fn charged(&self) -> Charged {
        match self {
            Error::Captcha { charged, .. }
            | Error::Timeout { charged, .. }
            | Error::Rejected { charged, .. }
            | Error::Network { charged, .. } => *charged,
            Error::Indeterminate { .. } | Error::WireFormat(_) | Error::GenerationFailed(_) => {
                Charged::Maybe
            }
            _ => Charged::No,
        }
    }

    /// What to do next.
    #[must_use]
    pub fn next_action(&self) -> NextAction {
        if self.charged() == Charged::Maybe {
            return NextAction::Reconcile;
        }
        match self {
            Error::NoSession(_)
            | Error::SessionExpired(_)
            | Error::NeedsOwner(_)
            | Error::UploadTermsRequired(_)
            | Error::UnverifiedShape { .. } => NextAction::Owner,
            Error::Captcha { .. } | Error::RateLimited { .. } | Error::Busy(_) => NextAction::Wait,
            // InsufficientCredits and SpendCap: nothing to do until the owner tops up or the
            // day turns; they fall to the default below.
            Error::PolicyRefusal(_)
            | Error::InvalidInput(_)
            | Error::Unsupported(_)
            | Error::NotFound(_)
            | Error::Config(_) => NextAction::FixInput,
            Error::Network { .. } | Error::Browser(_) | Error::Timeout { .. } => NextAction::Retry,
            _ => NextAction::None,
        }
    }

    /// Process exit code for the CLI.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::InvalidInput(_) | Error::Config(_) | Error::Unsupported(_) => 2,
            Error::NoSession(_) | Error::SessionExpired(_) => 10,
            Error::NeedsOwner(_)
            | Error::UploadTermsRequired(_)
            | Error::UnverifiedShape { .. } => 11,
            Error::Captcha { .. } => 12,
            Error::RateLimited { .. } => 13,
            Error::InsufficientCredits { .. } => 14,
            Error::SpendCap(_) => 15,
            Error::Busy(_) => 16,
            Error::PolicyRefusal(_) => 17,
            Error::Timeout { .. } => 18,
            Error::Indeterminate { .. } => 19,
            Error::Rejected { .. } | Error::GenerationFailed(_) => 20,
            Error::NotFound(_) => 21,
            Error::WireFormat(_) => 22,
            _ => 1,
        }
    }

    /// A JSON view for CLI `--json` and MCP results. The message is redacted.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": false,
            "error": {
                "kind": self.kind(),
                "message": crate::redact::redact(&self.to_string()),
                "charged": self.charged(),
                "next_action": self.next_action(),
            }
        })
    }
}
