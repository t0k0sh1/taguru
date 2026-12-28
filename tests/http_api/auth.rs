//! Bearer-token and OAuth-delegation coverage for every route.

use serde_json::{Value, json};

use crate::support::*;

/// Named keys (TAGURU_API_TOKENS) authenticate alongside the classic
/// single token, so one client's key can rotate or die alone.
#[test]
fn named_api_tokens_authenticate_alongside_the_default() {
    let server = Server::start_with_env(
        "keyring",
        &[
            ("TAGURU_API_TOKEN", "legacy"),
            ("TAGURU_API_TOKENS", "ci:tok-a,laptop:tok-b"),
        ],
    );

    let (status, _) = server.call("GET", "/contexts", None);
    assert_eq!(status, 401);
    for token in ["tok-a", "tok-b", "legacy"] {
        let (status, _) = server.call_with_token("GET", "/contexts", None, Some(token));
        assert_eq!(status, 200, "token {token} must authenticate");
    }
    let (status, _) = server.call_with_token("GET", "/contexts", None, Some("tok-c"));
    assert_eq!(status, 401);
}

/// The full OAuth dance a claude.ai custom connector performs:
/// discovery → dynamic registration → consent (the operator delegates
/// an existing key) → PKCE code exchange → tokens that open /mcp and
/// nothing else → refresh rotation. PKCE material is the RFC 7636
/// appendix B vector, so no hashing happens in the test.
#[test]
fn oauth_flow_delegates_a_key_to_a_remote_mcp_client() {
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    const CALLBACK: &str = "https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback";

    let server = Server::start_with_env(
        "oauth",
        &[
            ("TAGURU_API_TOKENS", "laptop:tok-op"),
            ("TAGURU_PUBLIC_URL", "http://taguru.test"),
        ],
    );
    let no_redirect = no_redirect_agent();

    // An anonymous /mcp names the discovery document (RFC 9728)...
    let response = no_redirect
        .post(&format!("{}/mcp", server.base))
        .header("Content-Type", "application/json")
        .send("{}")
        .expect("anonymous /mcp must answer");
    assert_eq!(response.status(), 401, "anonymous /mcp must be a 401");
    let www_authenticate = header_text(&response, "www-authenticate");
    assert!(
        !www_authenticate.is_empty(),
        "401 must carry WWW-Authenticate"
    );
    assert!(
        www_authenticate.contains(
            "resource_metadata=\"http://taguru.test/.well-known/oauth-protected-resource\""
        ),
        "{www_authenticate}"
    );

    // ...and both metadata spellings answer without credentials.
    let (status, resource_metadata) =
        server.call("GET", "/.well-known/oauth-protected-resource", None);
    assert_eq!(status, 200);
    assert_eq!(resource_metadata["resource"], "http://taguru.test/mcp");
    let (_, path_inserted) = server.call("GET", "/.well-known/oauth-protected-resource/mcp", None);
    assert_eq!(path_inserted["resource"], "http://taguru.test/mcp");
    let (_, authorization_server) =
        server.call("GET", "/.well-known/oauth-authorization-server", None);
    assert_eq!(authorization_server["issuer"], "http://taguru.test");
    assert_eq!(
        authorization_server["code_challenge_methods_supported"],
        json!(["S256"])
    );

    // Dynamic registration (RFC 7591).
    let (status, registered) = server.call(
        "POST",
        "/oauth/register",
        Some(json!({
            "client_name": "claude",
            "redirect_uris": ["https://claude.ai/api/mcp/auth_callback"],
        })),
    );
    assert_eq!(status, 201);
    let client_id = registered["client_id"].as_str().unwrap().to_string();

    // The consent page names the client; a wrong key re-asks (200, no
    // redirect, no code).
    let authorize_query = format!(
        "response_type=code&client_id={client_id}&redirect_uri={CALLBACK}\
         &state=st4te&code_challenge={CHALLENGE}&code_challenge_method=S256"
    );
    let (status, consent) =
        server.call("GET", &format!("/oauth/authorize?{authorize_query}"), None);
    assert_eq!(status, 200);
    assert!(consent.as_str().unwrap().contains("claude"));
    let (status, retry) = server.call_raw(
        "POST",
        "/oauth/authorize",
        Some(&format!("{authorize_query}&key=wrong")),
        Some("application/x-www-form-urlencoded"),
    );
    assert_eq!(status, 200);
    assert!(retry.as_str().unwrap().contains("not accepted"));

    // The real key approves: back to the callback with code and state.
    let approved = no_redirect
        .post(&format!("{}/oauth/authorize", server.base))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(format!("{authorize_query}&key=tok-op"))
        .expect("approval must answer with a redirect");
    assert_eq!(approved.status(), 303);
    let location = header_text(&approved, "location");
    assert!(
        location.starts_with("https://claude.ai/api/mcp/auth_callback?code="),
        "{location}"
    );
    assert!(location.contains("state=st4te"), "{location}");
    let code = location
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_string();

    // PKCE exchange mints the Bearer pair.
    let (status, minted) = server.call_raw(
        "POST",
        "/oauth/token",
        Some(&format!(
            "grant_type=authorization_code&client_id={client_id}&code={code}\
             &code_verifier={VERIFIER}&redirect_uri={CALLBACK}"
        )),
        Some("application/x-www-form-urlencoded"),
    );
    assert_eq!(status, 200, "{minted}");
    assert_eq!(minted["token_type"], "Bearer");
    let access = minted["access_token"].as_str().unwrap().to_string();
    let refresh = minted["refresh_token"].as_str().unwrap().to_string();

    // The delegation opens /mcp...
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let (status, _) = server.call_with_token("POST", "/mcp", Some(ping.clone()), Some(&access));
    assert_eq!(status, 200);
    // ...and nothing else — the raw API stays key-only.
    let (status, _) = server.call_with_token("GET", "/contexts", None, Some(&access));
    assert_eq!(status, 401);
    let (status, _) = server.call_with_token("GET", "/contexts", None, Some("tok-op"));
    assert_eq!(status, 200);

    // The code is single-use.
    let (status, replayed) = server.call_raw(
        "POST",
        "/oauth/token",
        Some(&format!(
            "grant_type=authorization_code&client_id={client_id}&code={code}\
             &code_verifier={VERIFIER}&redirect_uri={CALLBACK}"
        )),
        Some("application/x-www-form-urlencoded"),
    );
    assert_eq!(
        (status, replayed["error"].as_str()),
        (400, Some("invalid_grant"))
    );

    // Refresh rotates: the new pair works, the presented token is dead.
    let (status, rotated) = server.call_raw(
        "POST",
        "/oauth/token",
        Some(&format!(
            "grant_type=refresh_token&client_id={client_id}&refresh_token={refresh}"
        )),
        Some("application/x-www-form-urlencoded"),
    );
    assert_eq!(status, 200);
    let fresh_access = rotated["access_token"].as_str().unwrap().to_string();
    let (status, _) = server.call_with_token("POST", "/mcp", Some(ping), Some(&fresh_access));
    assert_eq!(status, 200);
    let (status, dead) = server.call_raw(
        "POST",
        "/oauth/token",
        Some(&format!(
            "grant_type=refresh_token&client_id={client_id}&refresh_token={refresh}"
        )),
        Some("application/x-www-form-urlencoded"),
    );
    assert_eq!(
        (status, dead["error"].as_str()),
        (400, Some("invalid_grant"))
    );
}

