use actix_web::{
    Error, HttpResponse,
    dev::{ServiceRequest, ServiceResponse},
    middleware::Next,
    web::Data,
};
use serde_json::json;

use super::{not_found, rate_limit::client_address};
use crate::key::{KeyStore, valid_format};

#[derive(Debug, PartialEq)]
enum Route<'a> {
    Public,
    MissingOrInvalid,
    ExtraSegment,
    Candidate(&'a [u8]),
}

fn classify(path: &str) -> Route<'_> {
    match path.strip_prefix("/mcp/") {
        None if path == "/mcp" => Route::MissingOrInvalid,
        None => Route::Public,
        Some(rest) if rest.contains('/') => Route::ExtraSegment,
        Some(rest) if valid_format(rest.as_bytes()) => Route::Candidate(rest.as_bytes()),
        Some(_) => Route::MissingOrInvalid,
    }
}

pub async fn key_auth(
    keys: Data<KeyStore>,
    req: ServiceRequest,
    next: Next<actix_web::body::BoxBody>,
) -> Result<ServiceResponse, Error> {
    match classify(req.path()) {
        Route::Public => return next.call(req).await,
        Route::ExtraSegment => return Ok(req.into_response(not_found())),
        Route::Candidate(key) if keys.verify(key) => return next.call(req).await,
        Route::Candidate(_) => tracing::warn!(client = ?client_address(&req), "key rejected"),
        Route::MissingOrInvalid => {}
    }
    Ok(req.into_response(
        HttpResponse::Unauthorized()
            .insert_header(("Cache-Control", "no-store"))
            .json(json!({"error":"unauthorized"})),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_path_table() {
        let key = "a-_".repeat(14) + "0";
        for (path, expected) in [
            ("/mcp", Route::MissingOrInvalid),
            ("/mcp/", Route::MissingOrInvalid),
            ("/mcp//", Route::ExtraSegment),
            ("/mcp/short", Route::MissingOrInvalid),
            (&format!("/mcp/{}!", &key[..42]), Route::MissingOrInvalid),
            (&format!("/mcp/{key}"), Route::Candidate(key.as_bytes())),
            (&format!("/mcp/{key}/"), Route::ExtraSegment),
            (&format!("/mcp/{key}/extra"), Route::ExtraSegment),
            ("/healthz", Route::Public),
            ("/mcpx", Route::Public),
            ("/", Route::Public),
        ] {
            assert_eq!(classify(path), expected);
        }
    }
}
