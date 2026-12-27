//! ChizuiLogin: a token server that signs in and renews on the user's behalf.
//!
//! It is offered as one more provider of the device sign-in. The browser reports back to a
//! loopback listener instead of NVIDIA being polled; everything else is the device sign-in's.
//!
//! The server owns NVIDIA's grants and renews with them. A second user of the same grants gets
//! them revoked for both, so this client keeps none, never renews with NVIDIA itself, and signs
//! out of the server only.

use super::*;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::Arc;

pub(super) const IDP_ID: &str = "chizui";
pub(super) const SERVER_URL: &str = "https://gfn.chizuui.com";
const LOGIN_SECONDS: u64 = 120;
const POLL_SECONDS: u64 = 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections looked at per poll: a browser also opens spare ones and asks for a favicon.
const CONNECTIONS_PER_POLL: usize = 16;

pub(super) fn provider() -> LoginProvider {
    LoginProvider {
        idp_id: IDP_ID.to_owned(),
        code: "CHIZUI".to_owned(),
        display_name: "ChizuiLogin".to_owned(),
        streaming_service_url: DEFAULT_STREAMING_URL.to_owned(),
        priority: 999,
    }
}

#[derive(Debug, PartialEq)]
enum Callback {
    /// A favicon, a spare connection or a bare visit.
    Ignored,
    Declined,
    Code(String),
}

fn read_callback(request: &str) -> Callback {
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let Ok(url) = url::Url::parse(&format!("http://localhost{target}")) else {
        return Callback::Ignored;
    };
    let value = |wanted: &str| {
        url.query_pairs()
            .find(|(key, value)| key == wanted && !value.is_empty())
            .map(|(_, value)| value.into_owned())
    };
    match (value("code"), value("error")) {
        (Some(code), _) => Callback::Code(code),
        (None, Some(_)) => Callback::Declined,
        (None, None) => Callback::Ignored,
    }
}

