use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::auth::imap_auth::{self, AuthResult};
use crate::auth::session::{SessionState, SessionStore};
use crate::auth::sso::{SsoTicket, TicketStore};
use crate::auth::user_data;
use crate::config::AppConfig;
use crate::db;

pub const BROWSER_COOKIE: &str = "oxi_browser";

/// JSON body expected on `POST /api/auth/login`.
#[derive(Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
    #[serde(default)]
    pub remember: bool,
    pub imap_host: Option<String>,
    pub imap_port: Option<u16>,
    #[serde(default = "default_tls")]
    pub imap_tls: bool,
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
    #[serde(default = "default_tls")]
    pub smtp_tls: bool,
    pub browser_id: Option<String>,
}
fn default_tls() -> bool {
    true
}

fn same_site_policy(config: &AppConfig) -> &'static str {
    if config.environment == "development" && config.cors_origin.is_some() {
        "Lax"
    } else {
        "Strict"
    }
}

fn cookie_path(config: &AppConfig) -> &str {
    config.normalized_base_path()
}

fn browser_cookie(browser_id: &str, max_age_secs: u64, secure: bool, same_site: &str, path: &str) -> String {
    let secure_flag = if secure { " Secure;" } else { "" };
    format!(
        "{}={};{} SameSite={}; Path={}; Max-Age={}",
        BROWSER_COOKIE, browser_id, secure_flag, same_site, path, max_age_secs
    )
}

fn account_session_cookie(account_id: &str, token: &str, max_age_secs: u64, secure: bool, same_site: &str, path: &str) -> String {
    let secure_flag = if secure { " Secure;" } else { "" };
    format!(
        "oxi_session_{}={};{} HttpOnly; SameSite={}; Path={}; Max-Age={}",
        account_id, token, secure_flag, same_site, path, max_age_secs
    )
}

fn clearing_browser_cookie(secure: bool, same_site: &str, path: &str) -> String {
    let secure_flag = if secure { " Secure;" } else { "" };
    format!(
        "{}=;{} HttpOnly; SameSite={}; Path={}; Max-Age=0",
        BROWSER_COOKIE, secure_flag, same_site, path
    )
}

fn clearing_account_cookie(account_id: &str, secure: bool, same_site: &str, path: &str) -> String {
    let secure_flag = if secure { " Secure;" } else { "" };
    format!(
        "oxi_session_{}=;{} HttpOnly; SameSite={}; Path={}; Max-Age=0",
        account_id, secure_flag, same_site, path
    )
}

fn extract_browser_id(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|cookie| {
            for segment in cookie.split(';') {
                let trimmed = segment.trim();
                if let Some(id) = trimmed.strip_prefix("oxi_browser=") {
                    let id = id.trim();
                    if !id.is_empty() {
                        return Some(id.to_string());
                    }
                }
            }
            None
        })
}

fn extract_session_cookies(headers: &axum::http::HeaderMap) -> Vec<(String, String)> {
    let prefix = "oxi_session_";
    let mut sessions = Vec::new();
    
    for cookie in headers.get_all("cookie").iter().filter_map(|v| v.to_str().ok()) {
        for segment in cookie.split(';') {
            let trimmed = segment.trim();
            if let Some(rest) = trimmed.strip_prefix(prefix)
                && let Some(eq_pos) = rest.find('=')
            {
                let account_id = &rest[..eq_pos];
                let token = &rest[eq_pos + 1..];
                if !account_id.is_empty() && !token.is_empty() {
                    sessions.push((account_id.to_string(), token.to_string()));
                }
            }
        }
    }
    sessions
}

