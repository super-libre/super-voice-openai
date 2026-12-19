// SPDX-License-Identifier: GPL-3.0-only
//! End-to-end against a mock OpenAI upstream: the component shapes the request
//! (Bearer auth, `multipart/form-data` body with the model + audio.wav, the
//! endpoint path derived from `base_url`), the host enforces the egress
//! allowlist + SSRF guard, and the `text` field is parsed back out. This is the
//! standalone port of the daemon's `wasm_openai.rs` — daemon and upstream are
//! both mocked, the component is real. The harness stands in for the daemon, so
//! `base_url` values are written in the canonical form the daemon injects:
//! lowercase scheme, no userinfo, no trailing slash, no query.
#![allow(clippy::doc_markdown)]

mod common;

use common::{WasmBackend, component_path};
use wiremock::matchers::{header, method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const SECRET: &str = "x-voice-secret-openai_api_key";
const BASE_URL: &str = "x-voice-option-base_url";
const CUSTOM_MODEL: &str = "x-voice-option-custom_model";
const PROMPT: &str = "x-voice-prompt";
const VOCABULARY: &str = "x-voice-vocabulary";

/// A `wiremock` matcher asserting the request body contains `needle`. Decodes
/// lossily because the multipart body carries binary WAV bytes (invalid UTF-8);
/// the `language` field is plain ASCII and precedes the audio, so it survives.
struct BodyContains(&'static str);
impl Match for BodyContains {
    fn matches(&self, req: &Request) -> bool {
        String::from_utf8_lossy(&req.body).contains(self.0)
    }
}

/// The inverse of [`BodyContains`], for a field that must not be sent at all.
struct NoBodyContains(&'static str);
impl Match for NoBodyContains {
    fn matches(&self, req: &Request) -> bool {
        !String::from_utf8_lossy(&req.body).contains(self.0)
    }
}

/// A `wiremock` matcher asserting a header is *absent* — a keyless request must
/// omit `authorization` rather than send an empty one.
struct NoHeader(&'static str);
impl Match for NoHeader {
    fn matches(&self, req: &Request) -> bool {
        !req.headers.contains_key(self.0)
    }
}

/// Happy path: Bearer auth + `multipart/form-data` body reach the allowlisted
/// upstream at `/v1/audio/transcriptions`, and the response `text` comes back as
/// the transcription.
#[tokio::test]
async fn transcribe_round_trip() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        // OpenAI uses `Bearer` auth.
        .and(header("authorization", "Bearer test-key"))
        // The component frames the audio as multipart with a fixed boundary.
        .and(header(
            "content-type",
            "multipart/form-data; boundary=----superstt7MA4YWxkTrZu0gW",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "hello world" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    // The mock upstream is on loopback (wiremock binds 127.0.0.1); the SSRF guard
    // blocks loopback for untrusted backends, so opt in for the test.
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}")),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let audio = vec![0.0_f32; 1600];
    let text = backend
        .transcribe_audio(&audio, 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "hello world");
}

/// A `base_url` carrying a path prefix — the shape every OpenAI-compatible
/// gateway publishes (`https://api.groq.com/openai/v1`) — puts that prefix in
/// front of the endpoint path instead of a hardcoded `/v1`. The explicit port
/// rides along in the `Host` header, unaltered.
#[tokio::test]
async fn base_url_path_prefix_is_honored() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    let authority = server.address().to_string();
    Mock::given(method("POST"))
        // The prefix from `base_url`, not `/v1`.
        .and(path("/openai/v1/audio/transcriptions"))
        // The authority keeps the port the value named; nothing is synthesized.
        .and(header("host", authority.as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "prefixed" })),
        )
        .mount(&server)
        .await;

    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (
                BASE_URL.to_string(),
                format!("http://{authority}/openai/v1"),
            ),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let text = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "prefixed");
}

/// An origin-only `base_url` gets OpenAI's own `/v1`, so a value that predates
/// the path split still resolves to a served endpoint.
#[tokio::test]
async fn base_url_without_path_defaults_to_v1() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "defaulted" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}")),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let text = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "defaulted");
}

