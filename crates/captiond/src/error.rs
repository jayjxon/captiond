//! HTTP error type shared by the handlers.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};

use crate::upstream::UpstreamError;

/// An API error with a short, secret-free plain-text body.
#[derive(Debug)]
pub enum ApiError {
    NotFound(String),
    BadRequest(String),
    BadGateway(String),
    ServiceUnavailable(String),
    Internal(String),
}

impl ApiError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::BadGateway(_) => StatusCode::BAD_GATEWAY,
            Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn from_upstream(error: &UpstreamError) -> Self {
        match error {
            UpstreamError::NotFound => Self::NotFound("channel not found upstream".into()),
            UpstreamError::Unauthorized => {
                Self::BadGateway("upstream rejected the credentials".into())
            }
            UpstreamError::StreamLimit => {
                Self::ServiceUnavailable("upstream stream limit reached, try again shortly".into())
            }
            UpstreamError::Status(_) | UpstreamError::Network(_) | UpstreamError::Invalid(_) => {
                Self::BadGateway(format!("upstream failure: {error}"))
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = match self {
            Self::NotFound(message)
            | Self::BadRequest(message)
            | Self::BadGateway(message)
            | Self::ServiceUnavailable(message)
            | Self::Internal(message) => message,
        };
        (status, format!("{body}\n")).into_response()
    }
}
