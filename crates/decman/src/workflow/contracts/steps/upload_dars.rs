use base64::{Engine, engine::general_purpose::STANDARD};
use canton_proto_rs::com::digitalasset::canton::admin::participant::v30::{
    UploadDarRequest, package_service_client::PackageServiceClient,
    upload_dar_request::UploadDarData,
};

use crate::{
    auth::admin_api::AdminChannel,
    config::NodeConfig,
    error::Result,
    noise::shown,
    workflow::{contracts::DarFile, dars::peer::MAX_FIELD_LEN},
};

/// Upload DAR files to the participant
///
/// Takes DAR files (base64-encoded) and uploads them to the Canton participant.
/// Used by the coordinator.
///
/// # Errors
///
/// Returns an error if the Admin API channel cannot be opened, if a DAR's
/// base64 data does not decode, or if `UploadDar` fails.
pub async fn upload_dars(config: &NodeConfig, dar_files: &[DarFile]) -> Result {
    if dar_files.is_empty() {
        tracing::info!("No DAR files to upload, skipping");
        return Ok(());
    }

    tracing::info!("Uploading {count} DAR file(s)...", count = dar_files.len());

    let mut client = PackageServiceClient::new(config.admin_channel().await?);

    for dar_file in dar_files {
        // Decode base64 data
        let dar_data = STANDARD.decode(&dar_file.data).map_err(|e| {
            anyhow::anyhow!(
                "Failed to decode base64 DAR data for {filename}: {e}",
                filename = dar_file.filename
            )
        })?;

        upload_dar_bytes(&mut client, &dar_file.filename, dar_data).await?;
    }

    tracing::info!("All DARs uploaded successfully");

    Ok(())
}

/// Upload DAR files from raw bytes
///
/// Takes a list of (filename, data) tuples and uploads them to the Canton participant.
/// Used by peers who receive DAR files from the coordinator.
///
/// # Errors
///
/// Returns an error if the Admin API channel cannot be opened, or if
/// `UploadDar` fails for a file.
pub async fn upload_dars_from_bytes(
    config: &NodeConfig,
    dar_files: Vec<(String, Vec<u8>)>,
) -> Result {
    if dar_files.is_empty() {
        tracing::info!("No DAR files to upload, skipping");
        return Ok(());
    }

    tracing::info!("Uploading {count} DAR file(s)...", count = dar_files.len());

    let mut client = PackageServiceClient::new(config.admin_channel().await?);

    for (filename, data) in dar_files {
        upload_dar_bytes(&mut client, &filename, data).await?;
    }

    tracing::info!("All DARs uploaded successfully");

    Ok(())
}

/// Upload a single DAR file by bytes
async fn upload_dar_bytes(
    client: &mut PackageServiceClient<AdminChannel>,
    filename: &str,
    dar_data: Vec<u8>,
) -> Result {
    // Generate description from filename (remove .dar extension)
    let description = filename
        .strip_suffix(".dar")
        .unwrap_or(filename)
        .to_string();

    // `expected_main_package_id` is left unset: a peer already pins the whole
    // DAR by SHA-256 against the hash in its accepted invitation
    // (`workflow::validation::PeerExpectations::check_dars`) before it gets
    // here, which covers every package in the file rather than just the main
    // one. Deriving the main package id locally would need a DAR (zip) parser
    // this crate does not carry.
    let request = tonic::Request::new(UploadDarRequest {
        dars: vec![UploadDarData {
            bytes: dar_data,
            description: Some(description),
            expected_main_package_id: None,
        }],
        vet_all_packages: true,
        synchronize_vetting: true,
        synchronizer_id: None, // Auto-detect if single synchronizer
    });

    // A peer's filenames come from the coordinator, so the log shows them
    // escaped.
    let name = shown(filename, MAX_FIELD_LEN);
    tracing::info!("Uploading {name}...");
    client.upload_dar(request).await?;
    tracing::info!("Successfully uploaded {name}");

    Ok(())
}