/// A bracketed IPv6 authority (`http://[::1]:8080/v1`) survives the split: the
/// `:` inside the brackets is not a path separator and the brackets reach the
/// `Host` header intact.
#[tokio::test]
async fn ipv6_authority_round_trips() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };
    let Ok(listener) = std::net::TcpListener::bind("[::1]:0") else {
        eprintln!("skipping: no IPv6 loopback on this host");
        return;
    };

    let server = MockServer::builder().listener(listener).start().await;
    let authority = server.address().to_string();
    assert!(
        authority.starts_with("[::1]:"),
        "expected a bracketed authority, got {authority}"
    );
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(header("host", authority.as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "over v6" })),
        )
        .mount(&server)
        .await;

    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}/v1")),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let text = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "over v6");
}

/// A chosen `language` is forwarded to OpenAI as a `language` multipart field.
#[tokio::test]
async fn language_forwarded_in_multipart() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        // The component adds a `language` form field carrying the chosen code.
        .and(BodyContains("name=\"language\"\r\n\r\nes\r\n"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "hola mundo" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}")),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let audio = vec![0.0_f32; 1600];
    let text = backend
        .transcribe_with_language(&audio, 16000, Some("es"))
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "hola mundo");
}

/// The dictation context reaches OpenAI as the one `prompt` field it takes,
/// with the vocabulary first and the escaped non-ASCII decoded back out.
///
/// Worth an end-to-end test rather than only a unit one, because the interface
/// being exercised is a pair of headers: two crates that share no type agree on
/// their names and their encoding, and nothing but this would notice them
/// drifting. The accented term is the load-bearing part — the daemon escapes
/// both headers to `\uXXXX` precisely because a raw one builds a header value
/// it cannot read back, so a `caf\u00e9` that reaches the upstream as
/// `café` is the whole round trip in one assertion.
#[tokio::test]
async fn the_dictation_context_is_forwarded_as_the_prompt_field() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(BodyContains(
            "name=\"prompt\"\r\n\r\nmain branch, café. I dictate code.\r\n",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "text": "push it to the main branch" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}")),
            // Exactly as the daemon injects them: JSON, escaped to pure ASCII.
            (PROMPT.to_string(), r#""I dictate code.""#.to_string()),
            (
                VOCABULARY.to_string(),
                r#"["main branch","caf\u00e9"]"#.to_string(),
            ),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let audio = vec![0.0_f32; 1600];
    let text = backend
        .transcribe_audio(&audio, 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "push it to the main branch");
}

/// A Super STT daemon sends its headers only under their `x-stt-` names: the
/// key, the endpoint and the vocabulary still reach the upstream.
#[tokio::test]
async fn the_super_stt_header_names_still_work() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(header("authorization", "Bearer old-key"))
        .and(BodyContains("name=\"prompt\"\r\n\r\nkubectl\r\n"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "run kubectl" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (
                "x-stt-secret-openai_api_key".to_string(),
                "old-key".to_string(),
            ),
            (
                "x-stt-option-base_url".to_string(),
                format!("http://{authority}"),
            ),
            ("x-stt-vocabulary".to_string(), r#"["kubectl"]"#.to_string()),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let text = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "run kubectl");
}

/// A backend given no context sends no `prompt` field, rather than an empty
/// one — which is a different request, and one OpenAI is entitled to read
/// differently.
#[tokio::test]
async fn no_context_means_no_prompt_field() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(NoBodyContains("name=\"prompt\""))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "hello world" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}")),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let audio = vec![0.0_f32; 1600];
    let text = backend
        .transcribe_audio(&audio, 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "hello world");
}

/// Selecting the manifest's `other` model sends the `custom_model` option as the
/// `model` form field, so a server behind `base_url` can serve a model this
/// manifest never lists.
#[tokio::test]
async fn custom_model_name_replaces_the_other_placeholder() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        // The configured name, not the `other` placeholder.
        .and(BodyContains(
            "name=\"model\"\r\n\r\nSystran/faster-whisper-large-v3\r\n",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "custom" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "other".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}/v1")),
            (
                CUSTOM_MODEL.to_string(),
                "Systran/faster-whisper-large-v3".to_string(),
            ),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let text = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "custom");
}

/// `other` with no `custom_model` set is reported to the user instead of asking
/// the server for a model literally named `other`. Nothing leaves the sandbox.
#[tokio::test]
async fn other_without_a_custom_model_name_is_rejected() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    // Any upstream request at all is a failure here, so mount nothing: wiremock
    // answers an unmatched request with 404, which would surface as an error too,
    // so assert on the request count as well.
    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "other".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}/v1")),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let err = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect_err("an unset custom model name must be an error");
    assert!(
        err.to_string().contains("Custom model name not set"),
        "expected a user-facing detail, got: {err}"
    );
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "no upstream request should be attempted"
    );
}

