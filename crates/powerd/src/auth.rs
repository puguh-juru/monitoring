use crate::crypto::sha256_hex;
use crate::error::AppError;
use crate::models::SessionUserRow;
use axum::http::{header, HeaderMap};
use sqlx::PgPool;

pub const SESSION_COOKIE: &str = "powerd_session";
pub const SESSION_TTL_HOURS: i64 = 12;

#[derive(Debug, Clone)]
pub struct AuthUser {
    pub id: uuid::Uuid,
    pub email: String,
    pub name: String,
    pub role: String,
    pub csrf: String,
    pub token_hash: String,
}

impl AuthUser {
    pub fn role_rank(&self) -> u8 {
        match self.role.as_str() {
            "admin" => 3,
            "operator" => 2,
            _ => 1,
        }
    }

    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }

    pub fn can_operate(&self) -> bool {
        self.role_rank() >= 2
    }

    pub fn role_label(&self) -> &'static str {
        match self.role.as_str() {
            "admin" => "Administrator",
            "operator" => "Operator",
            _ => "Viewer",
        }
    }
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(text) = value.to_str() else { continue };
        for part in text.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k == name {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

pub fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub async fn session_user(pool: &PgPool, headers: &HeaderMap) -> Option<AuthUser> {
    let token = cookie_value(headers, SESSION_COOKIE)?;
    let token_hash = sha256_hex(token.as_bytes());
    let row: Option<SessionUserRow> = sqlx::query_as(
        "SELECT u.id, u.email, u.name, u.role, s.csrf_token, s.token_hash
         FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.token_hash = $1 AND s.expires_at > now() AND u.is_active = TRUE",
    )
    .bind(&token_hash)
    .fetch_optional(pool)
    .await
    .ok()?;
    row.map(|r| AuthUser {
        id: r.id,
        email: r.email,
        name: r.name,
        role: r.role,
        csrf: r.csrf_token,
        token_hash: r.token_hash,
    })
}

pub async fn require_page(pool: &PgPool, headers: &HeaderMap) -> Result<AuthUser, AppError> {
    session_user(pool, headers)
        .await
        .ok_or(AppError::RedirectLogin)
}

pub async fn require_api(pool: &PgPool, headers: &HeaderMap) -> Result<AuthUser, AppError> {
    session_user(pool, headers)
        .await
        .ok_or(AppError::Unauthorized)
}

pub fn require_role(user: &AuthUser, min_role: &str) -> Result<(), AppError> {
    let min = match min_role {
        "admin" => 3,
        "operator" => 2,
        _ => 1,
    };
    if user.role_rank() >= min {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

pub fn verify_csrf(user: &AuthUser, token: &str) -> Result<(), AppError> {
    if constant_time_eq(user.csrf.as_bytes(), token.as_bytes()) {
        Ok(())
    } else {
        Err(AppError::BadRequest(
            "Sesi formulir tidak valid (CSRF). Muat ulang halaman lalu coba lagi.".into(),
        ))
    }
}

pub fn verify_csrf_header(user: &AuthUser, headers: &HeaderMap) -> Result<(), AppError> {
    let token = header_value(headers, "x-csrf-token").unwrap_or("");
    verify_csrf(user, token)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn session_cookie(token: &str, secure: bool, max_age_secs: i64) -> String {
    let mut c =
        format!("{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}");
    if secure {
        c.push_str("; Secure");
    }
    c
}

pub fn clear_session_cookie(secure: bool) -> String {
    let mut c = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if secure {
        c.push_str("; Secure");
    }
    c
}

pub fn client_ip(headers: &HeaderMap) -> Option<String> {
    if let Some(xff) = header_value(headers, "x-forwarded-for") {
        if let Some(first) = xff.split(',').next() {
            let ip = first.trim();
            if !ip.is_empty() {
                return Some(ip.to_string());
            }
        }
    }
    header_value(headers, "x-real-ip").map(str::to_string)
}
