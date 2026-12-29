use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};

#[derive(Debug)]
pub enum AppError {
    RedirectLogin,
    Unauthorized,
    Forbidden,
    NotFound(String),
    BadRequest(String),
    Conflict(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for AppError {
    fn from(value: anyhow::Error) -> Self {
        AppError::Internal(value)
    }
}

impl From<sqlx::Error> for AppError {
    fn from(value: sqlx::Error) -> Self {
        AppError::Internal(value.into())
    }
}

impl From<reqwest::Error> for AppError {
    fn from(value: reqwest::Error) -> Self {
        AppError::Internal(value.into())
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn error_page(code: &str, title: &str, detail: &str) -> String {
    format!(
        r#"<!doctype html><html lang="id"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title} · Power Monitoring</title><link rel="stylesheet" href="/static/style.css"></head>
<body class="error-body"><main class="error-card"><div class="error-code">{code}</div><h1>{title}</h1>
<p>{detail}</p><a class="btn btn-primary" href="/">Kembali ke Ringkasan</a></main></body></html>"#,
        title = escape(title),
        detail = escape(detail)
    )
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if let AppError::Internal(ref err) = self {
            tracing::error!(error = ?err, "internal error");
        }
        match self {
            AppError::RedirectLogin => (
                StatusCode::SEE_OTHER,
                [(axum::http::header::LOCATION, "/login")],
            )
                .into_response(),
            AppError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({"error": "unauthorized"})),
            )
                .into_response(),
            AppError::Forbidden => (
                StatusCode::FORBIDDEN,
                Html(error_page(
                    "403",
                    "Akses ditolak",
                    "Peran Anda tidak memiliki izin untuk aksi ini.",
                )),
            )
                .into_response(),
            AppError::NotFound(what) => (
                StatusCode::NOT_FOUND,
                Html(error_page("404", "Tidak ditemukan", &what)),
            )
                .into_response(),
            AppError::BadRequest(msg) => (
                StatusCode::BAD_REQUEST,
                Html(error_page("400", "Permintaan tidak valid", &msg)),
            )
                .into_response(),
            AppError::Conflict(msg) => (
                StatusCode::CONFLICT,
                Html(error_page("409", "Konflik", &msg)),
            )
                .into_response(),
            AppError::Internal(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(error_page(
                    "500",
                    "Terjadi kesalahan internal",
                    "Periksa log server untuk detail.",
                )),
            )
                .into_response(),
        }
    }
}