/// A self-hosted endpoint needs no API key: with none set, the request still
/// goes out and carries no `authorization` header at all.
#[tokio::test]
async fn keyless_request_to_a_custom_endpoint_sends_no_authorization() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(NoHeader("authorization"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "keyless" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "other".to_string(),
        vec![
            // No `x-voice-secret-openai_api_key` at all.
            (BASE_URL.to_string(), format!("http://{authority}/v1")),
            (CUSTOM_MODEL.to_string(), "local-whisper".to_string()),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let text = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "keyless");
}

/// A key set to blank is the same as no key — no `Bearer` with nothing after it.
#[tokio::test]
async fn blank_api_key_sends_no_authorization() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(NoHeader("authorization"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "blank" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "   ".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}/v1")),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let text = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "blank");
}

/// A listed model ignores `custom_model`: the option speaks only for `other`.
#[tokio::test]
async fn custom_model_name_is_ignored_for_listed_models() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(BodyContains("name=\"model\"\r\n\r\nwhisper-1\r\n"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "listed" })),
        )
        .mount(&server)
        .await;

    let authority = server.address().to_string();
    let mut backend = WasmBackend::new(
        &component,
        vec![authority.clone()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://{authority}/v1")),
            (CUSTOM_MODEL.to_string(), "leftover-name".to_string()),
        ],
    )
    .expect("load backend")
    .permit_loopback_egress();

    let text = backend
        .transcribe_audio(&[0.0_f32; 1600], 16000)
        .await
        .expect("transcription should succeed");
    assert_eq!(text, "listed");
}

/// The allowlist blocks egress to a host the configuration does not permit, even
/// though a server is listening there.
#[tokio::test]
async fn allowlist_blocks_disallowed_host() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "nope" })),
        )
        .mount(&server)
        .await;

    let mut backend = WasmBackend::new(
        &component,
        // Allowlist a different host than the mock is listening on.
        vec!["api.openai.com".to_string()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), server.uri()),
        ],
    )
    .expect("load backend");

    let result = backend.transcribe_audio(&[0.0_f32; 100], 16000).await;
    assert!(
        result.is_err(),
        "outbound call to a non-allowlisted host must be blocked"
    );
}

/// SSRF guard: an allowlisted *hostname* that resolves to loopback is blocked,
/// even though the host string is on the allowlist.
#[tokio::test]
async fn ssrf_blocks_hostname_resolving_to_loopback() {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return;
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": "nope" })),
        )
        .mount(&server)
        .await;

    let port = server.address().port();
    let mut backend = WasmBackend::new(
        &component,
        // `localhost` is allowlisted by name, but resolves to 127.0.0.1 / ::1.
        vec!["localhost".to_string()],
        "whisper-1".to_string(),
        vec![
            (SECRET.to_string(), "test-key".to_string()),
            (BASE_URL.to_string(), format!("http://localhost:{port}")),
        ],
    )
    .expect("load backend");

    let result = backend.transcribe_audio(&[0.0_f32; 100], 16000).await;
    assert!(
        result.is_err(),
        "a hostname resolving to loopback must be blocked by the SSRF guard"
    );
}

// ── word confidence ─────────────────────────────────────────────────────────

/// OpenAI's documented `json` reply with `logprobs` (`include[]=logprobs`).
const LOGPROBS_REPLY: &str = include_str!("fixtures/transcription_logprobs.json");

