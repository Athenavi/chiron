//! Error categories returned by the Chiron client layer.

use std::fmt;

/// Fine-grained category of a transport failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// A request, or reading its response body, exceeded the configured timeout.
    Timeout,
    /// A connection to the gateway could not be established.
    Connect,
    /// The request could not be sent, or the response headers could not be read.
    Request,
    /// Reading the response body failed after the response headers arrived.
    Body,
}

impl fmt::Display for TransportErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Timeout => "timeout",
            Self::Connect => "connect",
            Self::Request => "request",
            Self::Body => "body",
        })
    }
}

/// Errors returned by the Chiron client layer.
///
/// Variants are stable, observable categories: callers can match on them without parsing
/// messages. Text carried by an error is locally generated or derived from a redacted and
/// truncated server message. Response bodies, session tokens and passwords are never
/// included verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The client configuration is invalid, or the local transport could not be built.
    Config(String),
    /// The exchange failed before a complete, usable HTTP response was received.
    Transport {
        /// Fine-grained transport category.
        kind: TransportErrorKind,
        /// Redacted, human-readable description.
        message: String,
    },
    /// The gateway answered with a non-success HTTP status.
    HttpStatus {
        /// HTTP status code.
        status: u16,
        /// Machine-readable error code from the gateway error body, when present and well formed.
        code: Option<String>,
        /// Redacted and truncated server message, when available.
        message: Option<String>,
    },
    /// A buffered response body or SSE event exceeded the configured size limit.
    ResponseTooLarge {
        /// The configured limit in bytes.
        limit: usize,
    },
    /// The gateway returned a success status with a body that does not match the contract.
    InvalidResponse(String),
    /// Authentication is missing, rejected, or no longer valid.
    Unauthenticated(String),
    /// The operation is unavailable in this environment (for example, a browser build
    /// without the Fetch API or a readable response stream).
    Unsupported(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(message) => write!(f, "client configuration error: {message}"),
            Self::Transport { kind, message } => write!(f, "transport error ({kind}): {message}"),
            Self::HttpStatus {
                status,
                code,
                message,
            } => {
                write!(f, "gateway returned HTTP {status}")?;
                if let Some(code) = code {
                    write!(f, " [{code}]")?;
                }
                if let Some(message) = message {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
            Self::ResponseTooLarge { limit } => {
                write!(f, "response exceeds the configured limit of {limit} bytes")
            }
            Self::InvalidResponse(message) => write!(f, "invalid gateway response: {message}"),
            Self::Unauthenticated(message) => write!(f, "not authenticated: {message}"),
            Self::Unsupported(message) => write!(f, "unsupported operation: {message}"),
        }
    }
}

impl std::error::Error for ClientError {}
