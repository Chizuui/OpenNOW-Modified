use super::tests::{auth_fixture, mock_requests, test_service};
use super::*;
use std::io::Write;
use std::net::TcpStream;

const TOKEN: &str = "private-chizui-token";

fn server_session(user: &str, access: &str, lifetime_ms: u64) -> Value {
    json!({"status":"success","data":{
        "provider":{"idpId":DEFAULT_IDP_ID,"code":"NVIDIA","displayName":"NVIDIA","streamingServiceUrl":DEFAULT_STREAMING_URL},
        "tokens":{"accessToken":access,"idToken":"stale.id.token","clientToken":"server-grant","clientTokenExpiresAt":now_ms() + 86_400_000,
            "expiresAt":if lifetime_ms == 0 { 0 } else { now_ms() + lifetime_ms },"authClientId":null},
        "user":{"userId":user,"displayName":"Test","membershipTier":"FREE"}
    }})
}

fn chizui_session(lifetime_ms: u64) -> AuthSession {
    let mut session = auth_fixture("user");
    session.tokens.expires_at = now_ms() + lifetime_ms;
    session.chizui_jwt_token = Some(TOKEN.to_owned());
    session
}

/// Visits the login's callback as a browser does and returns the page it shows.
fn visit(port: &str, target: &str) -> String {
    let mut browser = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    write!(browser, "GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut page = String::new();
    let _ = browser.read_to_string(&mut page);
    page
}

fn started(service: &GfnService) -> (Value, String) {
    let challenge = service
        .start_device_login(&json!({"providerIdpId":"chizui"}))
        .unwrap();
    let url = url::Url::parse(challenge["verificationUriComplete"].as_str().unwrap()).unwrap();
    let port = url
        .query_pairs()
        .find(|(key, _)| key == "callback_port")
        .unwrap()
        .1
        .into_owned();
    (json!({"attemptId":challenge["attemptId"]}), port)
}

fn poll_until_settled(service: &GfnService, attempt: &Value) -> Result<Value, ServiceError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let answer = service.poll_device_login(attempt)?;
        if answer["status"] != "pending" {
            return Ok(answer);
        }
        assert!(Instant::now() < deadline, "sign-in never settled");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn providers_offer_chizui_last_and_even_without_discovery() {
    let (service, path) = test_service("http://127.0.0.1:1");
    let listed = service.providers().unwrap()["providers"].clone();
    assert_eq!(listed[0]["code"], "NVIDIA");
    assert_eq!(
        listed.as_array().unwrap().last().unwrap()["idpId"],
        "chizui"
    );
    std::fs::remove_dir_all(path).ok();
}

#[test]
fn browser_sign_in_exchanges_the_code_and_keeps_credentials_private() {
    let (url, server) = mock_requests(
        vec![
            (200, json!({"token":TOKEN})),
            (200, server_session("user", "test-access", 3_600_000)),
        ],
        |index, request| {
            if index == 0 {
                assert!(request.starts_with("POST /api/auth/exchange "));
                assert!(
                    request.contains("\"code\":\"ctc_once\"") && request.contains("callbackPort")
                );
            } else {
                assert!(request.starts_with("GET /api/gfn/tokens "));
                assert!(request.contains(&format!("Bearer {TOKEN}")));
            }
        },
    );
    let (service, path) = test_service(&url);
    let (attempt, port) = started(&service);
    assert_eq!(
        service.poll_device_login(&attempt).unwrap()["status"],
        "pending"
    );
    let browser = std::thread::spawn(move || {
        // A connection that has not sent anything yet, as browsers open, and a favicon first.
        let spare = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        drop(spare);
        assert!(visit(&port, "/favicon.ico").starts_with("HTTP/1.1 204"));
        visit(&port, "/?code=CHIZUI_ctc_once")
    });
    assert_eq!(
        poll_until_settled(&service, &attempt).unwrap()["status"],
        "authorized"
    );
    assert!(browser.join().unwrap().contains("ChizuiLogin complete"));
    server.join().unwrap();

    let completed = service.complete_device_login(&attempt).unwrap();
    assert_eq!(completed["session"]["user"]["userId"], "user");
    assert_eq!(completed["generation"], 1);
    for private in [TOKEN, "test-access", "chizui_jwt_token"] {
        assert!(!completed.to_string().contains(private));
    }
    let saved = service.vault.load("user").unwrap().unwrap();
    assert_eq!(saved.chizui_jwt_token.as_deref(), Some(TOKEN));
    assert!(saved.tokens.client_token.is_none() && saved.tokens.refresh_token.is_none());
    assert!(!format!("{saved:?}").contains(TOKEN));
    std::fs::remove_dir_all(path).ok();
}

#[test]
fn a_request_sent_after_connecting_is_not_lost() {
    let (service, path) = test_service("http://127.0.0.1:1");
    let (attempt, port) = started(&service);
    let mut browser = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        write!(browser, "GET /?error=denied HTTP/1.1\r\n\r\n").unwrap();
        browser
    });
    assert_eq!(
        poll_until_settled(&service, &attempt).unwrap()["status"],
        "access_denied"
    );
    sender.join().unwrap();
    assert!(service.state.lock().unwrap().attempts.is_empty());
    std::fs::remove_dir_all(path).ok();
}

