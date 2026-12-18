//! OAuth 2.1 authorization server for the MCP endpoint, with sign-in delegated
//! to a GitHub OAuth app (replaces mcp-auth-proxy).
//!
//! Flow: Claude discovers /.well-known/oauth-protected-resource, registers
//! itself (dynamic client registration), sends the user to /authorize; we send
//! them on to GitHub; GitHub returns to the callback; if the GitHub login is in
//! allowed_github_users we hand Claude an authorization code, which it trades
//! (with PKCE) at /token for a bearer token that /mcp accepts.

use crate::config::{state_dir, AuthConfig};
use axum::{
    extract::{Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    Form, Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use parking_lot::Mutex;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn random_token(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

fn hash(s: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(s.as_bytes()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Client {
    client_id: String,
    client_name: Option<String>,
    redirect_uris: Vec<String>,
    created: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Grant {
    client_id: String,
    github_user: String,
    expires: u64,
    scope: String,
}

/// Persisted state: clients and (hashed) tokens survive restarts.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    clients: HashMap<String, Client>,
    access: HashMap<String, Grant>,
    refresh: HashMap<String, Grant>,
}

#[derive(Debug, Clone)]
struct Pending {
    client_id: String,
    redirect_uri: String,
    state: Option<String>,
    code_challenge: String,
    scope: String,
    created: u64,
}

#[derive(Debug, Clone)]
struct Code {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    github_user: String,
    scope: String,
    expires: u64,
}

pub struct OAuth {
    pub cfg: AuthConfig,
    pub public_url: String,
    store: Mutex<Store>,
    pending: Mutex<HashMap<String, Pending>>,
    codes: Mutex<HashMap<String, Code>>,
    http: reqwest::Client,
}

pub type Shared = Arc<OAuth>;

impl OAuth {
    pub fn new(cfg: AuthConfig, public_url: String) -> anyhow::Result<Shared> {
        if cfg.github_client_id.is_empty() || cfg.github_client_secret.is_empty() {
            anyhow::bail!(
                "GitHub OAuth app credentials missing: set auth.github_client_id / github_client_secret in the config, \
or BIFROST_GITHUB_CLIENT_ID / BIFROST_GITHUB_CLIENT_SECRET (the start-mcp helpers load them from ~/.config/bifrost/mcp-secrets.env)"
            );
        }
        if cfg.allowed_github_users.is_empty() {
            anyhow::bail!("auth.allowed_github_users is empty: refusing to let any GitHub account in");
        }
        let store = std::fs::read_to_string(state_dir().join("oauth.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Ok(Arc::new(OAuth {
            cfg,
            public_url: public_url.trim_end_matches('/').to_string(),
            store: Mutex::new(store),
            pending: Mutex::new(HashMap::new()),
            codes: Mutex::new(HashMap::new()),
            http: reqwest::Client::builder()
                .user_agent("bifrost-mcp")
                .timeout(Duration::from_secs(20))
                .build()?,
        }))
    }

    fn save(&self) {
        let mut st = self.store.lock();
        let t = now();
        st.access.retain(|_, g| g.expires > t);
        st.refresh.retain(|_, g| g.expires > t);
        let dir = state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("oauth.json");
        if let Ok(text) = serde_json::to_string(&*st) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
                }
                let _ = std::fs::rename(tmp, path);
            }
        }
    }

    pub fn resource_metadata_url(&self) -> String {
        format!("{}/.well-known/oauth-protected-resource", self.public_url)
    }

    fn redirect_allowed(&self, uri: &str) -> bool {
        let Ok(u) = url::Url::parse(uri) else { return false };
        let host = u.host_str().unwrap_or("");
        let local = host == "localhost" || host == "127.0.0.1" || host == "[::1]";
        if u.scheme() != "https" && !(u.scheme() == "http" && local) {
            return false;
        }
        self.cfg.allowed_redirect_hosts.iter().any(|h| h == host || host.ends_with(&format!(".{h}")))
    }

    fn issue(&self, client_id: &str, user: &str, scope: &str) -> serde_json::Value {
        let access = random_token(32);
        let refresh = random_token(32);
        let t = now();
        {
            let mut st = self.store.lock();
            st.access.insert(
                hash(&access),
                Grant { client_id: client_id.into(), github_user: user.into(), expires: t + self.cfg.access_token_ttl_secs, scope: scope.into() },
            );
            st.refresh.insert(
                hash(&refresh),
                Grant { client_id: client_id.into(), github_user: user.into(), expires: t + self.cfg.refresh_token_ttl_secs, scope: scope.into() },
            );
        }
        self.save();
        serde_json::json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": self.cfg.access_token_ttl_secs,
            "refresh_token": refresh,
            "scope": scope,
        })
    }

    /// The GitHub login a bearer token belongs to, if it is valid.
    pub fn check_bearer(&self, token: &str) -> Option<String> {
        let st = self.store.lock();
        let g = st.access.get(&hash(token))?;
        if g.expires <= now() {
            return None;
        }
        // Re-check the allowlist so removing a user locks them out immediately.
        let allowed = self.cfg.allowed_github_users.iter().any(|u| u.eq_ignore_ascii_case(&g.github_user));
        allowed.then(|| g.github_user.clone())
    }
}

