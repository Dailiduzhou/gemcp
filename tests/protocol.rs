#[path = "../src/protocol.rs"]
pub mod protocol;

use protocol::*;
use serde_json::json;

#[tokio::test]
async fn framed_request_and_response_round_trip() {
    let request = Request {
        v: VERSION,
        id: "test".into(),
        op: "ping".into(),
        args: json!({"nested": [1,2,3]}),
    };
    let payload = encode(&request).unwrap();
    let mut wire = Vec::new();
    write_frame(&mut wire, &payload).await.unwrap();
    assert_eq!(wire[..4], (payload.len() as u32).to_be_bytes());
    let response = Response::success(request.id.clone(), json!({"text":"pong"}));
    write_frame(&mut wire, &serde_json::to_vec(&response).unwrap())
        .await
        .unwrap();
    let mut reader = wire.as_slice();
    let first = read_frame(&mut reader, MAX_FRAME_BYTES).await.unwrap();
    assert_eq!(decode_request(&first).unwrap(), request);
    let second = read_frame(&mut reader, MAX_FRAME_BYTES).await.unwrap();
    let decoded = decode_response(&second).unwrap();
    assert_eq!(decoded.id.as_deref(), Some("test"));
    assert!(decoded.ok);
    assert_eq!(decoded.result.unwrap(), json!({"text":"pong"}));
    assert!(reader.is_empty());
}

#[tokio::test]
async fn four_mib_frame_limit_covers_gateway_and_worker_budgets() {
    const MIB: usize = 1024 * 1024;
    assert_eq!(MAX_FRAME_BYTES, 4 * MIB);
    // The HTTP body limit is applied to JSON that is already escaped.
    let request = Request {
        v: VERSION,
        id: "a".repeat(32),
        op: "write_file".into(),
        args: json!({"path":"file","mode":"create","content":"\n".repeat(MIB / 2),"max_output_bytes":MIB}),
    };
    let encoded = encode(&request).unwrap();
    assert!(encoded.len() > MIB);
    assert_eq!(decode_request(&encoded).unwrap(), request);
    let response = Response::success(
        request.id,
        json!({
            "ok":true,"text":"t".repeat(MIB),"structured":{"output":"x".repeat(2 * MIB - 13)}
        }),
    );
    let bytes = serde_json::to_vec(&response).unwrap();
    assert!(decode_response(&bytes).unwrap().ok);

    let prefix = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
    let err = read_frame(&mut prefix.as_slice(), usize::MAX)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::TooLarge);
    let oversized = vec![0; MAX_FRAME_BYTES + 1];
    let mut wire = Vec::new();
    let err = write_frame(&mut wire, &oversized).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::TooLarge);
    assert!(wire.is_empty());
    assert_eq!(
        decode_response(&oversized).unwrap_err().code(),
        ErrorCode::TooLarge
    );
}

#[tokio::test]
async fn length_is_checked_before_reading_the_body() {
    let error = read_frame(&mut &[0, 0, 0, 0][..], MAX_FRAME_BYTES)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::BadRequest);
    let mut wire = &[0, 0, 0, 4, 1, 2, 3, 4][..];
    let error = read_frame(&mut wire, 3).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::TooLarge);
    assert_eq!(wire, &[1, 2, 3, 4]);
    let error = read_frame(&mut &[0xff; 4][..], usize::MAX)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::TooLarge);
    let error = read_frame(&mut &[0, 0, 0, 3, 42][..], 3).await.unwrap_err();
    assert!(matches!(error, ProtocolError::Io(_)));
    assert_eq!(error.code(), ErrorCode::BadRequest);
}

#[test]
fn invalid_requests_preserve_readable_ids_and_use_static_messages() {
    for bytes in [
        &[0xff][..],
        b"{",
        br#"{"v":1,"op":"ping","args":{}}"#,
        b"null",
    ] {
        let response = decode_request(bytes).unwrap_err().into_response();
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["error"]["code"], "bad_request");
        assert_eq!(value.get("id"), Some(&serde_json::Value::Null));
        assert_eq!(value["ok"], false);
        assert!(value.get("result").is_none());
    }
    for (v, id, args, code) in [
        (json!(2), "req".into(), json!({}), "unsupported_version"),
        (json!("1"), "req".into(), json!({}), "bad_request"),
        (json!(1), "界".repeat(65), json!({}), "bad_request"),
        (json!(1), "req".into(), json!([]), "bad_request"),
    ] {
        let bytes = serde_json::to_vec(&json!({"id":id,"v":v,"op":"secret","args":args})).unwrap();
        let response = decode_request(&bytes).unwrap_err().into_response();
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["id"], id);
        assert_eq!(value["error"]["code"], code);
        assert!(!value.to_string().contains("secret"));
        let decoded = decode_response(&serde_json::to_vec(&response).unwrap()).unwrap();
        assert!(!decoded.ok);
    }
}

#[test]
fn mismatched_or_ambiguous_responses_are_invalid() {
    for body in [
        json!({"v":2,"id":"x","ok":true,"result":{}}),
        json!({"v":1,"ok":false,"error":{"code":"internal","message":"x"}}),
        json!({"v":1,"id":"x","ok":true,"result":{},"error":{"code":"internal","message":"x"}}),
        json!({"v":1,"id":"x","ok":false,"result":{}}),
        json!({"v":1,"id":null,"ok":true,"result":{}}),
        json!({"v":1,"id":"x","ok":true,"result":"pong"}),
    ] {
        assert!(decode_response(&serde_json::to_vec(&body).unwrap()).is_err());
    }
}

#[test]
fn failure_codes_match_the_gateway_and_wire() {
    for code in [
        ErrorCode::BadRequest,
        ErrorCode::UnsupportedVersion,
        ErrorCode::TooLarge,
        ErrorCode::UnknownOp,
        ErrorCode::Unavailable,
        ErrorCode::Internal,
    ] {
        let bytes = serde_json::to_vec(&Response::failure(None, code)).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], code.as_str());
        let decoded = decode_response(&bytes).unwrap();
        assert_eq!(decoded.id, None);
        assert_eq!(decoded.error.unwrap().code, code);
    }
}
