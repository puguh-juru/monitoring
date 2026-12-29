pub mod actions;
pub mod api;
pub mod chart;
pub mod common;
pub mod forms;
pub mod monitoring;
pub mod pages;
pub mod views;

use crate::auth::{
    clear_session_cookie, client_ip, cookie_value, session_cookie, session_user, verify_csrf,
    SESSION_TTL_HOURS,
};
use crate::crypto::{random_hex, sha256_hex, verify_password};
use crate::db;
use crate::error::AppError;
use crate::state::AppState;
use askama::Template;
use axum::extract::{DefaultBodyLimit, Form, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

#[derive(Template)]
#[template(path = "login.html")]
pub struct LoginTemplate {
    pub error: Option<String>,
    pub notice: Option<String>,
    pub csrf: String,
    pub email: String,
}

#[derive(Debug, Deserialize)]
pub struct LoginQuery {
    #[serde(default)]
    pub notice: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LoginForm {
    pub _csrf: String,
    pub email: String,
    pub password: String,
}

const LOGIN_CSRF_COOKIE: &str = "powerd_login_csrf";

fn login_cookie(name: &str, value: &str, max_age: i64, secure: bool) -> String {
    let mut c = format!("{name}={value}; Path=/login; HttpOnly; SameSite=Lax; Max-Age={max_age}");
    if secure {
        c.push_str("; Secure");
    }
    c
}

fn render_login(
    error: Option<String>,
    notice: Option<String>,
    csrf: String,
    email: String,
) -> Html<String> {
    LoginTemplate {
        error,
        notice,
        csrf,
        email,
    }
    .render()
    .map(Html)
    .unwrap_or_else(|_| Html("<h1>Login error</h1>".into()))
}

pub async fn login_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LoginQuery>,
) -> Response {
    if session_user(&state.pool, &headers).await.is_some() {
        return common::redirect_to("/");
    }
    let csrf = random_hex(16);
    let html = render_login(
        None,
        q.notice.map(|s| common::truncate(&s, 300)),
        csrf.clone(),
        String::new(),
    );
    let mut resp = html.into_response();
    if let Ok(v) = HeaderValue::from_str(&login_cookie(
        LOGIN_CSRF_COOKIE,
        &csrf,
        900,
        state.cfg.cookie_secure,
    )) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

pub async fn login_submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let ip = client_ip(&headers);
    let cookie_csrf = cookie_value(&headers, LOGIN_CSRF_COOKIE).unwrap_or_default();
    let csrf_ok = !cookie_csrf.is_empty() && cookie_csrf == form._csrf;
    let email = form.email.trim().to_lowercase();
    if !csrf_ok {
        let csrf = random_hex(16);
        let mut resp = (
            StatusCode::BAD_REQUEST,
            render_login(
                Some("Sesi formulir login kedaluwarsa. Silakan coba lagi.".into()),
                None,
                csrf.clone(),
                email,
            ),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&login_cookie(
            LOGIN_CSRF_COOKIE,
            &csrf,
            900,
            state.cfg.cookie_secure,
        )) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
        return resp;
    }
    let row: Option<(uuid::Uuid, String, String, String, String, bool)> = sqlx::query_as(
        "SELECT id, email, name, password_hash, role, is_active FROM users WHERE lower(email)=$1",
    )
    .bind(&email)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    let valid = row
        .as_ref()
        .map(|r| r.5 && verify_password(&form.password, &r.3))
        .unwrap_or(false);
    let Some((user_id, user_email, user_name, _hash, role, _active)) = row else {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let _ = db::audit(
            &state.pool,
            None,
            &email,
            "auth.login.failed",
            "user",
            "",
            json!({"reason": "invalid_credentials"}),
            ip.as_deref(),
        )
        .await;
        let csrf = random_hex(16);
        let mut resp = (
            StatusCode::UNAUTHORIZED,
            render_login(
                Some("Email atau kata sandi salah.".into()),
                None,
                csrf.clone(),
                email,
            ),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&login_cookie(
            LOGIN_CSRF_COOKIE,
            &csrf,
            900,
            state.cfg.cookie_secure,
        )) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
        return resp;
    };
    if !valid {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let _ = db::audit(
            &state.pool,
            None,
            &user_email,
            "auth.login.failed",
            "user",
            &user_id.to_string(),
            json!({"reason": "invalid_credentials"}),
            ip.as_deref(),
        )
        .await;
        let csrf = random_hex(16);
        let mut resp = (
            StatusCode::UNAUTHORIZED,
            render_login(
                Some("Email atau kata sandi salah.".into()),
                None,
                csrf.clone(),
                email,
            ),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&login_cookie(
            LOGIN_CSRF_COOKIE,
            &csrf,
            900,
            state.cfg.cookie_secure,
        )) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
        return resp;
    }

    // Session rotation: always create a fresh token.
    let token = random_hex(32);
    let token_hash = sha256_hex(token.as_bytes());
    let csrf = random_hex(16);
    let expires = Utc::now() + chrono::Duration::hours(SESSION_TTL_HOURS);
    if let Err(e) = sqlx::query("INSERT INTO sessions(token_hash, user_id, csrf_token, expires_at, ip) VALUES ($1,$2,$3,$4,$5)")
        .bind(&token_hash)
        .bind(user_id)
        .bind(&csrf)
        .bind(expires)
        .bind(&ip)
        .execute(&state.pool)
        .await
    {
        tracing::error!(error = %e, "failed to create session");
        return AppError::Internal(e.into()).into_response();
    }
    let _ = db::audit(
        &state.pool,
        Some(user_id),
        &user_email,
        "auth.login",
        "user",
        &user_id.to_string(),
        json!({"name": user_name, "role": role}),
        ip.as_deref(),
    )
    .await;
    let mut resp = common::redirect_to("/").into_response();
    if let Ok(v) = HeaderValue::from_str(&session_cookie(
        &token,
        state.cfg.cookie_secure,
        SESSION_TTL_HOURS * 3600,
    )) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&login_cookie(
        LOGIN_CSRF_COOKIE,
        "",
        0,
        state.cfg.cookie_secure,
    )) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<std::collections::HashMap<String, String>>,
) -> Response {
    if let Some(user) = session_user(&state.pool, &headers).await {
        let csrf = form.get("_csrf").map(String::as_str).unwrap_or("");
        let csrf_ok = verify_csrf(&user, csrf).is_ok();
        // Logout always invalidates the server-side session, even if the CSRF
        // token was stale; CSRF failure must never leave a usable session behind.
        let _ = sqlx::query("DELETE FROM sessions WHERE token_hash=$1")
            .bind(&user.token_hash)
            .execute(&state.pool)
            .await;
        let _ = db::audit(
            &state.pool,
            Some(user.id),
            &user.email,
            "auth.logout",
            "user",
            &user.id.to_string(),
            json!({"csrf_ok": csrf_ok}),
            client_ip(&headers).as_deref(),
        )
        .await;
    }
    let mut resp = common::redirect_to("/login").into_response();
    if let Ok(v) = HeaderValue::from_str(&clear_session_cookie(state.cfg.cookie_secure)) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

async fn not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Html("<!doctype html><html lang=\"id\"><head><meta charset=\"utf-8\"><title>404 · Power Monitoring</title><link rel=\"stylesheet\" href=\"/static/style.css\"></head><body class=\"error-body\"><main class=\"error-card\"><div class=\"error-code\">404</div><h1>Halaman tidak ditemukan</h1><p>Periksa kembali tautan atau kembali ke ringkasan.</p><a class=\"btn btn-primary\" href=\"/\">Kembali ke Ringkasan</a></main></body></html>".to_string()),
    )
}