/// `POST /api/auth/login`
///
/// Validates the user's credentials against the configured IMAP server.
/// On success, creates a session, provisions the user's data directory,
/// and returns session cookies.
pub async fn login(
    Extension(store): Extension<Arc<SessionStore>>,
    Extension(config): Extension<Arc<AppConfig>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<LoginRequest>,
) -> Response {
    if body.email.trim().is_empty() || body.password.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            [("content-type", "application/json")],
            serde_json::json!({
                "error": {
                    "code": "BAD_REQUEST",
                    "message": "Email and password are required",
                    "status": 400
                }
            })
            .to_string(),
        )
            .into_response();
    }

    let imap_host = body.imap_host.clone().or(config.imap_host.clone());
    let Some(imap_host) = imap_host else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [("content-type", "application/json")],
            serde_json::json!({
                "error": {
                    "code": "SERVICE_UNAVAILABLE",
                    "message": "IMAP server not configured",
                    "status": 503
                }
            })
            .to_string(),
        )
            .into_response();
    };

    let smtp_host = body.smtp_host.clone().or(config.smtp_host.clone());
    let smtp_host = smtp_host.unwrap_or_else(|| imap_host.clone());

    let imap_port = body.imap_port.unwrap_or(config.imap_port);
    let imap_tls = body.imap_tls;
    let smtp_port = body.smtp_port.unwrap_or(config.smtp_port);
    let smtp_tls = body.smtp_tls;

    let result = imap_auth::validate_imap_credentials(
        &imap_host,
        imap_port,
        imap_tls,
        &body.email,
        &body.password,
    )
    .await;

    match result {
        AuthResult::Success => {
            let provided_browser_id = body.browser_id.clone().or_else(|| extract_browser_id(&headers));
            
            if let Some(ref browser_id) = provided_browser_id {
                let existing_accounts = store.get_browser_accounts(browser_id);
                let duplicate = existing_accounts.iter().find(|a| {
                    a.email == body.email && a.imap_host == imap_host
                });
                
                if let Some(dup) = duplicate {
                    tracing::debug!(
                        email = %body.email,
                        imap_host = %imap_host,
                        existing_account_id = %dup.account_id,
                        "login: duplicate account detected"
                    );
                    return (
                        StatusCode::CONFLICT,
                        [("content-type", "application/json")],
                        serde_json::json!({
                            "error": {
                                "code": "DUPLICATE_ACCOUNT",
                                "message": "This account is already logged in",
                                "status": 409
                            }
                        })
                        .to_string(),
                    )
                        .into_response();
                }
            }
            
            let user_hash = user_data::hash_email(&body.email);
            if let Err(e) = user_data::provision_user_data(&config.data_dir, &user_hash) {
                tracing::error!(error = %e, "failed to provision user data directory");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    [("content-type", "application/json")],
                    serde_json::json!({
                        "error": {
                            "code": "INTERNAL_ERROR",
                            "message": "Failed to provision user data",
                            "status": 500
                        }
                    })
                    .to_string(),
                )
                    .into_response();
            }

            if let Ok(conn) = db::pool::open_user_db(&config.data_dir, &user_hash) {
                match db::identities::has_identities(&conn) {
                    Ok(false) => {
                        let default_identity = db::identities::CreateIdentity {
                            email: body.email.clone(),
                            display_name: String::new(),
                            signature_html: String::new(),
                            is_default: true,
                        };
                        if let Err(e) = db::identities::create_identity(&conn, &default_identity) {
                            tracing::warn!(error = %e, "Failed to auto-create default identity");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "Failed to check for existing identities");
                    }
                    _ => {}
                }
            }

            const REMEMBER_ME_HOURS: u64 = 30 * 24;
            let session_hours = if body.remember {
                REMEMBER_ME_HOURS
            } else {
                config.session_timeout_hours
            };

            let browser_id = provided_browser_id.clone().unwrap_or_else(|| store.create_browser());
            tracing::debug!(
                email = %body.email,
                provided_browser_id = ?provided_browser_id,
                effective_browser_id = %browser_id,
                "login: creating session"
            );

            let (token, account_id) = store.add_account_to_browser(
                &browser_id,
                body.email.clone(),
                body.password,
                user_hash,
                imap_host.clone(),
                imap_port,
                imap_tls,
                smtp_host.clone(),
                smtp_port,
                smtp_tls,
            );

            let max_age = session_hours * 3600;
            let secure = config.environment != "development";
            let same_site = same_site_policy(&config);
            let path = cookie_path(&config);
            let browser_cookie_header = browser_cookie(&browser_id, max_age, secure, same_site, path);
            let session_cookie_header = account_session_cookie(&account_id, &token, max_age, secure, same_site, path);

            let response = (
                StatusCode::CREATED,
                [("content-type", "application/json")],
                serde_json::json!({
                    "account": {
                        "id": account_id,
                        "email": body.email,
                        "imapHost": imap_host,
                        "smtpHost": smtp_host
                    }
                })
                .to_string(),
            )
                .into_response();

            let mut response = response;
            let headers = response.headers_mut();
            if let Ok(header_value) = browser_cookie_header.parse() {
                headers.append("set-cookie", header_value);
            }
            if let Ok(header_value) = session_cookie_header.parse() {
                headers.append("set-cookie", header_value);
            }

            response
        }
        AuthResult::InvalidCredentials => (
            StatusCode::UNAUTHORIZED,
            [("content-type", "application/json")],
            serde_json::json!({
                "error": {
                    "code": "UNAUTHORIZED",
                    "message": "Invalid email or password",
                    "status": 401
                }
            })
            .to_string(),
        )
            .into_response(),
        AuthResult::ServerUnreachable(msg) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [("content-type", "application/json")],
            serde_json::json!({
                "error": {
                    "code": "SERVER_UNREACHABLE",
                    "message": msg,
                    "status": 503
                }
            })
            .to_string(),
        )
            .into_response(),
    }
}