fn register_oauth_client(server: &Server) -> String {
    let (status, registered) = server.call(
        "POST",
        "/oauth/register",
        Some(json!({
            "client_name": "claude",
            "redirect_uris": ["https://claude.ai/api/mcp/auth_callback"],
        })),
    );
    assert_eq!(status, 201, "{registered}");
    registered["client_id"].as_str().unwrap().to_string()
}

fn request_token(server: &Server, form: &str) -> Value {
    let (status, minted) = server.call_raw(
        "POST",
        "/oauth/token",
        Some(form),
        Some("application/x-www-form-urlencoded"),
    );
    assert_eq!(status, 200, "{minted}");
    minted
}

fn approve_oauth_client(server: &Server, client_id: &str, key: &str) -> Value {
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    const CALLBACK: &str = "https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback";

    let approved = no_redirect_agent()
        .post(&format!("{}/oauth/authorize", server.base))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(format!(
            "response_type=code&client_id={client_id}&redirect_uri={CALLBACK}\
             &code_challenge={CHALLENGE}&code_challenge_method=S256&key={key}"
        ))
        .expect("approval must answer");
    assert_eq!(approved.status(), 303);
    let location = header_text(&approved, "location");
    let code = location
        .split_once("code=")
        .and_then(|(_, rest)| rest.split('&').next())
        .unwrap();
    request_token(
        server,
        &format!(
            "grant_type=authorization_code&client_id={client_id}&code={code}\
             &code_verifier={VERIFIER}&redirect_uri={CALLBACK}"
        ),
    )
}

