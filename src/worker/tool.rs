use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Error {
    InvalidArguments,
    Busy,
    Quarantined,
    UnknownJob,
    InvalidUrl,
    BlockedTarget,
    FetchFailed,
    Timeout,
    HttpStatus,
    UnsupportedContentType,
    UnsupportedEncoding,
    OutsideWorkspace,
    NotFound,
    IsDirectory,
    NotRegularFile,
    BinaryFile,
    AlreadyExists,
    NoMatch,
    AmbiguousMatch,
    Overlap,
    InvalidRegex,
    TooLarge,
    Conflict,
    Internal,
}
use Error::*;
pub(super) type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(super) fn details(self) -> (&'static str, &'static str) {
        match self {
            Busy => ("busy", "too many running commands"),
            Quarantined => ("quarantined", "worker isolation check failed"),
            UnknownJob => ("unknown_job", "unknown or expired job"),
            InvalidUrl => ("invalid_url", "invalid or unsupported URL"),
            BlockedTarget => ("blocked_target", "target address is not public"),
            FetchFailed => ("fetch_failed", "web request failed"),
            Timeout => ("timeout", "web request timed out"),
            HttpStatus => ("http_status", "upstream returned an error status"),
            UnsupportedContentType => (
                "unsupported_content_type",
                "unsupported response content type",
            ),
            UnsupportedEncoding => ("unsupported_encoding", "unsupported content encoding"),
            InvalidArguments => ("invalid_arguments", "invalid tool arguments"),
            OutsideWorkspace => ("outside_workspace", "path is outside the workspace"),
            NotFound => ("not_found", "file or directory not found"),
            IsDirectory => ("is_directory", "path is a directory"),
            NotRegularFile => ("not_regular_file", "unsupported file type or link"),
            BinaryFile => ("binary_file", "file is not text"),
            AlreadyExists => ("already_exists", "file already exists"),
            NoMatch => ("no_match", "original text not found"),
            AmbiguousMatch => ("ambiguous_match", "original text occurs more than once"),
            Overlap => ("overlap", "edits overlap"),
            InvalidRegex => ("invalid_regex", "invalid or oversized regular expression"),
            TooLarge => ("too_large", "input exceeds size limit"),
            Conflict => ("conflict", "file changed since it was read"),
            Internal => ("internal", "workspace operation failed"),
        }
    }

    pub(super) fn response(self) -> Value {
        let (code, message) = self.details();
        json!({"ok":false,"error":{"code":code,"message":message}})
    }
}

pub(super) fn success(text: String, structured: Value) -> Value {
    Value::Object(serde_json::Map::from_iter([
        ("ok".into(), Value::Bool(true)),
        ("text".into(), Value::String(text)),
        ("structured".into(), structured),
    ]))
}

// Consume the shared field before strict per-tool deserialization.
pub(super) fn output_budget(args: &mut Value, default: usize) -> Result<usize> {
    match args
        .as_object_mut()
        .ok_or(InvalidArguments)?
        .remove("max_output_bytes")
    {
        Some(value) => value
            .as_u64()
            .map(crate::config::clamp_output_bytes)
            .ok_or(InvalidArguments),
        None => Ok(default),
    }
}

pub(super) fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T> {
    // Optional fields cannot be null. Also reject positional arrays, which
    // serde can otherwise deserialize as structs (e.g. an edit pair).
    if args.as_object().is_none_or(|o| {
        o.values().any(|v| {
            v.is_null()
                || v.as_array()
                    .is_some_and(|items| items.iter().any(|item| !item.is_object()))
        })
    }) {
        return Err(InvalidArguments);
    }
    serde_json::from_value(args).map_err(|_| InvalidArguments)
}

#[test]
fn output_budget_requires_unsigned_integers_and_clamps_before_narrowing() {
    assert_eq!(output_budget(&mut json!({}), 4096), Ok(4096));
    for invalid in [
        Value::Null,
        json!(-1),
        json!(1.0),
        json!("1024"),
        json!(true),
    ] {
        assert_eq!(
            output_budget(&mut json!({"max_output_bytes":invalid}), 4096),
            Err(InvalidArguments)
        );
    }
    for (value, expected) in [
        (0, 1024),
        (1024, 1024),
        (8193, 8193),
        (1_048_576, 1_048_576),
        (u64::MAX, 1_048_576),
    ] {
        let mut args = json!({"max_output_bytes":value,"path":"."});
        assert_eq!(output_budget(&mut args, 4096), Ok(expected));
        assert_eq!(args, json!({"path":"."}));
    }
}
