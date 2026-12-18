use axum::Json;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

fn format_wait(secs: u64) -> String {
    let secs = secs.max(1);
    if secs < 60 {
        return format!("{secs} segundos");
    }
    let mins = secs.div_ceil(60);
    if mins == 1 {
        "1 minuto".to_string()
    } else {
        format!("{mins} minutos")
    }
}

/// Erros devolvidos pela API como `{"error": "mensagem"}`.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),
    #[error("faça login para continuar")]
    Unauthorized,
    #[error("token de login inválido")]
    InvalidIdentity,
    #[error("código não encontrado: confira se digitou certo")]
    InvalidCode,
    #[error("muitas tentativas: espere cerca de {} e tente de novo", format_wait(*.0))]
    TooManyRequests(u64),
    #[error("{0}")]
    NotFound(String),
    /// Falha num serviço de fora (a Pluggy). O detalhe vai só para o log.
    #[error("o serviço do banco não respondeu: tente de novo em instantes")]
    BadGateway(String),
    #[error("erro interno")]
    Internal(String),
}

impl ApiError {
    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        Self::internal(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let retry_after = match &self {
            Self::TooManyRequests(secs) => Some((*secs).max(1)),
            _ => None,
        };
        let status = match &self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized | Self::InvalidIdentity | Self::InvalidCode => StatusCode::UNAUTHORIZED,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::BadGateway(detail) => {
                tracing::warn!("{detail}");
                StatusCode::BAD_GATEWAY
            }
            Self::Internal(detail) => {
                tracing::error!("{detail}");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let mut response = (status, Json(json!({ "error": self.to_string() }))).into_response();
        if let Some(secs) = retry_after
            && let Ok(value) = HeaderValue::from_str(&secs.to_string())
        {
            response.headers_mut().insert(RETRY_AFTER, value);
        }
        response
    }
}