/// What the browser has reported so far, without waiting for it.
fn receive_callback(listener: &TcpListener) -> Callback {
    for _ in 0..CONNECTIONS_PER_POLL {
        let Ok((mut stream, _)) = listener.accept() else {
            break;
        };
        // Windows hands the listener's non-blocking mode on to the connection, which would lose
        // a request that has not arrived yet, and with it the one-time code.
        let ready = stream.set_nonblocking(false).is_ok()
            && stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .is_ok()
            && stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .is_ok();
        let mut request = [0_u8; 8192];
        let Some(size) = ready.then(|| stream.read(&mut request).ok()).flatten() else {
            continue;
        };
        let callback = read_callback(&String::from_utf8_lossy(&request[..size]));
        let text = match callback {
            Callback::Ignored => {
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                continue;
            }
            Callback::Declined => {
                "ChizuiLogin was cancelled or failed. You can close this window and return to OpenNOW."
            }
            Callback::Code(_) => {
                "ChizuiLogin complete. You can close this window and return to OpenNOW."
            }
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
        return callback;
    }
    Callback::Ignored
}

/// The server's session. Sessions uploaded by older clients lack the issuing client and the
/// provider's priority.
fn session_from(mut payload: Value) -> Result<AuthSession, ServiceError> {
    let data = &mut payload["data"];
    if data["tokens"]["authClientId"].is_null() && data["tokens"].is_object() {
        data["tokens"]["authClientId"] = "".into();
    }
    if data["provider"]["priority"].is_null() && data["provider"].is_object() {
        data["provider"]["priority"] = 0.into();
    }
    let mut session: AuthSession =
        serde_json::from_value(data.take()).map_err(|_| ServiceError {
            code: "upstream_error",
            message: "ChizuiLogin did not return a valid session".to_owned(),
        })?;
    let tokens = &mut session.tokens;
    if tokens.expires_at <= now_ms() {
        // The server answers so once NVIDIA has refused its grant.
        return Err(ServiceError {
            code: "session_refresh_failed",
            message: "The GeForce NOW session saved in ChizuiLogin has expired. Renew it on the ChizuiLogin website".to_owned(),
        });
    }
    // The server renews by this expiry alone, so asking it any sooner returns the same tokens.
    tokens.id_token_expires_at = Some(tokens.expires_at);
    tokens.refresh_token = None;
    tokens.client_token = None;
    tokens.client_token_expires_at = None;
    tokens.client_token_lifetime_ms = None;
    Ok(session)
}

impl GfnService {
    pub(super) fn start_chizui_login(&self, generation: u64) -> Result<Value, ServiceError> {
        let unavailable = |error: std::io::Error| ServiceError {
            code: "network_error",
            message: format!("ChizuiLogin could not listen for the browser: {error}"),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(unavailable)?;
        listener.set_nonblocking(true).map_err(unavailable)?;
        let port = listener.local_addr().map_err(unavailable)?.port();
        let server = &self.endpoints.chizui;
        let expires_at = now_ms() + LOGIN_SECONDS * 1000;
        let attempt_id = self.install_attempt(
            generation,
            DeviceAttempt {
                provider: provider(),
                device_code: String::new(),
                chizui_callback: Some(Arc::new(listener)),
                expires_at,
                deadline: Instant::now() + Duration::from_secs(LOGIN_SECONDS),
                interval_seconds: POLL_SECONDS,
                next_poll: Instant::now(),
                in_flight: false,
                pending_session: None,
            },
        )?;
        Ok(json!({
            "attemptId": attempt_id,
            // Only a browser on this computer can reach the listener, so there is nothing to scan.
            "userCode": "",
            "qrRows": [],
            "verificationUri": server,
            "verificationUriComplete": format!("{server}/?callback_port={port}&prompt=select_account"),
            "expiresAt": expires_at,
            "intervalSeconds": POLL_SECONDS,
        }))
    }

    pub(super) fn poll_chizui_login(
        &self,
        attempt_id: &str,
        listener: &TcpListener,
    ) -> Result<Value, ServiceError> {
        let code = match receive_callback(listener) {
            Callback::Ignored => {
                return Ok(
                    json!({"status":"pending", "intervalSeconds":POLL_SECONDS, "retryAfterMs":POLL_SECONDS * 1000}),
                );
            }
            Callback::Declined => {
                self.drop_attempt(attempt_id);
                return Ok(
                    json!({"status":"access_denied", "error":"ChizuiLogin was cancelled or failed"}),
                );
            }
            Callback::Code(code) => code,
        };
        self.redeem_chizui_code(&code, listener)
            .and_then(|session| {
                self.check_device_attempt(attempt_id)?;
                Ok(self.authorize_attempt(attempt_id, session))
            })
            // The code works once, so polling this attempt again cannot succeed.
            .inspect_err(|_| self.drop_attempt(attempt_id))
    }

    fn redeem_chizui_code(
        &self,
        code: &str,
        listener: &TcpListener,
    ) -> Result<AuthSession, ServiceError> {
        let code = code.strip_prefix("CHIZUI_").unwrap_or(code);
        // Servers from before the exchange step put the token itself in the callback.
        let token = if code.starts_with("ctc_") {
            let port = listener.local_addr().map_or(0, |address| address.port());
            let request = self
                .client
                .post(format!("{}/api/auth/exchange", self.endpoints.chizui))
                .json(&json!({"code":code, "callbackPort":port}));
            required_string(
                &chizui_answer(request, "ChizuiLogin code exchange failed")?,
                "token",
            )?
        } else {
            code.to_owned()
        };
        self.fetch_chizui_session(&token, None)
    }

    fn fetch_chizui_session(
        &self,
        token: &str,
        user_id: Option<&str>,
    ) -> Result<AuthSession, ServiceError> {
        let mut request = self
            .client
            .get(format!("{}/api/gfn/tokens", self.endpoints.chizui))
            .bearer_auth(token);
        if let Some(user_id) = user_id {
            request = request.query(&[("gfn_user_id", user_id)]);
        }
        let mut session = session_from(chizui_answer(
            request,
            "ChizuiLogin session request failed",
        )?)?;
        session.provider = session.provider.normalize();
        session.chizui_jwt_token = Some(token.to_owned());
        Ok(session)
    }

    pub(super) fn renew_from_chizui(
        &self,
        session: &AuthSession,
        token: &str,
    ) -> Result<AuthSession, ServiceError> {
        let mut renewed = self.fetch_chizui_session(token, Some(&session.user.user_id))?;
        if renewed.user.user_id != session.user.user_id {
            return Err(ServiceError {
                code: "session_identity_mismatch",
                message: "ChizuiLogin returned a different account".to_owned(),
            });
        }
        if renewed.tokens.expires_at <= now_ms() + TOKEN_REFRESH_WINDOW_MS {
            return Err(ServiceError {
                code: "session_refresh_failed",
                message: "ChizuiLogin could not renew the session yet".to_owned(),
            });
        }
        renewed.provider = session.provider.clone();
        self.store_refreshed_session(renewed)
    }
}

fn chizui_answer(
    request: reqwest::blocking::RequestBuilder,
    context: &str,
) -> Result<Value, ServiceError> {
    let response = request
        .timeout(REQUEST_TIMEOUT)
        .header(ACCEPT, "application/json")
        .send()
        .map_err(|error| ServiceError::network(context, error))?;
    let status = response.status();
    if !status.is_success() {
        // Without the server's own words: naming a revoked grant would delete the saved account.
        return Err(ServiceError {
            code: if status.as_u16() == 401 {
                "http_unauthorized"
            } else {
                "upstream_error"
            },
            message: format!("{context} ({status})"),
        });
    }
    bounded_auth_response(response)
}