fn refresh_oauth_grant(server: &Server, client_id: &str, grant: &Value) -> Value {
    let refresh = grant["refresh_token"].as_str().unwrap();
    request_token(
        server,
        &format!("grant_type=refresh_token&client_id={client_id}&refresh_token={refresh}"),
    )
}

#[test]
fn oauth_grants_survive_failovers_onto_empty_directories() {
    let bucket = common::scratch_dir("oauth-failover-bucket");
    std::fs::create_dir_all(&bucket).unwrap();
    let url = format!("file://{}", bucket.display());
    let start = |tag: &str| {
        Server::start_with_env(
            tag,
            &[
                ("TAGURU_API_TOKENS", "laptop:tok-op"),
                ("TAGURU_PUBLIC_URL", "http://taguru.test"),
                ("TAGURU_REPLICATE_URL", &url),
                ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
            ],
        )
    };

    let first = start("oauth-failover-first");
    let client = register_oauth_client(&first);
    let grant = approve_oauth_client(&first, &client, "tok-op");
    let first_dir = first.stop_gracefully();

    let second = start("oauth-failover-second");
    let newcomer = register_oauth_client(&second);
    let grant = refresh_oauth_grant(&second, &client, &grant);
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let (status, answer) =
        second.call_with_token("POST", "/mcp", Some(ping), grant["access_token"].as_str());
    assert_eq!(status, 200, "{answer}");
    let second_dir = second.stop_gracefully();

    let third = start("oauth-failover-third");
    refresh_oauth_grant(&third, &client, &grant);
    approve_oauth_client(&third, &newcomer, "tok-op");
    approve_oauth_client(&third, &client, "tok-op");

    drop(third);
    for dir in [first_dir, second_dir, bucket] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

const BROWSER_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

fn submit_consent_as_a_browser(
    server: &Server,
    redirect_uri: &str,
    key: &str,
    challenge_method: &str,
) -> (ureq::http::Response<ureq::Body>, String) {
    let (status, registered) = server.call(
        "POST",
        "/oauth/register",
        Some(json!({"client_name": "claude", "redirect_uris": [redirect_uri]})),
    );
    assert_eq!(status, 201, "{registered}");
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code")
        .append_pair("client_id", registered["client_id"].as_str().unwrap())
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("state", "s&t")
        .append_pair(
            "code_challenge",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
        )
        .append_pair("code_challenge_method", challenge_method)
        .append_pair("key", key)
        .finish();
    let mut response = no_redirect_agent()
        .post(&format!("{}/oauth/authorize", server.base))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", BROWSER_ACCEPT)
        .send(form)
        .expect("the consent form must answer");
    let page = response.body_mut().read_to_string().unwrap();
    (response, page)
}

#[test]
fn a_browser_leaves_the_consent_form_without_a_redirect_its_policy_would_block() {
    let server = Server::start_with_env(
        "oauth-browser-consent",
        &[
            ("TAGURU_API_TOKENS", "laptop:tok-op"),
            ("TAGURU_PUBLIC_URL", "http://taguru.test"),
        ],
    );

    for (redirect_uri, shown) in [
        (
            "https://claude.ai/api/mcp/auth_callback",
            "https://claude.ai/api/mcp/auth_callback?",
        ),
        ("http://[::1]:7777/cb", "http://[::1]:7777/cb?"),
        (
            "https://app.example/cb?a=\"><script>x</script>;form-action *,'",
            "https://app.example/cb?a=&quot;&gt;&lt;script&gt;x&lt;/script&gt;;form-action *,&#39;&amp;",
        ),
    ] {
        for (key, method, answer) in [
            ("tok-op", "S256", "code="),
            ("tok-op", "plain", "error=invalid_request&amp;"),
        ] {
            let (response, page) = submit_consent_as_a_browser(&server, redirect_uri, key, method);
            assert_eq!(response.status(), 200, "{page}");
            assert_eq!(header_text(&response, "location"), "");
            assert_eq!(header_text(&response, "cache-control"), "no-store");
            assert_eq!(header_text(&response, "referrer-policy"), "no-referrer");
            assert_eq!(
                header_text(&response, "content-security-policy"),
                "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
                 frame-ancestors 'none'; base-uri 'none'"
            );
            let refresh = format!("<meta http-equiv=\"refresh\" content=\"0;url={shown}{answer}");
            let link = format!("<a href=\"{shown}{answer}");
            assert!(page.contains(&refresh), "{page}");
            assert!(page.contains(&link), "{page}");
            assert_eq!(page.matches("&amp;state=s%26t\">").count(), 2, "{page}");
            assert!(!page.contains("<script"), "{page}");
        }
    }

    let (response, page) = submit_consent_as_a_browser(
        &server,
        "https://claude.ai/api/mcp/auth_callback",
        "wrong",
        "S256",
    );
    assert_eq!(response.status(), 200);
    assert!(page.contains("not accepted"), "{page}");
    assert!(!page.contains("http-equiv"), "{page}");
}

/// `state` is opaque client data (RFC 6749 §4.1.2) that must round-trip
/// verbatim — but it is attacker-controlled, and the authorize endpoint
/// splices it straight into the redirect's query string. A `state` of
/// `evil&code=injected` must come back percent-encoded as one opaque
/// value, never as a raw `&code=injected` that opens a second `code`
/// parameter ahead of the real one.
#[test]
fn oauth_authorize_percent_encodes_state_in_redirects() {
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    const CALLBACK: &str = "https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback";
    // "evil&code=injected", pre-escaped so the test's own request line
    // carries it as a single `state` field rather than splitting it.
    const INJECTED_STATE: &str = "evil%26code%3Dinjected";

    let server = Server::start_with_env(
        "oauth-state-escape",
        &[
            ("TAGURU_API_TOKENS", "laptop:tok-op"),
            ("TAGURU_PUBLIC_URL", "http://taguru.test"),
        ],
    );
    let no_redirect = no_redirect_agent();

    let (_, registered) = server.call(
        "POST",
        "/oauth/register",
        Some(json!({
            "client_name": "claude",
            "redirect_uris": ["https://claude.ai/api/mcp/auth_callback"],
        })),
    );
    let client_id = registered["client_id"].as_str().unwrap().to_string();

    let authorize_query = format!(
        "response_type=code&client_id={client_id}&redirect_uri={CALLBACK}\
         &state={INJECTED_STATE}&code_challenge={CHALLENGE}&code_challenge_method=S256"
    );

    // The success redirect (consent approved)...
    let approved = no_redirect
        .post(&format!("{}/oauth/authorize", server.base))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(format!("{authorize_query}&key=tok-op"))
        .expect("approval must answer with a redirect");
    assert_eq!(approved.status(), 303);
    let location = header_text(&approved, "location");
    assert_eq!(
        location.matches("code=").count(),
        1,
        "state must not inject a second query parameter: {location}"
    );
    assert!(
        location.contains("state=evil%26code%3Dinjected"),
        "state must round-trip percent-encoded, not splice raw query syntax: {location}"
    );

    // ...and the error redirect (a bad code_challenge_method) both take
    // the same splicing path in oauth_http.rs — consent_page and approve
    // both run params_error before rendering anything, so GET redirects
    // just like POST. Use no_redirect here too: server.call's default
    // agent follows redirects, which would leak this request to the
    // real external host named in redirect_uri (claude.ai).
    let bad_query = format!(
        "response_type=code&client_id={client_id}&redirect_uri={CALLBACK}\
         &state={INJECTED_STATE}&code_challenge={CHALLENGE}&code_challenge_method=plain"
    );
    let refused_get = no_redirect
        .get(&format!("{}/oauth/authorize?{bad_query}", server.base))
        .call()
        .expect("a bad code_challenge_method must still redirect with ?error=");
    assert_eq!(refused_get.status(), 303);
    let get_error_location = header_text(&refused_get, "location");
    assert_eq!(
        get_error_location.matches("error=").count(),
        1,
        "state must not inject a second query parameter: {get_error_location}"
    );
    assert!(
        get_error_location.contains("state=evil%26code%3Dinjected"),
        "state must round-trip percent-encoded, not splice raw query syntax: {get_error_location}"
    );
    let refused = no_redirect
        .post(&format!("{}/oauth/authorize", server.base))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(format!("{bad_query}&key=tok-op"))
        .expect("a bad code_challenge_method must still redirect with ?error=");
    assert_eq!(refused.status(), 303);
    let error_location = header_text(&refused, "location");
    assert_eq!(
        error_location.matches("error=").count(),
        1,
        "state must not inject a second query parameter: {error_location}"
    );
    assert!(
        error_location.contains("state=evil%26code%3Dinjected"),
        "state must round-trip percent-encoded, not splice raw query syntax: {error_location}"
    );
}

/// HTTP-layer refusals the grant-store's own tests (oauth.rs) cannot
/// reach, since they never go through `oauth_http.rs` at all: bad
/// registration metadata, an authorize call whose (client, redirect)
/// pair is not verified — a 400 page, never a redirect, since the
/// target itself is unproven — and, once that pair IS verified, each
/// individual parameter mistake landing back on the client as its own
/// distinct `?error=...` redirect. Plus the token endpoint's fallback
/// arm for a grant_type it does not speak.
#[test]
fn oauth_http_layer_refuses_bad_client_redirect_and_grant_parameters() {
    let server = Server::start_with_env(
        "oauth-errors",
        &[
            ("TAGURU_API_TOKENS", "op:tok-op"),
            ("TAGURU_PUBLIC_URL", "http://taguru.test"),
        ],
    );

    // register(): bad metadata refuses before anything is stored.
    let (status, empty_redirects) = server.call(
        "POST",
        "/oauth/register",
        Some(json!({"client_name": "c", "redirect_uris": []})),
    );
    assert_eq!(status, 400);
    assert_eq!(empty_redirects["error"], "invalid_client_metadata");

    // Over the redirect_uris cap: register() copies at most cap+1
    // entries out of the body (issue #731's front-loaded bound), so
    // the over-cap refusal downstream must still fire with the cap in
    // its message.
    let flood: Vec<String> = (0..=10)
        .map(|i| format!("https://ok.example/cb{i}"))
        .collect();
    let (status, over_cap) = server.call(
        "POST",
        "/oauth/register",
        Some(json!({"client_name": "c", "redirect_uris": flood})),
    );
    assert_eq!(status, 400, "{over_cap}");
    assert!(
        over_cap["error_description"]
            .as_str()
            .unwrap()
            .contains("too many redirect_uris"),
        "{over_cap}"
    );

    let (status, insecure_redirect) = server.call(
        "POST",
        "/oauth/register",
        Some(json!({"client_name": "c", "redirect_uris": ["http://evil.example/cb"]})),
    );
    assert_eq!(status, 400);
    assert_eq!(insecure_redirect["error"], "invalid_client_metadata");
    assert!(
        insecure_redirect["error_description"]
            .as_str()
            .unwrap()
            .contains("https or loopback"),
        "{insecure_redirect}"
    );

    // A real client, to exercise the checks that only apply once
    // registration itself is not in question.
    let (status, registered) = server.call(
        "POST",
        "/oauth/register",
        Some(json!({
            "client_name": "claude",
            "redirect_uris": ["https://claude.ai/cb"],
        })),
    );
    assert_eq!(status, 201);
    let client_id = registered["client_id"].as_str().unwrap().to_string();
    const REDIRECT: &str = "https%3A%2F%2Fclaude.ai%2Fcb";

    // checked_redirect refusals: a 400 page, never a redirect.
    let (status, page) = server.call(
        "GET",
        &format!(
            "/oauth/authorize?response_type=code&client_id=nonesuch&redirect_uri={REDIRECT}\
             &code_challenge=abc&code_challenge_method=S256"
        ),
        None,
    );
    assert_eq!(status, 400);
    assert!(
        page.as_str().unwrap().contains("unknown client_id"),
        "{page}"
    );

    let (status, page) = server.call(
        "GET",
        &format!(
            "/oauth/authorize?response_type=code&client_id={client_id}&code_challenge=abc\
             &code_challenge_method=S256&redirect_uri=https%3A%2F%2Fevil.example%2Fcb"
        ),
        None,
    );
    assert_eq!(status, 400);
    assert!(
        page.as_str()
            .unwrap()
            .contains("redirect_uri is not registered"),
        "{page}"
    );

    // Past that check, each individual parameter mistake comes back as
    // its own OAuth error redirect to the (now verified) client.
    let no_redirect = no_redirect_agent();
    let authorize = |query: &str| -> (u16, String) {
        match no_redirect
            .get(&format!("{}/oauth/authorize?{query}", server.base))
            .call()
        {
            Ok(response) => (
                response.status().as_u16(),
                header_text(&response, "location"),
            ),
            Err(error) => panic!("GET /oauth/authorize failed: {error}"),
        }
    };

    // response_type must be "code".
    let (status, location) = authorize(&format!(
        "response_type=token&client_id={client_id}&redirect_uri={REDIRECT}&state=s1\
         &code_challenge=abc&code_challenge_method=S256"
    ));
    assert_eq!(status, 303);
    assert!(
        location.starts_with("https://claude.ai/cb?error=invalid_request"),
        "{location}"
    );
    assert!(location.contains("state=s1"), "{location}");

    // code_challenge must be present.
    let (status, location) = authorize(&format!(
        "response_type=code&client_id={client_id}&redirect_uri={REDIRECT}&state=s2\
         &code_challenge_method=S256"
    ));
    assert_eq!(status, 303);
    assert!(
        location.starts_with("https://claude.ai/cb?error=invalid_request"),
        "{location}"
    );

    // code_challenge_method must be S256 — "plain" is not offered.
    let (status, location) = authorize(&format!(
        "response_type=code&client_id={client_id}&redirect_uri={REDIRECT}&state=s3\
         &code_challenge=abc&code_challenge_method=plain"
    ));
    assert_eq!(status, 303);
    assert!(
        location.starts_with("https://claude.ai/cb?error=invalid_request"),
        "{location}"
    );

    // A present-but-malformed challenge is refused just like an absent
    // one: an S256 challenge is always exactly 43 base64url chars, so a
    // short "abc" can match no verifier and is rejected here at consent.
    let (status, location) = authorize(&format!(
        "response_type=code&client_id={client_id}&redirect_uri={REDIRECT}&state=s3b\
         &code_challenge=abc&code_challenge_method=S256"
    ));
    assert_eq!(status, 303);
    assert!(
        location.starts_with("https://claude.ai/cb?error=invalid_request"),
        "{location}"
    );

    // A resource that does not name this server's own /mcp is a
    // distinct failure: invalid_target, not invalid_request — so this
    // case needs a well-formed challenge (a real S256 challenge is
    // always 43 chars) to clear the PKCE check and reach the resource
    // check at all.
    let challenge = "a".repeat(43);
    let (status, location) = authorize(&format!(
        "response_type=code&client_id={client_id}&redirect_uri={REDIRECT}&state=s4\
         &code_challenge={challenge}&code_challenge_method=S256&resource=https%3A%2F%2Fother.example%2Fmcp"
    ));
    assert_eq!(status, 303);
    assert!(
        location.starts_with("https://claude.ai/cb?error=invalid_target"),
        "{location}"
    );
    assert!(location.contains("state=s4"), "{location}");

    // token(): a grant_type this server does not speak.
    let (status, unsupported) = server.call_raw(
        "POST",
        "/oauth/token",
        Some(&format!("grant_type=password&client_id={client_id}")),
        Some("application/x-www-form-urlencoded"),
    );
    assert_eq!(status, 400);
    assert_eq!(unsupported["error"], "unsupported_grant_type");
}

/// The request budget is spent per key: one key exhausts alone while
/// the other keeps working, and the probes stay exempt.
#[test]
fn rate_limit_is_per_key_and_spares_probes() {
    let server = Server::start_with_env(
        "ratelimit",
        &[
            ("TAGURU_API_TOKENS", "hot:tok-hot,calm:tok-calm"),
            ("TAGURU_RATE_LIMIT_PER_MIN", "2"),
        ],
    );

    for _ in 0..2 {
        let (status, _) = server.call_with_token("GET", "/contexts", None, Some("tok-hot"));
        assert_eq!(status, 200);
    }
    let (status, refused) = server.call_with_token("GET", "/contexts", None, Some("tok-hot"));
    assert_eq!(status, 429);
    assert_eq!(refused["status"], "error");
    assert!(
        refused["error"].as_str().unwrap().contains("budget"),
        "{refused}"
    );

    let (status, _) = server.call_with_token("GET", "/contexts", None, Some("tok-calm"));
    assert_eq!(status, 200, "an untouched key must keep its own budget");
    let (status, _) = server.call("GET", "/health", None);
    assert_eq!(status, 200, "probes must not starve behind a hot key");
}

#[test]
fn bearer_token_gates_every_route_except_health_metrics_and_version() {
    let server = Server::start_with_env("auth", &[("TAGURU_API_TOKEN", "s3cret")]);

    // Liveness, the scrape, and contract-version discovery (ADR 0005
    // §6 — an SDK's compatibility preflight has no credential yet)
    // all answer with zero credentials.
    assert_eq!(server.call("GET", "/health", None).0, 200);
    assert_eq!(server.call("GET", "/metrics", None).0, 200);
    assert_eq!(server.call("GET", "/version", None).0, 200);

    // Everything else refuses a missing or wrong token with the API's
    // own error shape, and accepts the right one.
    let (status, body) = server.call("GET", "/contexts", None);
    assert_eq!(status, 401);
    assert_eq!(body["status"], json!("error"));
    let (status, _) = server.call_with_token("GET", "/contexts", None, Some("wrong"));
    assert_eq!(status, 401);
    let (status, _) = server.call_with_token("GET", "/contexts", None, Some("s3cret"));
    assert_eq!(status, 200);

    // Writes are gated the same way.
    let (status, _) = server.call("POST", "/contexts", Some(json!({"name": "sake", })));
    assert_eq!(status, 401);
    let (status, _) = server.call_with_token(
        "POST",
        "/contexts",
        Some(json!({"name": "sake"})),
        Some("s3cret"),
    );
    assert_eq!(status, 200);
}

/// A context-scoped key may not create contexts: `POST /contexts`
/// carries no `{id}` for the per-context grant check, and the id the
/// server would mint lies outside every grant — so a key held to one
/// context could otherwise fill the directory with contexts it can
/// never touch. The MCP `create_context` tool dispatches onto the same
/// route and is refused the same way; an unscoped write key creates.
#[test]
fn a_context_scoped_key_cannot_create_contexts() {
    let grants = format!(
        r#"{{"scribe": "write", "potter": {{"role": "write", "contexts": ["{}"]}}}}"#,
        fixed_id("sake")
    );
    let server = Server::start_with_env(
        "auth-scoped-create",
        &[
            ("TAGURU_API_TOKENS", "scribe:wtok,potter:stok"),
            ("TAGURU_KEY_GRANTS", grants.as_str()),
        ],
    );
    let count = || {
        server
            .call_with_token("GET", "/contexts", None, Some("wtok"))
            .1["result"]["total"]
            .as_u64()
            .expect("the directory page carries a total")
    };

    let (status, body) = server.call_with_token(
        "POST",
        "/contexts",
        Some(json!({"name": "routing bait", "description": "d"})),
        Some("stok"),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], json!("forbidden"), "{body}");
    let message = body["error"].as_str().unwrap();
    assert!(message.contains("context-scoped"), "{body}");
    assert!(message.contains("potter"), "{body}");

    let (status, answer) = server.call_with_token(
        "POST",
        "/mcp",
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "create_context", "arguments": {"name": "routing bait"}}})),
        Some("stok"),
    );
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["result"]["isError"], json!(true), "{answer}");
    let text = answer["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("HTTP 403"), "{text}");
    assert_eq!(count(), 0, "neither refused create may land a context");

    let (status, body) = server.call_with_token(
        "POST",
        "/contexts",
        Some(json!({"name": "sake"})),
        Some("wtok"),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(count(), 1);
}
