//! Client-side typed ping messages. No transport or authentication is implied.
use super::MAX_FRAME;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct PingRequest {
    jsonrpc: &'static str,
    id: u64,
    method: &'static str,
    params: EmptyParams,
}

#[derive(Serialize)]
struct EmptyParams {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PingResponse {
    jsonrpc: String,
    id: u64,
    result: PingResult,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PingResult {
    status: String,
}

/// Construct a typed request. The transport must authenticate first.
pub(super) fn ping_request(id: u64) -> Option<Vec<u8>> {
    let bytes = serde_json::to_vec(&PingRequest {
        jsonrpc: "2.0",
        id,
        method: "core.ping",
        params: EmptyParams {},
    })
    .ok()?;
    (!bytes.is_empty() && bytes.len() <= MAX_FRAME).then_some(bytes)
}

/// Parse a bounded response and require the matching outstanding request ID.
pub(super) fn validate_ping_response(frame: &[u8], expected_id: u64) -> bool {
    if frame.is_empty() || frame.len() > MAX_FRAME {
        return false;
    }
    let Ok(response) = serde_json::from_slice::<PingResponse>(frame) else {
        return false;
    };
    response.jsonrpc == "2.0" && response.id == expected_id && response.result.status == "ok"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_ping_matches_existing_dispatch() {
        let request = ping_request(42).unwrap();
        let response = super::super::dispatch(&request).unwrap();
        let bytes = serde_json::to_vec(&response).unwrap();
        assert!(validate_ping_response(&bytes, 42));
        assert!(!validate_ping_response(&bytes, 43));
    }

    #[test]
    fn rejects_invalid_or_mismatched_responses() {
        for bytes in [
            &b""[..],
            &br#"{"jsonrpc":"1.0","id":42,"result":{"status":"ok"}}"#[..],
            &br#"{"jsonrpc":"2.0","id":42,"result":{"status":"failed"}}"#[..],
            &br#"{"jsonrpc":"2.0","id":42,"result":{"status":"ok","extra":1}}"#[..],
            &br#"{"jsonrpc":"2.0","id":42,"id":42,"result":{"status":"ok"}}"#[..],
            &br#"{"jsonrpc":"2.0","id":42,"result":{"status":"ok"}} trailing"#[..],
        ] {
            assert!(!validate_ping_response(bytes, 42));
        }
        assert!(!validate_ping_response(&vec![b' '; MAX_FRAME + 1], 42));
    }
}