pub fn router(state: AppState) -> Router {
    let static_dir = state.cfg.web_dir.join("static");
    Router::new()
        .route("/healthz", get(api::health))
        .route("/readyz", get(api::ready))
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout))
        // Pages
        .route("/", get(pages::get_overview))
        .route("/monitoring", get(pages::get_monitoring))
        .route("/gateways", get(pages::get_gateways))
        .route("/gateways/pair", post(actions::post_pair_create))
        .route("/gateways/{id}", get(pages::get_gateway_detail))
        .route("/gateways/{id}/config", post(actions::post_gateway_config))
        .route(
            "/nodes",
            get(pages::get_nodes).post(actions::post_node_create),
        )
        .route("/nodes/{id}", get(pages::get_node_detail))
        .route("/nodes/{id}/config", post(actions::post_node_config))
        .route("/nodes/{id}/metadata", post(actions::post_node_metadata))
        .route("/nodes/{id}/archive", post(actions::post_node_archive))
        .route(
            "/settings/influx/panel-dual-write",
            post(actions::post_panel_dual_write),
        )
        .route(
            "/settings/mqtt",
            get(pages::get_settings_mqtt).post(actions::post_mqtt_create),
        )
        .route("/settings/mqtt/{id}/test", post(actions::post_mqtt_test))
        .route(
            "/settings/mqtt/{id}/activate",
            post(actions::post_mqtt_activate),
        )
        .route(
            "/settings/influx",
            get(pages::get_settings_influx).post(actions::post_influx_create),
        )
        .route(
            "/settings/telegram",
            get(pages::get_settings_telegram).post(actions::post_telegram_save),
        )
        .route("/settings/telegram/test", post(actions::post_telegram_test))
        .route(
            "/settings/telegram/test-message",
            post(actions::post_telegram_test_message),
        )
        .route(
            "/settings/influx/{id}/test",
            post(actions::post_influx_test),
        )
        .route(
            "/settings/influx/{id}/activate",
            post(actions::post_influx_activate),
        )
        .route(
            "/settings/influx/buckets",
            post(actions::post_bucket_create),
        )
        .route("/firmware", get(pages::get_firmware))
        .route("/firmware/upload", post(actions::post_firmware_upload))
        .route(
            "/firmware/{id}/release",
            post(actions::post_artifact_release),
        )
        .route("/firmware/{id}/revoke", post(actions::post_artifact_revoke))
        .route("/firmware/deploy", post(actions::post_deploy))
        .route("/ota", get(pages::get_ota_list))
        .route("/ota/{id}", get(pages::get_ota_detail))
        .route("/ota/{id}/cancel", post(actions::post_ota_cancel))
        .route("/ota/{id}/retry", post(actions::post_ota_retry))
        .route("/reports", get(pages::get_reports))
        .route("/reports/generate", post(actions::post_report_generate))
        .route("/reports/{id}/download", get(actions::get_report_download))
        .route("/audit", get(pages::get_audit))
        .route(
            "/users",
            get(pages::get_users).post(actions::post_user_create),
        )
        // JSON API
        .route("/api/v1/me", get(api::me))
        .route("/api/v1/gateways", get(api::gateways))
        .route("/api/v1/gateways/{id}", get(api::gateway))
        .route("/api/v1/nodes", get(api::nodes))
        .route("/api/v1/ota/jobs", get(api::ota_jobs))
        .route("/api/v1/ota/jobs/{id}", get(api::ota_job))
        .route(
            "/api/v1/ota/artifacts/{id}/download",
            get(api::artifact_download),
        )
        .nest_service("/static", ServeDir::new(static_dir))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(12 * 1024 * 1024))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
