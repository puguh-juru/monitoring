use crate::auth::AuthUser;
use crate::error::AppError;
use askama::Template;
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use chrono::{DateTime, Datelike, Duration, FixedOffset, TimeZone, Utc};

#[derive(Debug, Clone)]
pub struct UserView {
    pub id: uuid::Uuid,
    pub name: String,
    pub email: String,
    pub role: String,
    pub role_label: &'static str,
    pub initials: String,
    pub csrf: String,
    pub is_admin: bool,
    pub can_operate: bool,
}

impl From<&AuthUser> for UserView {
    fn from(u: &AuthUser) -> Self {
        let initials = u
            .name
            .split_whitespace()
            .filter_map(|p| p.chars().next())
            .take(2)
            .collect::<String>()
            .to_uppercase();
        Self {
            id: u.id,
            name: u.name.clone(),
            email: u.email.clone(),
            role: u.role.clone(),
            role_label: u.role_label(),
            initials: if initials.is_empty() {
                "U".into()
            } else {
                initials
            },
            csrf: u.csrf.clone(),
            is_admin: u.is_admin(),
            can_operate: u.can_operate(),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct FlashQuery {
    #[serde(default)]
    pub notice: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

pub fn flash(q: &FlashQuery) -> (Option<String>, Option<String>) {
    (
        q.notice.as_ref().map(|s| truncate(s, 600)),
        q.error.as_ref().map(|s| truncate(s, 600)),
    )
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

/// 303 redirect with a URL-encoded notice/error flash.
pub fn redirect_flash(path: &str, key: &str, msg: &str) -> Response {
    let sep = if path.contains('?') { '&' } else { '?' };
    let loc = format!(
        "{path}{sep}{key}={}",
        urlencoding::encode(&truncate(msg, 600))
    );
    (StatusCode::SEE_OTHER, [(header::LOCATION, loc)]).into_response()
}

pub fn redirect_to(path: &str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, path.to_string())],
    )
        .into_response()
}

pub fn render<T: Template>(t: T) -> Result<Html<String>, AppError> {
    t.render()
        .map(Html)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("template render failed: {e}")))
}

pub fn wib() -> FixedOffset {
    FixedOffset::east_opt(7 * 3600).expect("valid WIB offset")
}

pub fn fmt_wib(dt: Option<DateTime<Utc>>) -> String {
    match dt {
        Some(d) => d
            .with_timezone(&wib())
            .format("%d %b %Y · %H:%M:%S WIB")
            .to_string(),
        None => "Belum pernah".into(),
    }
}

pub fn fmt_wib_short(dt: Option<DateTime<Utc>>) -> String {
    match dt {
        Some(d) => d
            .with_timezone(&wib())
            .format("%d %b · %H:%M WIB")
            .to_string(),
        None => "—".into(),
    }
}

pub fn fmt_ago(dt: Option<DateTime<Utc>>) -> String {
    let Some(d) = dt else {
        return "belum ada data".into();
    };
    let secs = (Utc::now() - d).num_seconds();
    if secs < 0 {
        "baru saja".into()
    } else if secs < 60 {
        format!("{secs} dtk lalu")
    } else if secs < 3600 {
        format!("{} mnt lalu", secs / 60)
    } else if secs < 86_400 {
        format!("{} jam lalu", secs / 3600)
    } else {
        format!("{} hari lalu", secs / 86_400)
    }
}

pub fn fmt_bytes(n: i64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.2} MiB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

pub fn short_uuid(u: uuid::Uuid) -> String {
    u.simple().to_string()[..8].to_string()
}

pub fn short_hash(s: &str) -> String {
    if s.len() > 16 {
        format!("{}…{}", &s[..8], &s[s.len() - 6..])
    } else {
        s.to_string()
    }
}

pub fn local_date_input(d: chrono::NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

pub fn previous_monday_wib() -> chrono::NaiveDate {
    let now = Utc::now().with_timezone(&wib());
    let days = now.weekday().num_days_from_monday() as i64;
    now.date_naive() - Duration::days(days + 7)
}

pub fn naive_date_from_str(s: &str) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()
}

pub fn state_pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into())
}

pub fn online_badge(online: bool) -> (&'static str, &'static str) {
    if online {
        ("Aktif", "ok")
    } else {
        ("Tidak aktif", "muted")
    }
}

pub fn battery_class(pct: Option<f64>) -> (&'static str, i32) {
    let p = pct.unwrap_or(0.0);
    let width = p.clamp(0.0, 100.0).round() as i32;
    let class = if p >= 50.0 {
        "ok"
    } else if p >= 25.0 {
        "warn"
    } else {
        "danger"
    };
    (class, width)
}

pub fn wib_parse(input: &str) -> Option<DateTime<Utc>> {
    let naive = chrono::NaiveDateTime::parse_from_str(input, "%Y-%m-%dT%H:%M").ok()?;
    wib()
        .from_local_datetime(&naive)
        .single()
        .map(|d| d.with_timezone(&Utc))
}

#[allow(dead_code)]
pub fn _touch() {
    let _ = Utc::now();
}
