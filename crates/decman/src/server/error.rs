//! The error answer of an HTTP handler: a status code with an
//! `ErrorResponse` body.

use actix_web::HttpResponse;

use crate::server::types::ErrorResponse;

/// A handler's error answer. Each variant is one status code, and its text
/// becomes the body's `error` field.
#[derive(Debug, PartialEq, thiserror::Error)]
pub(crate) enum ApiError {
    /// 400: the request is wrong.
    #[error("{0}")]
    BadRequest(String),
    /// 404: what the request names does not exist.
    #[error("{0}")]
    NotFound(String),
    /// 409: the request conflicts with the node's state.
    #[error("{0}")]
    Conflict(String),
    /// 413: the request carries more than the node can pass on.
    #[error("{0}")]
    PayloadTooLarge(String),
    /// 422: the node lacks the setup the request needs.
    #[error("{0}")]
    UnprocessableEntity(String),
    /// 500: the node failed.
    #[error("{0}")]
    Internal(String),
    /// 502: a service the node called failed.
    #[error("{0}")]
    BadGateway(String),
    /// 503: the node cannot serve the request right now.
    #[error("{0}")]
    ServiceUnavailable(String),
}

impl ApiError {
    /// The answer: the variant's status code with `{"error": <text>}`.
    pub(crate) fn into_response(self) -> HttpResponse {
        match self {
            Self::BadRequest(error) => HttpResponse::BadRequest().json(ErrorResponse { error }),
            Self::NotFound(error) => HttpResponse::NotFound().json(ErrorResponse { error }),
            Self::Conflict(error) => HttpResponse::Conflict().json(ErrorResponse { error }),
            Self::PayloadTooLarge(error) => {
                HttpResponse::PayloadTooLarge().json(ErrorResponse { error })
            }
            Self::UnprocessableEntity(error) => {
                HttpResponse::UnprocessableEntity().json(ErrorResponse { error })
            }
            Self::Internal(error) => {
                HttpResponse::InternalServerError().json(ErrorResponse { error })
            }
            Self::BadGateway(error) => HttpResponse::BadGateway().json(ErrorResponse { error }),
            Self::ServiceUnavailable(error) => {
                HttpResponse::ServiceUnavailable().json(ErrorResponse { error })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use actix_web::{body::to_bytes, http::StatusCode};

    use super::*;

    /// Each variant answers with its status code and a JSON body that holds
    /// only the text, exactly as the hand-built answers did.
    #[actix_web::test]
    async fn each_variant_answers_with_its_status_and_the_text() -> anyhow::Result<()> {
        let cases = [
            (
                ApiError::BadRequest("bad \"one\"".into()),
                StatusCode::BAD_REQUEST,
            ),
            (ApiError::NotFound("gone".into()), StatusCode::NOT_FOUND),
            (ApiError::Conflict("busy".into()), StatusCode::CONFLICT),
            (
                ApiError::PayloadTooLarge("too big".into()),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                ApiError::UnprocessableEntity("no setup".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ApiError::Internal("broke".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                ApiError::BadGateway("upstream".into()),
                StatusCode::BAD_GATEWAY,
            ),
            (
                ApiError::ServiceUnavailable("not now".into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ];
        for (error, status) in cases {
            let text = error.to_string();
            let response = error.into_response();
            assert_eq!(response.status(), status);
            assert_eq!(
                response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some("application/json")
            );
            let body = to_bytes(response.into_body())
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            assert_eq!(body, serde_json::to_vec(&ErrorResponse { error: text })?);
        }
        Ok(())
    }
}