fn oauth_error(status: StatusCode, error: &str, desc: &str) -> Response {
    (status, Json(serde_json::json!({"error": error, "error_description": desc}))).into_response()
}

pub async fn protected_resource(State(o): State<Shared>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "resource": format!("{}/mcp", o.public_url),
        "authorization_servers": [o.public_url],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ["mcp"],
        "resource_name": "Bifrost",
    }))
}

pub async fn authorization_server(State(o): State<Shared>) -> Json<serde_json::Value> {
    let b = &o.public_url;
    Json(serde_json::json!({
        "issuer": b,
        "authorization_endpoint": format!("{b}/authorize"),
        "token_endpoint": format!("{b}/token"),
        "registration_endpoint": format!("{b}/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
        "scopes_supported": ["mcp"],
    }))
}

#[derive(Deserialize)]
pub struct RegisterReq {
    redirect_uris: Option<Vec<String>>,
    client_name: Option<String>,
}

pub async fn register(State(o): State<Shared>, Json(req): Json<RegisterReq>) -> Response {
    let uris = req.redirect_uris.unwrap_or_default();
    if uris.is_empty() {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_redirect_uri", "redirect_uris is required");
    }
    if let Some(bad) = uris.iter().find(|u| !o.redirect_allowed(u)) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            &format!("{bad} is not an allowed redirect (auth.allowed_redirect_hosts)"),
        );
    }
    let client = Client { client_id: random_token(16), client_name: req.client_name, redirect_uris: uris, created: now() };
    {
        let mut st = o.store.lock();
        if st.clients.len() > 500 {
            // drop the oldest registrations
            let mut v: Vec<_> = st.clients.values().map(|c| (c.created, c.client_id.clone())).collect();
            v.sort();
            for (_, id) in v.into_iter().take(100) {
                st.clients.remove(&id);
            }
        }
        st.clients.insert(client.client_id.clone(), client.clone());
    }
    o.save();
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "client_id": client.client_id,
            "client_id_issued_at": client.created,
            "client_name": client.client_name,
            "redirect_uris": client.redirect_uris,
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct AuthorizeReq {
    response_type: Option<String>,
    client_id: String,
    redirect_uri: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    scope: Option<String>,
}

pub async fn authorize(State(o): State<Shared>, Query(q): Query<AuthorizeReq>) -> Response {
    let client = o.store.lock().clients.get(&q.client_id).cloned();
    let Some(client) = client else {
        return (StatusCode::BAD_REQUEST, "Unknown client_id: register first").into_response();
    };
    let redirect_uri = match q.redirect_uri {
        Some(r) if client.redirect_uris.contains(&r) => r,
        None if client.redirect_uris.len() == 1 => client.redirect_uris[0].clone(),
        _ => return (StatusCode::BAD_REQUEST, "redirect_uri does not match the registration").into_response(),
    };
    // From here on, errors go back to the client.
    let back = |error: &str| {
        let mut u = url::Url::parse(&redirect_uri).expect("validated at registration");
        u.query_pairs_mut().append_pair("error", error);
        if let Some(s) = &q.state {
            u.query_pairs_mut().append_pair("state", s);
        }
        Redirect::to(u.as_str()).into_response()
    };
    if q.response_type.as_deref() != Some("code") {
        return back("unsupported_response_type");
    }
    let Some(challenge) = q.code_challenge.filter(|c| c.len() >= 43) else {
        return back("invalid_request"); // PKCE is required
    };
    if q.code_challenge_method.as_deref().unwrap_or("S256") != "S256" {
        return back("invalid_request");
    }
    let key = random_token(24);
    {
        let mut p = o.pending.lock();
        let t = now();
        p.retain(|_, v| t - v.created < 600);
        p.insert(
            key.clone(),
            Pending {
                client_id: q.client_id,
                redirect_uri,
                state: q.state,
                code_challenge: challenge,
                scope: q.scope.unwrap_or_else(|| "mcp".into()),
                created: t,
            },
        );
    }
    let mut gh = url::Url::parse("https://github.com/login/oauth/authorize").unwrap();
    gh.query_pairs_mut()
        .append_pair("client_id", &o.cfg.github_client_id)
        .append_pair("redirect_uri", &format!("{}{}", o.public_url, o.cfg.github_callback_path))
        .append_pair("scope", "read:user")
        .append_pair("state", &key)
        .append_pair("allow_signup", "false");
    Redirect::to(gh.as_str()).into_response()
}

