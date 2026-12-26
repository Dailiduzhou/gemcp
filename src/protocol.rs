//! One length-prefixed JSON request and response per Unix connection.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const VERSION: u64 = 1;
pub const MAX_CONNECTIONS: usize = 8;

/// Bound human-readable output independently of the JSON frame limit.
pub fn truncate_text(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    let mut end = text.floor_char_boundary(limit);
    loop {
        let suffix = format!("\n[truncated: {} bytes omitted]", text.len() - end);
        if end + suffix.len() <= limit {
            text.truncate(end);
            text.push_str(&suffix);
            return true;
        }
        if end == 0 {
            text.clear();
            return true;
        }
        end = text.floor_char_boundary(limit.saturating_sub(suffix.len()));
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Request {
    pub v: u64,
    pub id: String,
    pub op: String,
    pub args: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    UnsupportedVersion,
    TooLarge,
    UnknownOp,
    Unavailable,
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::UnsupportedVersion => "unsupported_version",
            Self::TooLarge => "too_large",
            Self::UnknownOp => "unknown_op",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::BadRequest => "invalid worker request",
            Self::UnsupportedVersion => "unsupported protocol version",
            Self::TooLarge => "frame exceeds size limit",
            Self::UnknownOp => "unknown worker operation",
            Self::Unavailable => "sandbox quarantined: isolation check failed",
            Self::Internal => "internal worker error",
        }
    }
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("frame I/O failed")]
    Io(#[from] std::io::Error),
    #[error("frame exceeds size limit")]
    TooLarge,
    #[error("invalid protocol message")]
    Invalid { code: ErrorCode, id: Option<String> },
}

impl ProtocolError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Io(_) => ErrorCode::BadRequest,
            Self::TooLarge => ErrorCode::TooLarge,
            Self::Invalid { code, .. } => *code,
        }
    }

    pub fn into_response(self) -> Response {
        let code = self.code();
        let id = match self {
            Self::Invalid { id, .. } => id,
            _ => None,
        };
        Response::failure(id, code)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub v: u64,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub id: Option<String>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
}

impl Response {
    pub fn success(id: String, result: Value) -> Self {
        Self {
            v: VERSION,
            id: Some(id),
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(id: Option<String>, code: ErrorCode) -> Self {
        Self {
            v: VERSION,
            id,
            ok: false,
            result: None,
            error: Some(Failure {
                code,
                message: code.message().into(),
            }),
        }
    }
}

fn invalid() -> ProtocolError {
    ProtocolError::Invalid {
        code: ErrorCode::BadRequest,
        id: None,
    }
}

fn check_length(n: usize, max: usize) -> Result<(), ProtocolError> {
    if n == 0 {
        Err(invalid())
    } else if n > max.min(MAX_FRAME_BYTES) {
        Err(ProtocolError::TooLarge)
    } else {
        Ok(())
    }
}

pub fn encode(request: &Request) -> Result<Vec<u8>, ProtocolError> {
    let bytes = serde_json::to_vec(request).map_err(|_| invalid())?;
    check_length(bytes.len(), MAX_FRAME_BYTES)?;
    Ok(bytes)
}

pub async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
    max: usize,
) -> Result<Vec<u8>, ProtocolError> {
    let mut prefix = [0; 4];
    reader.read_exact(&mut prefix).await?;
    let len = u32::from_be_bytes(prefix) as usize;
    check_length(len, max)?;
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok(bytes)
}

pub async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
) -> Result<(), ProtocolError> {
    check_length(bytes.len(), MAX_FRAME_BYTES)?;
    let len = u32::try_from(bytes.len()).map_err(|_| ProtocolError::TooLarge)?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(bytes).await?;
    Ok(())
}

pub fn decode_request(bytes: &[u8]) -> Result<Request, ProtocolError> {
    check_length(bytes.len(), MAX_FRAME_BYTES)?;
    let Value::Object(mut body) = serde_json::from_slice(bytes).map_err(|_| invalid())? else {
        return Err(invalid());
    };
    let id = match body.remove("id") {
        Some(Value::String(s)) => Some(s),
        _ => None,
    };
    let v = match body.get("v").and_then(Value::as_u64) {
        Some(VERSION) => VERSION,
        version => {
            let code = if version.is_some() {
                ErrorCode::UnsupportedVersion
            } else {
                ErrorCode::BadRequest
            };
            return Err(ProtocolError::Invalid { code, id });
        }
    };
    let id = id.ok_or_else(invalid)?;
    match (body.remove("op"), body.remove("args")) {
        (Some(Value::String(op)), Some(args @ Value::Object(_))) if id.chars().count() <= 64 => {
            Ok(Request { v, id, op, args })
        }
        _ => Err(ProtocolError::Invalid {
            code: ErrorCode::BadRequest,
            id: Some(id),
        }),
    }
}

pub fn decode_response(bytes: &[u8]) -> Result<Response, ProtocolError> {
    check_length(bytes.len(), MAX_FRAME_BYTES)?;
    let response: Response = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if response.v != VERSION {
        return Err(ProtocolError::Invalid {
            code: ErrorCode::UnsupportedVersion,
            id: response.id,
        });
    }
    match (&response.result, &response.error, response.ok) {
        (Some(Value::Object(_)), None, true) if response.id.is_some() => Ok(response),
        (None, Some(_), false) => Ok(response),
        _ => Err(invalid()),
    }
}