/// `GET /api/auth/session`
///
/// Returns the current user's session information. Requires authentication
/// (the `auth_guard` middleware injects `SessionState` into extensions).
pub async fn get_session(Extension(session): Extension<SessionState>) -> Response {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        serde_json::json!({ "user": { "email": session.email } }).to_string(),
    )
        .into_response()
}

pub async fn list_accounts(
    Extension(store): Extension<Arc<SessionStore>>,
    Extension(config): Extension<Arc<AppConfig>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let secure = config.environment != "development";
    let same_site = same_site_policy(&config);

    let browser_id = extract_browser_id(&headers);

    let Some(browser_id) = browser_id else {
        tracing::debug!("list_accounts: no browser_id cookie found");
        return (
            StatusCode::OK,
            [("content-type", "application/json")],
            serde_json::json!({ "accounts": [], "browserSessionExpired": true }).to_string(),
        )
            .into_response();
    };

    let browser_exists = store.browser_exists(&browser_id);
    if !browser_exists {
        tracing::debug!(browser_id = %browser_id, "list_accounts: browser_id not found on server");
        let clear_browser = clearing_browser_cookie(secure, same_site, cookie_path(&config));
        return (
            StatusCode::OK,
            [
                ("content-type", "application/json"),
                ("set-cookie", &clear_browser),
            ],
            serde_json::json!({ "accounts": [], "browserSessionExpired": true }).to_string(),
        )
            .into_response();
    }

    let session_cookies = extract_session_cookies(&headers);
    let session_map: std::collections::HashMap<String, String> = session_cookies.into_iter().collect();
    
    let browser_accounts = store.get_browser_accounts(&browser_id);
    let browser_account_ids: Vec<String> = browser_accounts
        .iter()
        .map(|s| s.account_id.clone())
        .collect();
    
    let mut valid_accounts: Vec<serde_json::Value> = Vec::new();
    let mut clear_cookies: Vec<String> = Vec::new();
    
    for session in &browser_accounts {
        if let Some(token) = session_map.get(&session.account_id) {
            if let Some(valid_session) = store.get(token) {
                valid_accounts.push(serde_json::json!({
                    "id": valid_session.account_id,
                    "email": valid_session.email,
                    "imapHost": valid_session.imap_host,
                    "smtpHost": valid_session.smtp_host
                }));
            } else {
                store.remove_account(&session.account_id);
                clear_cookies.push(clearing_account_cookie(&session.account_id, secure, same_site, cookie_path(&config)));
            }
        } else {
            store.remove_account(&session.account_id);
        }
    }

    for account_id in session_map.keys() {
        if !browser_account_ids.contains(account_id) {
            clear_cookies.push(clearing_account_cookie(account_id, secure, same_site, cookie_path(&config)));
        }
    }

    if valid_accounts.is_empty() {
        tracing::debug!(
            browser_id = %browser_id,
            "list_accounts: no valid accounts found"
        );
        let clear_browser = clearing_browser_cookie(secure, same_site, cookie_path(&config));
        let body = serde_json::json!({ "accounts": [], "browserSessionExpired": true }).to_string();
        
        let mut response = axum::response::Response::new(axum::body::Body::from(body));
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        response.headers_mut().append(
            axum::http::header::SET_COOKIE,
            axum::http::HeaderValue::from_str(&clear_browser).unwrap(),
        );
        for cookie in clear_cookies {
            response.headers_mut().append(
                axum::http::header::SET_COOKIE,
                axum::http::HeaderValue::from_str(&cookie).unwrap(),
            );
        }
        return response;
    }

    tracing::debug!(
        browser_id = %browser_id,
        account_count = valid_accounts.len(),
        accounts = ?valid_accounts.iter().filter_map(|a| a.get("email").and_then(|e| e.as_str())).collect::<Vec<_>>(),
        "list_accounts: returning valid accounts"
    );

    let body = serde_json::json!({ "accounts": valid_accounts }).to_string();
    let mut response = axum::response::Response::new(axum::body::Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    for cookie in clear_cookies {
        response.headers_mut().append(
            axum::http::header::SET_COOKIE,
            axum::http::HeaderValue::from_str(&cookie).unwrap(),
        );
    }
    response
}

pub async fn remove_account(
    Extension(store): Extension<Arc<SessionStore>>,
    Extension(config): Extension<Arc<AppConfig>>,
    Path(account_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    let browser_id = extract_browser_id(&headers);

    let Some(browser_id) = browser_id else {
        return (
            StatusCode::UNAUTHORIZED,
            [("content-type", "application/json")],
            serde_json::json!({
                "error": {
                    "code": "UNAUTHORIZED",
                    "message": "No browser session",
                    "status": 401
                }
            })
            .to_string(),
        )
            .into_response();
    };

    let browser_accounts = store.get_browser_accounts(&browser_id);
    let account_belongs_to_browser = browser_accounts
        .iter()
        .any(|s| s.account_id == account_id);

    if !account_belongs_to_browser {
        return (
            StatusCode::FORBIDDEN,
            [("content-type", "application/json")],
            serde_json::json!({
                "error": {
                    "code": "FORBIDDEN",
                    "message": "Account does not belong to this browser session",
                    "status": 403
                }
            })
            .to_string(),
        )
            .into_response();
    }

    store.remove_account(&account_id);

    let secure = config.environment != "development";
    let same_site = same_site_policy(&config);
    let cookie = clearing_account_cookie(&account_id, secure, same_site, cookie_path(&config));

    (
        StatusCode::OK,
        [
            ("content-type", "application/json"),
            ("set-cookie", &cookie),
        ],
        serde_json::json!({ "status": "logged_out" }).to_string(),
    )
        .into_response()
}

/// `POST /api/auth/logout`
///
/// Removes the current session from the store and clears the session cookie.
/// Requires authentication.
pub async fn logout(
    Extension(store): Extension<Arc<SessionStore>>,
    Extension(config): Extension<Arc<AppConfig>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let browser_id = extract_browser_id(&headers);

    let mut cookies_to_clear: Vec<String> = Vec::new();

    let secure = config.environment != "development";
    let same_site = same_site_policy(&config);

    if let Some(ref browser_id) = browser_id {
        let accounts = store.get_browser_accounts(browser_id);
        for account in accounts {
            cookies_to_clear.push(clearing_account_cookie(
                &account.account_id,
                secure,
                same_site,
                cookie_path(&config),
            ));
        }
        store.remove_browser(browser_id);
    }

    cookies_to_clear.push(clearing_browser_cookie(secure, same_site, cookie_path(&config)));

    let response = (
        StatusCode::OK,
        [("content-type", "application/json")],
        serde_json::json!({ "status": "logged_out" }).to_string(),
    )
        .into_response();

    let mut response = response;
    let headers = response.headers_mut();
    for cookie in cookies_to_clear {
        if let Ok(header_value) = cookie.parse() {
            headers.append("set-cookie", header_value);
        }
    }

    response
}

/// JSON body expected on `POST /api/auth/sso-ticket`.
#[derive(Deserialize)]
pub struct SsoTicketRequest {
    pub email: String,
    pub password: String,
    pub imap_host: Option<String>,
    pub imap_port: Option<u16>,
    #[serde(default = "default_tls")]
    pub imap_tls: bool,
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
    #[serde(default = "default_tls")]
    pub smtp_tls: bool,
}

fn sso_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        [("content-type", "application/json")],
        serde_json::json!({
            "error": { "code": code, "message": message, "status": status.as_u16() }
        })
        .to_string(),
    )
        .into_response()
}

