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
    json!({"ok":true,"text":text,"structured":structured})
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