/// A backend for `model` against a mock upstream that answers every
/// transcription with `reply`, provided the request matches `matcher`.
async fn words_backend(
    model: &str,
    extra: Vec<(String, String)>,
    matcher: impl Match + 'static,
    reply: serde_json::Value,
) -> Option<(MockServer, WasmBackend)> {
    let Some(component) = component_path() else {
        eprintln!("skipping: component not built (run `just build-component`)");
        return None;
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(matcher)
        .respond_with(ResponseTemplate::new(200).set_body_json(reply))
        .expect(1)
        .mount(&server)
        .await;
    let authority = server.address().to_string();
    let mut headers = vec![
        (SECRET.to_string(), "test-key".to_string()),
        (BASE_URL.to_string(), format!("http://{authority}")),
    ];
    headers.extend(extra);
    let backend = WasmBackend::new(&component, vec![authority], model.to_string(), headers)
        .expect("load backend")
        .permit_loopback_egress();
    Some((server, backend))
}

fn ask(words: Option<serde_json::Value>) -> serde_json::Value {
    let mut body = serde_json::json!({ "audio_data": vec![0.0_f32; 1600], "sample_rate": 16000 });
    if let Some(words) = words {
        body["options"] = serde_json::json!({ "words": words });
    }
    body
}

fn reply() -> serde_json::Value {
    serde_json::from_str(LOGPROBS_REPLY).unwrap()
}

/// A gpt-4o model asked for words: the API is asked for `logprobs` in `json`,
/// and the reply carries `words` lined up with the transcript, each a `text`
/// and a `confidence` in 0-1 and nothing else. The API gives no per-word
/// guesses, so no word has alternatives.
#[tokio::test]
async fn asked_words_come_back_with_confidence_and_aligned() {
    let Some((server, backend)) = words_backend(
        "gpt-4o-transcribe",
        Vec::new(),
        BodyContains("name=\"include[]\"\r\n\r\nlogprobs\r\n"),
        reply(),
    )
    .await
    else {
        return;
    };
    let (status, json) = backend
        .transcribe_json(&ask(Some(serde_json::json!(true))))
        .await
        .unwrap();
    assert_eq!(status, 200, "{json}");
    let keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys.len(),
        3,
        "status, transcription and words only: {json}"
    );
    let text = json["transcription"].as_str().unwrap();
    let words = json["words"].as_array().expect("words");
    assert!(
        words
            .iter()
            .map(|w| w["text"].as_str().unwrap())
            .eq(text.split_whitespace())
    );
    assert!(words.iter().all(|w| {
        let confidence = w["confidence"].as_f64().unwrap();
        w.as_object().unwrap().len() == 2 && (0.0..=1.0).contains(&confidence)
    }));
    // The request also named the one format logprobs come in.
    let requests = server.received_requests().await.unwrap();
    assert!(
        String::from_utf8_lossy(&requests[0].body).contains("name=\"response_format\"\r\n\r\njson")
    );
}

/// An old daemon never asks, and `false` or a value this backend does not
/// know asks for nothing: the request carries no `include[]` and the reply is
/// the plain transcript, byte for byte, even if the upstream volunteers
/// `logprobs`.
#[tokio::test]
async fn not_asked_means_no_logprobs_and_no_words() {
    for words in [
        None,
        Some(serde_json::json!(false)),
        Some(serde_json::json!("raw")),
    ] {
        let Some((server, backend)) = words_backend(
            "gpt-4o-transcribe",
            Vec::new(),
            NoBodyContains("include[]"),
            reply(),
        )
        .await
        else {
            return;
        };
        let (status, body) = backend.transcribe_raw(&ask(words)).await.unwrap();
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let expected = serde_json::to_vec(&serde_json::json!({
            "status": "success",
            "transcription": json["transcription"],
        }))
        .unwrap();
        assert_eq!(body, expected, "{json}");
        let requests = server.received_requests().await.unwrap();
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("response_format"));
    }
}

/// `whisper-1` returns no logprobs, and a custom model's server is unknown:
/// neither is ever sent `include[]`, asked or not.
#[tokio::test]
async fn models_without_logprobs_are_never_asked() {
    let cases = [
        ("whisper-1", Vec::new()),
        (
            "other",
            vec![(CUSTOM_MODEL.to_string(), "gpt-4o-transcribe".to_string())],
        ),
    ];
    for (model, extra) in cases {
        let Some((_server, backend)) =
            words_backend(model, extra, NoBodyContains("include[]"), reply()).await
        else {
            return;
        };
        let (status, json) = backend
            .transcribe_json(&ask(Some(serde_json::json!(true))))
            .await
            .unwrap();
        assert_eq!(status, 200, "{model}: {json}");
        assert!(json.get("words").is_none(), "{model}: {json}");
    }
}

/// Logprobs that do not rebuild the transcript cost the words, never the
/// transcript.
#[tokio::test]
async fn misaligned_logprobs_keep_the_transcript_and_drop_the_words() {
    let mut bad = reply();
    bad["text"] = serde_json::Value::String("Something else entirely.".to_string());
    let Some((_server, backend)) = words_backend(
        "gpt-4o-transcribe",
        Vec::new(),
        BodyContains("include[]"),
        bad,
    )
    .await
    else {
        return;
    };
    let (status, json) = backend
        .transcribe_json(&ask(Some(serde_json::json!(true))))
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(
        json,
        serde_json::json!({ "status": "success", "transcription": "Something else entirely." })
    );
}
