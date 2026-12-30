//! One supervised `json-stdio/v1` exchange for a packaged tool (#1589).
//!
//! The scheduler owns the call, selected mode and contracts. Only the
//! arguments come from a proposal. The supervisor must close stdin after
//! writing the request, cap stdout while draining it to EOF and keep stderr
//! separate. Neither a response nor its absence proves anything about effects.

use std::fmt;
use std::process::ExitStatus;

use serde::Serialize;
use serde_json::Value;
use verona_model::id::OperationId;
use verona_types::ByteSize;
use verona_types::resource::{ResourceLabel, ResourceName};

use crate::validate::{
    NativeJsonError, NativeSchema, NativeSchemaError, SchemaBoundary, decode_native_json,
};

const VERSION: u8 = 1;

/// Each protocol document, including its envelope and any surrounding
/// whitespace, must fit within this limit.
pub const DOCUMENT_LIMIT: ByteSize = ByteSize::from_mib(1);

/// Rejection before launch. These failures cannot start an exchange.
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    /// A mode needs one argument and one successful-result contract.
    #[error("wrong native contract boundary for the packaged tool")]
    Boundary,
    /// The proposed value failed strict validation.
    #[error(transparent)]
    Arguments(#[from] NativeSchemaError),
    /// The encoded envelope does not fit.
    #[error("packaged tool request exceeds the byte limit")]
    TooLarge,
    /// The host could not encode a request.
    #[error("cannot encode the packaged tool request")]
    Encode(#[from] serde_json::Error),
}

/// A failure after launch. The helper may already have made changes, so
/// these errors never request a retry or imply that effects were rolled back.
#[derive(Debug, thiserror::Error)]
pub enum ExchangeError {
    /// The process did not exit successfully. Ignore even valid stdout.
    #[error("the packaged tool did not exit successfully")]
    Execution,
    /// The response was malformed, had duplicate members or exceeded a limit.
    #[error("invalid packaged tool response")]
    Document(#[from] NativeJsonError),
    /// The response had an unexpected shape or tag.
    #[error("expected a closed packaged tool success or error response")]
    Envelope,
    /// Unsupported or absent protocol version.
    #[error("expected packaged tool protocol version 1")]
    Version,
    /// Wrong or missing correlation.
    #[error("the packaged tool response does not identify this operation")]
    Call,
    /// A domain failure needs a bounded, usable explanation.
    #[error("invalid packaged tool domain error")]
    Domain,
    /// An alleged success did not meet this mode's result contract.
    #[error(transparent)]
    Output(#[from] NativeSchemaError),
}

/// A checked success or an explicit rejection by the helper. The host
/// treats both payloads as untrusted and records effect certainty separately.
pub enum Response {
    /// The exact value, including a string or explicit null when declared.
    Success(Value),
    /// A repairable error reported by the helper.
    Domain(DomainError),
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Success(_) => "Success(..)",
            Self::Domain(_) => "Domain(..)",
        })
    }
}

/// Untrusted failure data. An optional pointer refers to the supplied
/// arguments and a manual must be the mode's own bound manual.
pub struct DomainError {
    code: ResourceName,
    message: String,
    argument: Option<String>,
    manual: Option<ResourceLabel>,
}

impl fmt::Debug for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DomainError(..)")
    }
}

impl DomainError {
    /// A lowercase name of up to 64 ASCII bytes.
    #[must_use]
    pub fn code(&self) -> &str {
        self.code.as_str()
    }

    /// The untrusted explanation, for redaction before any presentation.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// An RFC 6901 pointer to an argument, if supplied.
    #[must_use]
    pub fn argument(&self) -> Option<&str> {
        self.argument.as_deref()
    }

    /// A reference to the bound manual. It confers no access.
    #[must_use]
    pub const fn manual(&self) -> Option<&ResourceLabel> {
        self.manual.as_ref()
    }

    fn parse(value: Value, arguments: &Value, manual: Option<&ResourceLabel>) -> Option<Self> {
        let Value::Object(mut fields) = value else {
            return None;
        };
        let Value::String(code) = fields.remove("code")? else {
            return None;
        };
        let Value::String(message) = fields.remove("message")? else {
            return None;
        };
        if code.len() > 64
            || message.len() > 4096
            || message.trim().is_empty()
            || message
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        {
            return None;
        }
        // All malformed fields produce one payload-free protocol failure.
        let code = ResourceName::new(code).ok()?;
        let argument = match fields.remove("argument") {
            None => None,
            Some(Value::String(pointer)) if argument_pointer(&pointer, arguments) => Some(pointer),
            Some(_) => return None,
        };
        let manual = match fields.remove("manual") {
            None => None,
            Some(Value::String(label)) if label.len() <= 1024 && label == manual?.to_string() => {
                manual.cloned()
            }
            Some(_) => return None,
        };
        fields.is_empty().then_some(Self {
            code,
            message,
            argument,
            manual,
        })
    }
}