#[derive(Deserialize)]
pub struct GithubCallback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn github_callback(State(o): State<Shared>, Query(q): Query<GithubCallback>) -> Response {
    let pending = q.state.as_ref().and_then(|s| o.pending.lock().remove(s));
    let Some(p) = pending else {
        return (StatusCode::BAD_REQUEST, "Sign-in expired or unknown: start again from Claude").into_response();
    };
    let back = |params: &[(&str, &str)]| {
        let mut u = url::Url::parse(&p.redirect_uri).expect("validated");
        for (k, v) in params {
            u.query_pairs_mut().append_pair(k, v);
        }
        if let Some(s) = &p.state {
            u.query_pairs_mut().append_pair("state", s);
        }
        Redirect::to(u.as_str()).into_response()
    };
    if q.error.is_some() {
        return back(&[("error", "access_denied")]);
    }
    let Some(code) = q.code else { return back(&[("error", "access_denied")]) };
    let user = match github_login(&o, &code).await {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!("GitHub sign-in failed: {e}");
            return back(&[("error", "server_error"), ("error_description", "GitHub sign-in failed")]);
        }
    };
    if !o.cfg.allowed_github_users.iter().any(|u| u.eq_ignore_ascii_case(&user)) {
        tracing::warn!("GitHub user {user} is not in allowed_github_users");
        return back(&[("error", "access_denied"), ("error_description", "this GitHub account is not allowed")]);
    }
    tracing::info!("GitHub user {user} signed in for client {}", p.client_id);
    let our_code = random_token(32);
    o.codes.lock().insert(
        our_code.clone(),
        Code {
            client_id: p.client_id.clone(),
            redirect_uri: p.redirect_uri.clone(),
            code_challenge: p.code_challenge.clone(),
            github_user: user,
            scope: p.scope.clone(),
            expires: now() + 300,
        },
    );
    back(&[("code", &our_code)])
}

async fn github_login(o: &OAuth, code: &str) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct Tok {
        access_token: Option<String>,
        error_description: Option<String>,
    }
    let tok: Tok = o
        .http
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", o.cfg.github_client_id.as_str()),
            ("client_secret", o.cfg.github_client_secret.as_str()),
            ("code", code),
            ("redirect_uri", &format!("{}{}", o.public_url, o.cfg.github_callback_path)),
        ])
        .send()
        .await?
        .json()
        .await?;
    let gh_token = tok
        .access_token
        .ok_or_else(|| anyhow::anyhow!("GitHub refused the code: {}", tok.error_description.unwrap_or_default()))?;
    let user: serde_json::Value = o
        .http
        .get("https://api.github.com/user")
        .bearer_auth(&gh_token)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    user["login"].as_str().map(String::from).ok_or_else(|| anyhow::anyhow!("GitHub returned no login"))
}

#[derive(Deserialize)]
pub struct TokenReq {
    grant_type: String,
    code: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
}

pub async fn token(State(o): State<Shared>, headers: HeaderMap, Form(req): Form<TokenReq>) -> Response {
    // client_id from the form, or HTTP Basic auth.
    let basic_id = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Basic "))
        .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.split(':').next().map(|id| urlencoding::decode(id).map(|c| c.into_owned()).unwrap_or_default()));
    let client_id = req.client_id.clone().or(basic_id).unwrap_or_default();
    if !o.store.lock().clients.contains_key(&client_id) {
        return oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", "unknown client");
    }
    match req.grant_type.as_str() {
        "authorization_code" => {
            let Some(code) = req.code.and_then(|c| o.codes.lock().remove(&c)) else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "unknown or used code");
            };
            if code.expires < now() || code.client_id != client_id {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "code expired or not yours");
            }
            if req.redirect_uri.as_deref().is_some_and(|r| r != code.redirect_uri) {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "redirect_uri mismatch");
            }
            let Some(verifier) = req.code_verifier else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", "code_verifier required");
            };
            if hash(&verifier) != code.code_challenge {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "PKCE verification failed");
            }
            Json(o.issue(&client_id, &code.github_user, &code.scope)).into_response()
        }
        "refresh_token" => {
            let Some(rt) = req.refresh_token else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", "refresh_token required");
            };
            let grant = o.store.lock().refresh.remove(&hash(&rt)); // rotate: single use
            let Some(g) = grant else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "unknown refresh token");
            };
            if g.expires < now() || g.client_id != client_id {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "refresh token expired");
            }
            if !o.cfg.allowed_github_users.iter().any(|u| u.eq_ignore_ascii_case(&g.github_user)) {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "user no longer allowed");
            }
            Json(o.issue(&client_id, &g.github_user, &g.scope)).into_response()
        }
        _ => oauth_error(StatusCode::BAD_REQUEST, "unsupported_grant_type", "use authorization_code or refresh_token"),
    }
}

/// Middleware for /mcp: a valid bearer token or 401 pointing at the metadata.
pub async fn require_bearer(State(o): State<Shared>, req: Request, next: Next) -> Response {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .map(|s| s.trim().to_string());
    if let Some(t) = token {
        if o.check_bearer(&t).is_some() {
            return next.run(req).await;
        }
    }
    let challenge = format!("Bearer resource_metadata=\"{}\"", o.resource_metadata_url());
    (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, challenge)], "Unauthorized").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pkce_s256_is_unpadded_base64url_sha256() {
        // cross-checked with Python: urlsafe_b64encode(sha256(v)).rstrip("=")
        assert_eq!(hash("dBjftJeZ4CVP-mB92K1uEhbAEGcwVS-H9V5oVLtrKbE"), "K-p6Fc7nbeX9pbQgMKBPwJm9ZDbaCzlSWKrzRmu_C10");
    }
}