#[test]
fn a_refused_code_ends_the_attempt() {
    let (url, server) = mock_requests(vec![(400, json!({"error":"used"}))], |_, _| {});
    let (service, path) = test_service(&url);
    let (attempt, port) = started(&service);
    let browser = std::thread::spawn(move || visit(&port, "/?code=ctc_used"));
    assert!(poll_until_settled(&service, &attempt).is_err());
    browser.join().unwrap();
    server.join().unwrap();
    assert!(service.state.lock().unwrap().attempts.is_empty());
    std::fs::remove_dir_all(path).ok();
}

fn signed_in(service: &GfnService, lifetime_ms: u64) {
    let session = chizui_session(lifetime_ms);
    service.vault.save(&session).unwrap();
    service.state.lock().unwrap().session = Some(session);
}

#[test]
fn renewal_takes_the_servers_session_and_leaves_its_grant_there() {
    let (url, server) = mock_requests(
        vec![(200, server_session("user", "renewed-access", 3_600_000))],
        |_, request| {
            assert!(request.starts_with("GET /api/gfn/tokens?gfn_user_id=user "));
            assert!(request.contains(&format!("Bearer {TOKEN}")));
        },
    );
    let (service, path) = test_service(&url);
    signed_in(&service, 1_000);
    // The second purpose finds the session current: an unreadable ID token asks for nothing more.
    for purpose in [TokenPurpose::StarfleetAccess, TokenPurpose::ServiceId] {
        let (renewed, _) = service.authenticated_snapshot(purpose, false).unwrap();
        assert_eq!(renewed.tokens.access_token, "renewed-access");
        assert_eq!(renewed.chizui_jwt_token.as_deref(), Some(TOKEN));
        assert!(renewed.tokens.client_token.is_none());
    }
    server.join().unwrap();
    std::fs::remove_dir_all(path).ok();
}

#[test]
fn a_rejected_token_may_be_answered_with_the_same_session() {
    let (url, server) = mock_requests(
        vec![(200, server_session("user", "test-access", 3_600_000))],
        |_, _| {},
    );
    let (service, path) = test_service(&url);
    signed_in(&service, 3_600_000);
    assert!(
        service
            .authenticated_snapshot(TokenPurpose::ServiceId, true)
            .is_ok()
    );
    server.join().unwrap();
    std::fs::remove_dir_all(path).ok();
}

#[test]
fn a_failed_renewal_neither_uses_nvidia_nor_forgets_the_account() {
    let answers = [
        (500, json!({})),
        (401, json!({"error":"token_revoked"})),
        (400, json!({"error":"invalid_grant"})),
        (200, server_session("user", "refused-by-nvidia", 0)),
        (200, server_session("user", "not-renewed", 1_000)),
        (200, server_session("someone-else", "other", 3_600_000)),
    ];
    for answer in answers {
        let (url, server) = mock_requests(vec![answer], |_, request| {
            assert!(request.starts_with("GET /api/gfn/tokens?"));
        });
        let (service, path) = test_service(&url);
        signed_in(&service, 0);
        assert!(
            service
                .authenticated_snapshot(TokenPurpose::ServiceId, false)
                .is_err()
        );
        let saved = service.vault.load("user").unwrap().unwrap();
        assert_eq!(saved.chizui_jwt_token.as_deref(), Some(TOKEN));
        server.join().unwrap();
        std::fs::remove_dir_all(path).ok();
    }
}

#[test]
fn signing_out_leaves_nvidias_grant_to_the_server() {
    for sign_out in [
        |service: &GfnService| service.logout(),
        |service: &GfnService| service.logout_all(),
        |service: &GfnService| service.remove_account(&json!({"userId":"user"})),
    ] {
        let (url, server) = mock_requests(vec![(200, json!({}))], |_, request| {
            assert!(request.starts_with("POST /api/auth/revoke "));
            assert!(request.contains(&format!("Bearer {TOKEN}")));
        });
        let (service, path) = test_service(&url);
        signed_in(&service, 3_600_000);
        let result = sign_out(&service).unwrap().to_string();
        assert!(result.contains("\"remoteRevoke\":\"complete\""));
        assert!(service.vault.load("user").unwrap().is_none());
        server.join().unwrap();
        std::fs::remove_dir_all(path).ok();
    }
}
