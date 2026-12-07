use actix_web::{
    HttpResponse, Responder, get,
    http::header::{CacheControl, CacheDirective},
    post, web,
};

use crate::{
    noise::NoiseKeypair,
    server::{
        AppState,
        types::{ErrorResponse, KeyStatusResponse, KmsSignCheckResponse},
    },
    signing::kms_check,
};

/// Check if Noise keys exist for this node
#[utoipa::path(
    tag = "Keys",
    responses(
        (status = 200, description = "Key status", body = KeyStatusResponse)
    )
)]
#[get("/keys/status")]
pub async fn get_key_status(data: web::Data<AppState>) -> impl Responder {
    let key_file = data.config.key_file_path();

    match NoiseKeypair::from_file(&key_file).await {
        Ok(keypair) => HttpResponse::Ok().json(KeyStatusResponse {
            has_keys: true,
            public_key: Some(keypair.public_key_hex()),
        }),
        Err(_) => HttpResponse::Ok().json(KeyStatusResponse {
            has_keys: false,
            public_key: None,
        }),
    }
}

/// Check that DecMan can sign through AWS KMS for each party this node hosts.
///
/// DecMan signs a fixed test message with this node's Daml key for each
/// party. The message can never match a transaction hash, so the signature
/// authorizes nothing. A key outside KMS is reported without a signature.
#[utoipa::path(
    tag = "Keys",
    responses(
        (status = 200, description = "One check per hosted party", body = KmsSignCheckResponse),
        (status = 500, description = "The hosted parties could not be listed", body = ErrorResponse)
    )
)]
#[post("/keys/kms-check")]
pub async fn check_kms_signing(data: web::Data<AppState>) -> impl Responder {
    match kms_check::check_hosted_parties(&data.config, &data.db).await {
        Ok(checks) => HttpResponse::Ok()
            .insert_header(CacheControl(vec![CacheDirective::NoStore]))
            .json(KmsSignCheckResponse { checks }),
        Err(e) => {
            tracing::error!("The KMS signing check could not list the hosted parties: {e:#}");
            HttpResponse::InternalServerError().json(ErrorResponse {
                error:
                    "The KMS signing check could not list the hosted parties. The DecMan log has \
                        the cause"
                        .to_string(),
            })
        }
    }
}