/// Percent-encode a value for a query string (RFC 3986 unreserved set).
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `POST /api/auth/sso-ticket` — server-to-server credential exchange.
///
/// A trusted backend (the mail-rag UI) posts the mailbox credentials with the
/// shared `X-Oxi-Sso-Secret` header. Credentials are validated against IMAP
/// exactly like a normal login and the user data is provisioned, but no
/// session cookies are issued here. Instead a single-use ticket (60 s TTL)
/// is returned; the visitor's browser redeems it at `GET /api/auth/sso/{ticket}`.
/// The password never travels through the browser.
pub async fn sso_ticket(
    Extension(config): Extension<Arc<AppConfig>>,
    Extension(tickets): Extension<Arc<TicketStore>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<SsoTicketRequest>,
) -> Response {
    let Some(secret) = config
        .sso_shared_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return sso_error(StatusCode::NOT_FOUND, "SSO_DISABLED", "SSO is not configured");
    };

    let provided = headers
        .get("x-oxi-sso-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if provided != secret {
        return sso_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "Invalid SSO secret");
    }

    if body.email.trim().is_empty() || body.password.is_empty() {
        return sso_error(StatusCode::BAD_REQUEST, "BAD_REQUEST", "Email and password are required");
    }

    let imap_host = body.imap_host.clone().or(config.imap_host.clone());
    let Some(imap_host) = imap_host else {
        return sso_error(StatusCode::SERVICE_UNAVAILABLE, "SERVICE_UNAVAILABLE", "IMAP server not configured");
    };
    let smtp_host = body
        .smtp_host
        .clone()
        .or(config.smtp_host.clone())
        .unwrap_or_else(|| imap_host.clone());
    let imap_port = body.imap_port.unwrap_or(config.imap_port);
    let smtp_port = body.smtp_port.unwrap_or(config.smtp_port);

    match imap_auth::validate_imap_credentials(
        &imap_host,
        imap_port,
        body.imap_tls,
        &body.email,
        &body.password,
    )
    .await
    {
        AuthResult::Success => {}
        AuthResult::InvalidCredentials => {
            return sso_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "Invalid email or password");
        }
        AuthResult::ServerUnreachable(msg) => {
            return sso_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                &format!("IMAP unreachable: {msg}"),
            );
        }
    }

    let user_hash = user_data::hash_email(&body.email);
    if let Err(e) = user_data::provision_user_data(&config.data_dir, &user_hash) {
        tracing::error!(error = %e, "sso: failed to provision user data");
        return sso_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", "Failed to provision user data");
    }

    // Mirror login: auto-create a default identity for brand-new users.
    if let Ok(conn) = db::pool::open_user_db(&config.data_dir, &user_hash) {
        match db::identities::has_identities(&conn) {
            Ok(false) => {
                let default_identity = db::identities::CreateIdentity {
                    email: body.email.clone(),
                    display_name: String::new(),
                    signature_html: String::new(),
                    is_default: true,
                };
                if let Err(e) = db::identities::create_identity(&conn, &default_identity) {
                    tracing::warn!(error = %e, "sso: failed to auto-create default identity");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "sso: failed to check for existing identities");
            }
            _ => {}
        }
    }

    let ticket = SessionStore::generate_token();
    tickets.insert(
        ticket.clone(),
        SsoTicket {
            email: body.email.clone(),
            password: body.password,
            imap_host: imap_host.clone(),
            imap_port,
            imap_tls: body.imap_tls,
            smtp_host: smtp_host.clone(),
            smtp_port,
            smtp_tls: body.smtp_tls,
            expires_at: Instant::now() + TicketStore::TTL,
        },
    );

    (
        StatusCode::CREATED,
        [("content-type", "application/json")],
        serde_json::json!({ "ticket": ticket, "expires_in": TicketStore::TTL.as_secs() })
            .to_string(),
    )
        .into_response()
}