fn argument_pointer(pointer: &str, arguments: &Value) -> bool {
    // Value::pointer resolves tokens but accepts an unescaped tilde.
    pointer.len() <= 1024
        && !pointer.chars().any(char::is_control)
        && pointer
            .split('~')
            .skip(1)
            .all(|tail| tail.starts_with(['0', '1']))
        && arguments.pointer(pointer).is_some()
}

#[derive(Serialize)]
struct Request<'a> {
    version: u8,
    call: OperationId,
    mode: &'a ResourceName,
    arguments: &'a Value,
}

/// One validated, correlated call. Completing it consumes the exchange.
/// Neither the request nor the returned value is a diagnostic.
pub struct Exchange<'a> {
    request: Vec<u8>,
    call: OperationId,
    arguments: &'a Value,
    success: &'a NativeSchema,
    manual: Option<&'a ResourceLabel>,
}

impl fmt::Debug for Exchange<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exchange")
            .field("call", &self.call)
            .finish_non_exhaustive()
    }
}

impl<'a> Exchange<'a> {
    /// Validate the final authorized arguments and encode the host envelope.
    ///
    /// # Errors
    ///
    /// Reject incompatible contracts, invalid arguments or an envelope
    /// that cannot be encoded within [`DOCUMENT_LIMIT`].
    pub fn new(
        call: OperationId,
        mode: &ResourceName,
        input: &NativeSchema,
        success: &'a NativeSchema,
        manual: Option<&'a ResourceLabel>,
        arguments: &'a Value,
    ) -> Result<Self, RequestError> {
        if input.boundary() != SchemaBoundary::Arguments
            || success.boundary() != SchemaBoundary::Success
        {
            return Err(RequestError::Boundary);
        }
        input.validate(arguments)?;
        if ByteSize::from_len(mode.as_str().len()) > DOCUMENT_LIMIT {
            return Err(RequestError::TooLarge);
        }
        let request = serde_json::to_vec(&Request {
            version: VERSION,
            call,
            mode,
            arguments,
        })?;
        if ByteSize::from_len(request.len()) > DOCUMENT_LIMIT {
            return Err(RequestError::TooLarge);
        }
        Ok(Self {
            request,
            call,
            arguments,
            success,
            manual,
        })
    }

    /// The complete bytes to send before closing stdin.
    #[must_use]
    pub fn request(&self) -> &[u8] {
        &self.request
    }

    /// Accept a single correlated response after observing EOF and process
    /// termination. Interruptions and incomplete streams stay with the supervisor.
    ///
    /// # Errors
    ///
    /// Return [`ExchangeError`] for a failed exit, invalid protocol or
    /// invalid success. All such failures are after a possible external effect.
    pub fn finish(self, exit: ExitStatus, stdout: &[u8]) -> Result<Response, ExchangeError> {
        if !exit.success() {
            return Err(ExchangeError::Execution);
        }
        let Value::Object(mut fields) = decode_native_json(stdout, DOCUMENT_LIMIT)? else {
            return Err(ExchangeError::Envelope);
        };
        if fields.get("version").and_then(Value::as_u64) != Some(u64::from(VERSION)) {
            return Err(ExchangeError::Version);
        }
        if fields.get("call").and_then(Value::as_str) != Some(self.call.to_string().as_str()) {
            return Err(ExchangeError::Call);
        }
        if fields.len() != 4 {
            return Err(ExchangeError::Envelope);
        }
        match fields.get("status").and_then(Value::as_str) {
            Some("ok") => {
                let value = fields.remove("value").ok_or(ExchangeError::Envelope)?;
                self.success.validate(&value)?;
                Ok(Response::Success(value))
            }
            Some("error") => {
                let error = fields.remove("error").ok_or(ExchangeError::Envelope)?;
                DomainError::parse(error, self.arguments, self.manual)
                    .map(Response::Domain)
                    .ok_or(ExchangeError::Domain)
            }
            _ => Err(ExchangeError::Envelope),
        }
    }
}
