use super::*;
#[test]
fn openrouter_endpoint_defaults_to_the_exact_legacy_endpoint() {
    assert_eq!(
        super::resolve_openrouter_endpoint(None)
            .expect("default endpoint")
            .as_str(),
        "https://openrouter.ai/api/v1/chat/completions"
    );
    assert_eq!(
        super::resolve_openrouter_endpoint(Some("   "))
            .expect("blank endpoint")
            .as_str(),
        "https://openrouter.ai/api/v1/chat/completions"
    );
}

#[test]
fn openrouter_endpoint_preserves_mint_path_prefix_and_trailing_slash() {
    for root in [
        "https://mint.example/proxy/https/openrouter.ai/api/v1",
        "https://mint.example/proxy/https/openrouter.ai/api/v1/",
    ] {
        assert_eq!(
            super::resolve_openrouter_endpoint(Some(root))
                .expect("Mint-compatible endpoint")
                .as_str(),
            "https://mint.example/proxy/https/openrouter.ai/api/v1/chat/completions"
        );
    }
}

#[test]
fn openrouter_endpoint_rejects_completion_endpoint_roots() {
    for root in [
        "https://example.com/api/v1/chat/completions",
        "https://example.com/api/v1/chat/completions/",
    ] {
        let error = super::resolve_openrouter_endpoint(Some(root))
            .expect_err("completion endpoint must not be treated as an API root");
        assert!(
            error
                .to_string()
                .contains("OPENROUTER_BASE_URL expects an API root"),
            "error should explain the API-root contract"
        );
    }
}

#[test]
fn openrouter_endpoint_rejects_unsafe_roots() {
    for root in [
        "openrouter.ai/api/v1",
        "https://user:password\x40example.com/api/v1",
        "https://@example.com/api/v1",
        "https://example.com/api/v1?token=placeholder",
        "https://example.com/api/v1#fragment",
        "http://example.com/api/v1",
        "ftp://127.0.0.1/api/v1",
    ] {
        assert!(
            super::resolve_openrouter_endpoint(Some(root)).is_err(),
            "unsafe endpoint should be rejected"
        );
    }
}

#[test]
fn openrouter_endpoint_allows_non_public_http_hosts() {
    for root in [
        "http://127.0.0.1:1234/proxy/openrouter",
        "http://[::1]:1234/proxy/openrouter",
        "http://localhost:1234/proxy/openrouter",
        "http://10.0.0.2:1234/proxy/openrouter",
        "http://172.16.0.2:1234/proxy/openrouter",
        "http://192.168.0.2:1234/proxy/openrouter",
        "http://169.254.1.2:1234/proxy/openrouter",
        "http://[fe80::1]:1234/proxy/openrouter",
        "http://100.108.0.89:4949/proxy/https/openrouter.ai/api/v1",
    ] {
        assert!(
            super::resolve_openrouter_endpoint(Some(root)).is_ok(),
            "non-public HTTP endpoint should be allowed"
        );
    }
}

#[test]
fn openrouter_endpoint_allows_tailscale_magicdns_http() {
    for root in [
        "http://mint.tail5f5eb4.ts.net:4949/proxy/https/openrouter.ai/api/v1",
        "http://MINT.TAIL5F5EB4.TS.NET:4949/proxy/https/openrouter.ai/api/v1",
    ] {
        assert!(
            super::resolve_openrouter_endpoint(Some(root)).is_ok(),
            "Tailscale MagicDNS HTTP endpoint should be allowed"
        );
    }
}

#[test]
fn openrouter_endpoint_rejects_public_http_hosts() {
    for root in [
        "http://203.0.113.10:4949/proxy/https/openrouter.ai/api/v1",
        "http://example.com:4949/proxy/https/openrouter.ai/api/v1",
        "http://ts.net:4949/proxy/https/openrouter.ai/api/v1",
        "http://.ts.net:4949/proxy/https/openrouter.ai/api/v1",
        "http://mint..ts.net:4949/proxy/https/openrouter.ai/api/v1",
    ] {
        assert!(
            super::resolve_openrouter_endpoint(Some(root)).is_err(),
            "public or malformed HTTP endpoint should be rejected"
        );
    }
}

#[test]
fn request_timeout_resolution_spec_beats_env_beats_default() {
    // Env-mutating: serialized by taking a process-wide lock name unique
    // to this test's env var usage.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap();

    std::env::remove_var("CRUCIBLE_REQUEST_TIMEOUT_SECS");
    assert_eq!(
        super::resolve_request_timeout(None),
        std::time::Duration::from_secs(super::DEFAULT_REQUEST_TIMEOUT_SECS)
    );

    std::env::set_var("CRUCIBLE_REQUEST_TIMEOUT_SECS", "120");
    assert_eq!(
        super::resolve_request_timeout(None),
        std::time::Duration::from_secs(120)
    );
    // Explicit spec field beats the env.
    assert_eq!(
        super::resolve_request_timeout(Some(33)),
        std::time::Duration::from_secs(33)
    );

    // Set-but-empty and garbage fall through to the default.
    std::env::set_var("CRUCIBLE_REQUEST_TIMEOUT_SECS", "");
    assert_eq!(
        super::resolve_request_timeout(None),
        std::time::Duration::from_secs(super::DEFAULT_REQUEST_TIMEOUT_SECS)
    );
    std::env::set_var("CRUCIBLE_REQUEST_TIMEOUT_SECS", "soon");
    assert_eq!(
        super::resolve_request_timeout(None),
        std::time::Duration::from_secs(super::DEFAULT_REQUEST_TIMEOUT_SECS)
    );
    std::env::remove_var("CRUCIBLE_REQUEST_TIMEOUT_SECS");
}