/// `GET /api/auth/sso/{ticket}` — browser-side redemption of an SSO ticket.
///
/// Consumes the ticket (single use), joins or creates the account session for
/// the visitor's existing browser binding, sets the session cookies and
/// redirects into `/mail` — optionally deep-linking to `?folder=&uid=`.
/// Invalid or expired tickets fall back to the login page.
pub async fn sso_exchange(
    Extension(store): Extension<Arc<SessionStore>>,
    Extension(config): Extension<Arc<AppConfig>>,
    Extension(tickets): Extension<Arc<TicketStore>>,
    Path(ticket): Path<String>,
    headers: axum::http::HeaderMap,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    // normalized_base_path() yields "/" for a root deployment; trim it so the
    // Location values below are "/login" and "/?…" rather than "//login".
    let base = config.normalized_base_path().trim_end_matches('/');

    let Some(entry) = tickets.consume(&ticket) else {
        // Unknown, used or expired ticket → straight to the login page.
        return (
            StatusCode::FOUND,
            [(axum::http::header::LOCATION, format!("{base}/login").as_str())],
            "",
        )
            .into_response();
    };

    // Keep the visitor's existing browser binding when present so the SSO
    // account joins their oxi browser instead of replacing it.
    let existing_browser = extract_browser_id(&headers).filter(|id| store.browser_exists(id));
    let (browser_id, browser_is_new) = match existing_browser {
        Some(id) => (id, false),
        None => (store.create_browser(), true),
    };

    // NOTE: add_account_to_browser returns (SessionId, AccountId) — token
    // FIRST. Keep this destructuring in sync or the session cookie would be
    // issued with name and value swapped.
    let (account_id, token): (String, String) =
        match store.find_account_token(&browser_id, &entry.email, &entry.imap_host) {
            Some((aid, tok)) => (aid, tok),
            None => {
                let (new_token, new_account_id) = store.add_account_to_browser(
                    &browser_id,
                    entry.email.clone(),
                    entry.password,
                    user_data::hash_email(&entry.email),
                    entry.imap_host.clone(),
                    entry.imap_port,
                    entry.imap_tls,
                    entry.smtp_host.clone(),
                    entry.smtp_port,
                    entry.smtp_tls,
                );
                (new_account_id, new_token)
            }
        };

    let mut location = format!("{base}/");
    let mut query_parts: Vec<String> = Vec::new();
    if let Some(folder) = params.get("folder").filter(|f| !f.is_empty()) {
        query_parts.push(format!("folder={}", percent_encode(folder)));
    }
    if let Some(uid) = params.get("uid").filter(|u| !u.is_empty()) {
        query_parts.push(format!("uid={}", percent_encode(uid)));
    }
    // Always tell the frontend which account the deep link belongs to: the
    // visitor may have another account active in this browser, and the
    // folder/uid only exist for the SSO'd one.
    query_parts.push(format!("account={}", percent_encode(&account_id)));
    location.push('?');
    location.push_str(&query_parts.join("&"));

    let max_age = config.session_timeout_hours * 3600;
    let secure = config.environment != "development";
    // SSO entry is a cross-site top-level navigation: with Strict the browser
    // would never present (or keep useful) cookies here and every click would
    // create a fresh account. Lax lets cookies ride top-level GET navigations;
    // state-changing routes remain protected by the X-Requested-With CSRF check.
    let same_site = "Lax";
    let path = cookie_path(&config);

    let mut response = (
        StatusCode::FOUND,
        [(axum::http::header::LOCATION, location.as_str())],
        "",
    )
        .into_response();
    let headers = response.headers_mut();
    if browser_is_new {
        if let Ok(header_value) = browser_cookie(&browser_id, max_age, secure, same_site, path).parse() {
            headers.append("set-cookie", header_value);
        }
    }
    if let Ok(header_value) = account_session_cookie(&account_id, &token, max_age, secure, same_site, path).parse() {
        headers.append("set-cookie", header_value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize)]
    struct UserResponse {
        user: UserInfo,
    }

    #[derive(Serialize)]
    struct UserInfo {
        email: String,
    }

    #[derive(Serialize)]
    struct LogoutResponse {
        status: &'static str,
    }

    #[test]
    fn user_response_serialization() {
        let resp = UserResponse {
            user: UserInfo {
                email: "test@example.com".to_string(),
            },
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["user"]["email"], "test@example.com");
    }

    #[test]
    fn logout_response_serialization() {
        let resp = LogoutResponse {
            status: "logged_out",
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["status"], "logged_out");
    }

    fn test_config(environment: &str, cors_origin: Option<&str>) -> AppConfig {
        AppConfig {
            host: "127.0.0.1".to_string(),
            port: 3001,
            imap_host: None,
            imap_port: 993,
            smtp_host: None,
            smtp_port: 587,
            tls_enabled: true,
            data_dir: "/data".to_string(),
            session_timeout_hours: 24,
            static_dir: "./static".to_string(),
            environment: environment.to_string(),
            base_path: None,
            serve_static: true,
            cors_origin: cors_origin.map(str::to_string),
            trusted_proxies: None,
            ai_api_url: None,
            ai_api_key: None,
            ai_model: None,
            sso_shared_secret: None,
        }
    }

    #[tokio::test]
    async fn login_reuses_scoped_browser_cookie_when_body_omits_browser_id() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let imap = tokio::spawn(async move {
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                stream.get_mut().write_all(b"* OK test IMAP ready\r\n").await.unwrap();
                let mut command = String::new();
                stream.read_line(&mut command).await.unwrap();
                let tag = command.split_whitespace().next().unwrap();
                let response = format!("{tag} OK LOGIN completed\r\n");
                stream.get_mut().write_all(response.as_bytes()).await.unwrap();
                command.clear();
                stream.read_line(&mut command).await.unwrap();
                let tag = command.split_whitespace().next().unwrap();
                let response = format!("* BYE logging out\r\n{tag} OK LOGOUT completed\r\n");
                stream.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
        });

        let data_dir = tempfile::tempdir().unwrap();
        let mut config = test_config("development", Some("http://localhost:3000"));
        config.base_path = Some("/oxi".to_string());
        config.data_dir = data_dir.path().to_str().unwrap().to_string();
        let config = Arc::new(config);
        let store = Arc::new(SessionStore::new(std::time::Duration::from_secs(3600)));
        let request = |email: &str| LoginRequest {
            email: email.to_string(),
            password: "password".to_string(),
            remember: false,
            imap_host: Some("127.0.0.1".to_string()),
            imap_port: Some(port),
            imap_tls: false,
            smtp_host: Some("127.0.0.1".to_string()),
            smtp_port: None,
            smtp_tls: false,
            browser_id: None,
        };

        let first = login(
            Extension(store.clone()), Extension(config.clone()),
            axum::http::HeaderMap::new(), Json(request("first@example.com")),
        ).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let cookie = first.headers().get_all("set-cookie").iter()
            .map(|value| value.to_str().unwrap())
            .find(|value| value.starts_with("oxi_browser="))
            .unwrap();
        assert!(cookie.contains("Path=/oxi;"));
        let cookie_pair = cookie.split(';').next().unwrap();
        let browser_id = cookie_pair.strip_prefix("oxi_browser=").unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("cookie", cookie_pair.parse().unwrap());

        let second = login(
            Extension(store.clone()), Extension(config.clone()),
            headers.clone(), Json(request("second@example.com")),
        ).await;
        assert_eq!(second.status(), StatusCode::CREATED);
        assert!(second.headers().get_all("set-cookie").iter()
            .any(|value| value.to_str().unwrap().starts_with(&format!("{cookie_pair};"))));
        let accounts = store.get_browser_accounts(browser_id);
        assert_eq!(accounts.len(), 2);
        assert!(accounts.iter().any(|account| account.email == "first@example.com"));
        assert!(accounts.iter().any(|account| account.email == "second@example.com"));

        let duplicate = login(
            Extension(store.clone()), Extension(config),
            headers, Json(request("second@example.com")),
        ).await;
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);
        assert_eq!(store.get_browser_accounts(browser_id).len(), 2);
        imap.await.unwrap();
    }

    #[test]
    fn issued_and_clearing_cookies_use_the_normalized_base_path() {
        for (base_path, expected_path) in [
            (None, "/"),
            (Some(""), "/"),
            (Some("/"), "/"),
            (Some("/oxi"), "/oxi"),
        ] {
            let mut config = test_config("development", None);
            config.base_path = base_path.map(str::to_string);
            let path = cookie_path(&config);
            let cookies = [
                browser_cookie("browser", 3600, false, "Strict", path),
                account_session_cookie("account", "token", 3600, false, "Strict", path),
                clearing_browser_cookie(false, "Strict", path),
                clearing_account_cookie("account", false, "Strict", path),
            ];

            for cookie in cookies {
                let path_attribute = cookie
                    .split(';')
                    .map(str::trim)
                    .find_map(|attribute| attribute.strip_prefix("Path="));
                assert_eq!(path_attribute, Some(expected_path), "{base_path:?}: {cookie}");
            }
        }
    }

    #[test]
    fn same_site_is_lax_for_development_cross_origin() {
        let config = test_config("development", Some("http://localhost:3000"));
        assert_eq!(same_site_policy(&config), "Lax");

        let cookie = browser_cookie("browser", 3600, false, same_site_policy(&config), cookie_path(&config));
        assert!(cookie.contains("SameSite=Lax"));
    }

    #[test]
    fn same_site_stays_strict_outside_development() {
        let config = test_config("production", Some("https://app.example.com"));
        assert_eq!(same_site_policy(&config), "Strict");

        let cookie = browser_cookie("browser", 3600, true, same_site_policy(&config), cookie_path(&config));
        assert!(cookie.contains("SameSite=Strict"));
    }

    fn sso_test_config() -> AppConfig {
        let mut config = test_config("production", None);
        config.sso_shared_secret = Some("test-secret".to_string());
        config
    }

    fn ticket_entry(email: &str) -> SsoTicket {
        SsoTicket {
            email: email.to_string(),
            password: "pw".to_string(),
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: 465,
            smtp_tls: true,
            expires_at: Instant::now() + TicketStore::TTL,
        }
    }

    fn sso_request(email: &str) -> SsoTicketRequest {
        SsoTicketRequest {
            email: email.to_string(),
            password: "pw".to_string(),
            imap_host: Some("imap.example.com".to_string()),
            imap_port: Some(993),
            imap_tls: true,
            smtp_host: Some("smtp.example.com".to_string()),
            smtp_port: Some(465),
            smtp_tls: true,
        }
    }

    #[tokio::test]
    async fn sso_ticket_disabled_without_secret() {
        let config = Arc::new(test_config("production", None));
        let tickets = Arc::new(TicketStore::default());
        let response = sso_ticket(
            Extension(config),
            Extension(tickets),
            axum::http::HeaderMap::new(),
            Json(sso_request("a@b.com")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn sso_ticket_rejects_wrong_secret() {
        let config = Arc::new(sso_test_config());
        let tickets = Arc::new(TicketStore::default());
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-oxi-sso-secret",
            axum::http::HeaderValue::from_static("nope"),
        );
        let response = sso_ticket(
            Extension(config),
            Extension(tickets.clone()),
            headers,
            Json(sso_request("a@b.com")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(tickets.is_empty());
    }

    #[tokio::test]
    async fn sso_exchange_unknown_ticket_goes_to_login() {
        let store = Arc::new(SessionStore::new(std::time::Duration::from_secs(3600)));
        let config = Arc::new(sso_test_config());
        let tickets = Arc::new(TicketStore::default());
        let response = sso_exchange(
            Extension(store),
            Extension(config),
            Extension(tickets),
            Path("bogus".to_string()),
            axum::http::HeaderMap::new(),
            Query(std::collections::HashMap::new()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers().get("location").unwrap(), "/login");
    }

    #[tokio::test]
    async fn sso_exchange_redeems_ticket_sets_cookies_and_redirects() {
        let store = Arc::new(SessionStore::new(std::time::Duration::from_secs(3600)));
        let config = Arc::new(sso_test_config());
        let tickets = Arc::new(TicketStore::default());
        tickets.insert("t1".to_string(), ticket_entry("lt.arh@idgrup.ro"));

        let params = std::collections::HashMap::from([
            ("folder".to_string(), "INBOX.westgate.H5".to_string()),
            ("uid".to_string(), "42".to_string()),
        ]);
        let response = sso_exchange(
            Extension(store.clone()),
            Extension(config.clone()),
            Extension(tickets.clone()),
            Path("t1".to_string()),
            axum::http::HeaderMap::new(),
            Query(params),
        )
        .await;

        assert_eq!(response.status(), StatusCode::FOUND);
        let location = response.headers().get("location").unwrap().to_str().unwrap().to_string();
        assert!(location.starts_with("/?"), "got {location}");
        assert!(location.contains("folder=INBOX.westgate.H5"), "got {location}");
        assert!(location.contains("uid=42"), "got {location}");
        assert!(location.contains("account="), "missing account activation param: {location}");

        let cookies: Vec<String> = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        assert!(
            cookies.iter().any(|c| c.starts_with("oxi_browser=")),
            "missing browser cookie: {cookies:?}"
        );
        assert!(
            cookies.iter().any(|c| c.starts_with("oxi_session_") && c.contains("HttpOnly")),
            "missing session cookie: {cookies:?}"
        );

        // The session cookie must carry the REAL account_id in its name and
        // the REAL token as value — a swap here silently breaks every
        // authenticated request (the store then reports the session expired).
        let session_cookie = cookies.iter()
            .find(|c| c.starts_with("oxi_session_"))
            .expect("session cookie");
        let pair = session_cookie.split(';').next().expect("cookie pair");
        let (name, value) = pair.split_once('=').expect("cookie name=value");
        let account_from_name = name.strip_prefix("oxi_session_").expect("cookie prefix");
        let session = store.get(value).expect("cookie value must resolve to a live session");
        assert_eq!(
            session.account_id, account_from_name,
            "session cookie name/value are swapped!"
        );

        // Single use: the second redemption bounces to the login page.
        let second = sso_exchange(
            Extension(store.clone()),
            Extension(config),
            Extension(tickets),
            Path("t1".to_string()),
            axum::http::HeaderMap::new(),
            Query(std::collections::HashMap::new()),
        )
        .await;
        assert_eq!(second.headers().get("location").unwrap(), "/login");
    }

    #[tokio::test]
    async fn sso_exchange_reuses_existing_account_for_same_mailbox() {
        let store = Arc::new(SessionStore::new(std::time::Duration::from_secs(3600)));
        let config = Arc::new(sso_test_config());
        let tickets = Arc::new(TicketStore::default());

        let browser = store.create_browser();
        let (token, account_id) = store.add_account_to_browser(
            &browser,
            "lt.arh@idgrup.ro".to_string(),
            "pw".to_string(),
            user_data::hash_email("lt.arh@idgrup.ro"),
            "imap.example.com".to_string(),
            993,
            true,
            "smtp.example.com".to_string(),
            465,
            true,
        );
        tickets.insert("t2".to_string(), ticket_entry("lt.arh@idgrup.ro"));

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "cookie",
            axum::http::HeaderValue::from_str(&format!("oxi_browser={browser}")).unwrap(),
        );
        let response = sso_exchange(
            Extension(store.clone()),
            Extension(config),
            Extension(tickets),
            Path("t2".to_string()),
            headers,
            Query(std::collections::HashMap::new()),
        )
        .await;

        let cookies: Vec<String> = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        // The existing browser binding is kept: no new oxi_browser cookie.
        assert!(
            !cookies.iter().any(|c| c.starts_with("oxi_browser=")),
            "unexpected browser cookie: {cookies:?}"
        );
        // The same account session is reused, with a resolvable cookie pair.
        let session_cookie = cookies.iter()
            .find(|c| c.starts_with("oxi_session_"))
            .expect("session cookie");
        let pair = session_cookie.split(';').next().expect("cookie pair");
        let (name, value) = pair.split_once('=').expect("cookie name=value");
        let account_from_name = name.strip_prefix("oxi_session_").expect("cookie prefix");
        let session = store.get(value).expect("cookie value must resolve to a live session");
        assert_eq!(session.account_id, account_from_name);
        assert_eq!(session.account_id, account_id);
        assert_eq!(value, token);
        assert_eq!(store.get_browser_accounts(&browser).len(), 1);
    }

    #[test]
    fn percent_encode_escapes_everything_but_unreserved() {
        assert_eq!(percent_encode("INBOX.westgate.H5"), "INBOX.westgate.H5");
        assert_eq!(percent_encode("a b/c&d=e"), "a%20b%2Fc%26d%3De");
        let encoded = percent_encode("șerbă");
        assert!(encoded.starts_with("%C8%99"), "got {encoded}");
        assert!(encoded.chars().all(|c| c.is_ascii()));
    }
}
