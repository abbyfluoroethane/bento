use std::io;

use crate::SpecError;

/// libvirt's numeric `VIR_ERR_NO_DOMAIN` value.
pub const ERR_NO_DOMAIN: i32 = 42;
/// libvirt's numeric `VIR_ERR_NO_NETWORK` value.
pub const ERR_NO_NETWORK: i32 = 43;
/// libvirt's numeric `VIR_ERR_OPERATION_INVALID` value. A shutdown or
/// destroy of a domain that is already off answers with it.
pub const ERR_OPERATION_INVALID: i32 = 55;

/// An error returned in a libvirt RPC reply.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("libvirt error {code}: {message}")]
pub struct LibvirtError {
    /// The `virErrorNumber` carried by the remote error record.
    pub code: i32,
    /// The human-readable message supplied by libvirt.
    pub message: String,
}

/// An error from the hypervisor layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("domain not found: {0}")]
    DomainNotFound(String),
    #[error("domain already exists: {0}")]
    DomainExists(String),
    #[error("domain {0} is not running")]
    NotRunning(String),
    #[error("{operation}")]
    Libvirt {
        operation: String,
        #[source]
        source: LibvirtError,
    },
    #[error("{operation}")]
    Io {
        operation: String,
        #[source]
        source: io::Error,
    },
    #[error("{operation}: protocol error: {message}")]
    Protocol { operation: String, message: String },
    #[error("invalid domain spec: {0}")]
    InvalidSpec(SpecError),
    #[error("invalid domain xml: {0}")]
    InvalidDomainXml(#[from] XmlError),
    /// A start failed and the cleanup that follows it failed too, so the
    /// domain may still exist.
    #[error("{start}; cleanup failed ({})", .cleanup.join("; "))]
    StartCleanupFailed {
        start: Box<Error>,
        cleanup: Vec<String>,
    },
    /// A hypervisor reached through another machine failed. Implementors
    /// outside this crate use it; the text is the remote failure.
    #[error("{0}")]
    Remote(String),
}

impl Error {
    /// Reports whether this error wraps a libvirt error with `code`.
    pub fn is_libvirt_code(&self, code: i32) -> bool {
        matches!(self, Self::Libvirt { source, .. } if source.code == code)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ApiError {
    #[error(transparent)]
    Libvirt(#[from] LibvirtError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{0}")]
    Protocol(String),
}

pub(crate) fn operation_error(operation: impl Into<String>, source: ApiError) -> Error {
    let operation = operation.into();
    match source {
        ApiError::Libvirt(source) => Error::Libvirt { operation, source },
        ApiError::Io(source) => Error::Io { operation, source },
        ApiError::Protocol(message) => Error::Protocol { operation, message },
    }
}

/// Why a domain XML document was refused. The messages are what an
/// operator reads in a log line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum XmlError {
    #[error("document has no root element")]
    NoRoot,
    #[error("document has more than one root element")]
    ManyRoots,
    #[error("root element is not domain")]
    RootNotDomain,
    #[error("domain xml missing {0}")]
    Missing(String),
    #[error("domain xml has unclosed {0}")]
    Unclosed(String),
    #[error("domain uuid: {0}")]
    Uuid(String),
    #[error("missing name")]
    MissingName,
    #[error("text outside the root element")]
    TextOutsideRoot,
    #[error("unclosed XML comment")]
    UnclosedComment,
    #[error("unclosed XML processing instruction")]
    UnclosedInstruction,
    #[error("invalid XML end tag")]
    InvalidEndTag,
    #[error("unexpected </{0}>")]
    UnexpectedEndTag(String),
    #[error("mismatched XML tags: <{open}> and </{close}>")]
    MismatchedTags { open: String, close: String },
    #[error("invalid XML element name {0:?}")]
    InvalidElementName(String),
    #[error("unclosed XML element <{0}>")]
    UnclosedElement(String),
    #[error("unclosed XML tag")]
    UnclosedTag,
    #[error("invalid XML attribute name {0:?}")]
    InvalidAttributeName(String),
    #[error("attribute {0} has no equals sign")]
    AttributeWithoutEquals(String),
    #[error("attribute {0} is not quoted")]
    AttributeNotQuoted(String),
    #[error("attribute {0} has no closing quote")]
    AttributeUnterminated(String),
    #[error("attribute {0} contains an unescaped <")]
    AttributeContainsMarkup(String),
    #[error("text contains ]]> outside CDATA")]
    CdataEnd,
    #[error("unclosed XML entity")]
    UnclosedEntity,
    #[error("invalid XML entity &{0};")]
    InvalidEntity(String),
    #[error("invalid XML code point &{0};")]
    InvalidCodePoint(String),
    #[error("unknown XML entity &{0};")]
    UnknownEntity(String),
}
