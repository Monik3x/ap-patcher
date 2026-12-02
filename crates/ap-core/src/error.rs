use thiserror::Error;

/// Structured error type with diagnostic codes matching the patcher's recovery & reporting model.
#[derive(Debug, Error)]
pub enum PatchError {
    #[error("[AP-IO] I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("[AP-JSON] JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("[AP-ZIP] Archive error: {0}")]
    Zip(#[from] zip::result::ZipError),

    #[error("[AP-NETWORK] Network error: {0}")]
    Network(String),

    #[error("[AP-CHECKSUM] Checksum mismatch for {target}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        target: String,
        expected: String,
        actual: String,
    },

    #[error("[AP-BINARY] Binary format error: {0}")]
    Format(String),

    #[error("[AP-CRYPTO] Cryptography error: {0}")]
    Crypto(String),

    #[error("[AP-CATALOG] Catalog validation error: {0}")]
    Catalog(String),

    #[error("[AP-VERSION] Unsupported version or missing capability: {0}")]
    Unsupported(String),

    #[error("[AP-CONTENT] Required game content missing: {0}")]
    MissingContent(String),

    #[error("[AP-RECOVERY] Recovery error: {0}")]
    Recovery(String),

    #[error("[AP-MOD] Mod configuration or application error: {0}")]
    Mod(String),

    #[error("[AP-NEWS] News cache error: {0}")]
    News(String),

    #[error("[AP-SETTINGS] Settings error: {0}")]
    Settings(String),
}

impl PatchError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "AP-IO",
            Self::Json(_) => "AP-JSON",
            Self::Zip(_) => "AP-ZIP",
            Self::Network(_) => "AP-NETWORK",
            Self::ChecksumMismatch { .. } => "AP-CHECKSUM",
            Self::Format(_) => "AP-BINARY",
            Self::Crypto(_) => "AP-CRYPTO",
            Self::Catalog(_) => "AP-CATALOG",
            Self::Unsupported(_) => "AP-VERSION",
            Self::MissingContent(_) => "AP-CONTENT",
            Self::Recovery(_) => "AP-RECOVERY",
            Self::Mod(_) => "AP-MOD",
            Self::News(_) => "AP-NEWS",
            Self::Settings(_) => "AP-SETTINGS",
        }
    }
}

pub type Result<T> = std::result::Result<T, PatchError>;
