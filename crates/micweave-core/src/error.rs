use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid audio format: {0}")]
    InvalidFormat(String),
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    #[error("audio device error: {0}")]
    Device(String),
    #[error("codec error: {0}")]
    Codec(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("aec error: {0}")]
    Aec(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("ring buffer is full")]
    BufferFull,
    #[error("ring buffer is empty")]
    BufferEmpty,
    #[error("operation timed out")]
    Timeout,
    #[error("authentication failed")]
    AuthenticationFailed,
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Error::Io(value.to_string())
    }
}

impl From<toml::de::Error> for Error {
    fn from(value: toml::de::Error) -> Self {
        Error::InvalidConfig(value.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Error::InvalidConfig(value.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;