static OPENROUTER_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct EnvVarRestore {
    name: &'static str,
    value: Option<std::ffi::OsString>,
}

impl EnvVarRestore {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            value: std::env::var_os(name),
        }
    }
}

impl Drop for EnvVarRestore {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            std::env::set_var(self.name, value);
        } else {
            std::env::remove_var(self.name);
        }
    }
}

#[test]
fn prompt_and_agentic_constructors_share_the_resolved_endpoint() {
    let _guard = OPENROUTER_ENV_LOCK.lock().unwrap();
    let _base_url_restore = EnvVarRestore::new(OPENROUTER_BASE_URL_ENV);
    std::env::set_var(
        OPENROUTER_BASE_URL_ENV,
        "https://mint.example/proxy/https/openrouter.ai/api/v1/",
    );
    std::env::set_var("CRUCIBLE_PROMPT_TEST_KEY", "unit-test-prompt-key");
    std::env::set_var("CRUCIBLE_AGENTIC_TEST_KEY", "unit-test-agentic-key");

    let prompt = OpenRouterClient::from_config(&PromptModelConfig {
        provider: ModelProvider::OpenRouter,
        model: "test/model".to_string(),
        system_prompt: "Answer exactly.".to_string(),
        credential_env: "CRUCIBLE_PROMPT_TEST_KEY".to_string(),
        max_output_units: Some(8),
        temperature: Some(0),
        harness: None,
        tool_allowlist: Vec::new(),
        request_timeout_seconds: Some(5),
        prompt_variants: Vec::new(),
    })
    .expect("prompt benchmark constructor");
    let agentic = OpenRouterClient::from_credential_env("CRUCIBLE_AGENTIC_TEST_KEY")
        .expect("agentic judge constructor");

    assert_eq!(prompt.endpoint, agentic.endpoint);
    assert_eq!(
        prompt.endpoint.as_str(),
        "https://mint.example/proxy/https/openrouter.ai/api/v1/chat/completions"
    );

    std::env::remove_var("CRUCIBLE_PROMPT_TEST_KEY");
    std::env::remove_var("CRUCIBLE_AGENTIC_TEST_KEY");
}

#[test]
fn openrouter_client_posts_to_the_override_with_bearer_auth() {
    let _guard = OPENROUTER_ENV_LOCK.lock().unwrap();
    let _base_url_restore = EnvVarRestore::new(OPENROUTER_BASE_URL_ENV);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
    let address = listener.local_addr().expect("loopback server address");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept OpenRouter request");
        let mut request = Vec::new();
        let header_end = loop {
            let mut chunk = [0_u8; 4096];
            let count = std::io::Read::read(&mut stream, &mut chunk).expect("read request");
            assert!(count > 0, "client closed before sending request headers");
            request.extend_from_slice(&chunk[..count]);
            if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("content length"))
                })
            })
            .unwrap_or(0);
        while request.len() < header_end + content_length {
            let mut chunk = [0_u8; 4096];
            let count = std::io::Read::read(&mut stream, &mut chunk).expect("read request body");
            assert!(count > 0, "client closed before sending request body");
            request.extend_from_slice(&chunk[..count]);
        }

        let response_body = r#"{"id":"wire-test","model":"test/model","choices":[{"message":{"content":"wire-ok"}}]}"#;
        let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
        std::io::Write::write_all(&mut stream, response.as_bytes()).expect("write response");
        String::from_utf8(request).expect("request is valid UTF-8")
    });

    std::env::remove_var("CRUCIBLE_OPENROUTER_FIXTURE_OUTPUT");
    std::env::set_var(
        OPENROUTER_BASE_URL_ENV,
        format!("http://{address}/proxy/https/openrouter.ai/api/v1/"),
    );
    std::env::set_var("CRUCIBLE_WIRE_TEST_KEY", "unit-test-bearer");
    let client = OpenRouterClient::with_timeout("CRUCIBLE_WIRE_TEST_KEY", Duration::from_secs(5))
        .expect("build loopback OpenRouter client");
    let response = client
        .complete(ModelRequest {
            model: "test/model",
            system_prompt: "Answer exactly.",
            user_prompt: "Say wire-ok.",
            max_output_units: Some(8),
            temperature: Some(0),
        })
        .expect("loopback completion");
    let request = server.join().expect("loopback server thread");

    let request_line = request.lines().next().expect("request line");
    assert_eq!(
        request_line.split_whitespace().collect::<Vec<_>>(),
        vec![
            "POST",
            "/proxy/https/openrouter.ai/api/v1/chat/completions",
            "HTTP/1.1"
        ]
    );
    let authorization = request.lines().find_map(|line| {
        line.split_once(':').and_then(|(name, value)| {
            name.eq_ignore_ascii_case("authorization")
                .then_some(value.trim())
        })
    });
    assert_eq!(authorization, Some("Bearer unit-test-bearer"));
    assert_eq!(response.output, "wire-ok");

    std::env::remove_var("CRUCIBLE_WIRE_TEST_KEY");
}
