//! Errors.
//!
//! Functions return `anyhow::Result`. A failure the user caused, or can act
//! on, is a [`Refusal`]: it carries the HTTP status and the exact message to
//! show. Anything else is a fault, which the API logs and answers with 500.

pub use anyhow::{Context, Result, anyhow, bail};

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct Refusal {
    pub status: u16,
    pub message: String,
    /// Set when the refused thing becomes possible after a wait.
    pub cooldown_seconds: Option<u64>,
}

pub fn refuse(status: u16, message: impl Into<String>) -> anyhow::Error {
    Refusal { status, message: message.into(), cooldown_seconds: None }.into()
}

pub fn not_found() -> anyhow::Error {
    refuse(404, "not found")
}
