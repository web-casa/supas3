use crate::commands::profiles::ProfileState;
use crate::host::State;
use crate::s3::{self, BucketInfo, S3State};
use futures::StreamExt;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct BucketWithRegion {
    pub name: String,
    pub region: String,
    pub creation_date: Option<String>,
    pub object_count: Option<u64>,
    pub total_size: Option<u64>,
    pub total_size_formatted: Option<String>,
}

/// List all accessible S3 buckets, preserving structured [`crate::error::AppError`]
/// variants (such as [`crate::error::AppError::MissingCredentials`]).
pub async fn list_buckets_typed(
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> crate::error::Result<Vec<BucketInfo>> {
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ConfigError("No active profile selected".into()))?;
    drop(profile_manager);

    crate::credentials::ensure_profile_credentials_ready(&active_profile)?;

    // Bucket-bound custom domains serve a single bucket and have no ListBuckets endpoint.
    if active_profile.compat.addressing == crate::credentials::Addressing::BucketDomain {
        crate::s3::client::validate_profile_compat(&active_profile)?;
        let bucket = active_profile
            .compat
            .bound_bucket()
            .ok_or_else(|| {
                crate::error::AppError::ConfigError(
                    "Bucket-bound custom domain requires a bucket name.".into(),
                )
            })?
            .to_string();
        return Ok(vec![BucketInfo {
            name: bucket,
            region: active_profile.region.clone(),
            creation_date: None,
            object_count: None,
            total_size: None,
            total_size_formatted: None,
        }]);
    }

    let s3_manager = s3_state.read().await;
    let client = s3_manager.get_client(&active_profile).await?.clone();
    drop(s3_manager);

    s3::client::list_buckets(&client).await
}

/// List all accessible S3 buckets
pub async fn list_buckets(
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<Vec<BucketInfo>, String> {
    list_buckets_typed(profile_state, s3_state)
        .await
        .map_err(|e| e.to_string())
}

/// List buckets with their regions
pub async fn list_buckets_with_regions(
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<Vec<BucketWithRegion>, String> {
    // Get active profile
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "No active profile selected".to_string())?;

    drop(profile_manager);

    if let Err(err) = crate::credentials::ensure_profile_credentials_ready(&active_profile) {
        s3_state.read().await.invalidate_profile(&active_profile.id);
        return Err(err.to_string());
    }

    // Bucket-bound custom domains serve a single bucket and have no ListBuckets endpoint.
    if active_profile.compat.addressing == crate::credentials::Addressing::BucketDomain {
        crate::s3::client::validate_profile_compat(&active_profile).map_err(|e| e.to_string())?;
        let bucket = active_profile
            .compat
            .bound_bucket()
            .ok_or_else(|| "Bucket-bound custom domain requires a bucket name.".to_string())?
            .to_string();
        let region = active_profile
            .region
            .clone()
            .unwrap_or_else(|| "us-east-1".to_string());
        s3_state
            .read()
            .await
            .set_bucket_region(&active_profile, &bucket, region.clone());
        return Ok(vec![BucketWithRegion {
            name: bucket,
            region,
            creation_date: None,
            object_count: None,
            total_size: None,
            total_size_formatted: None,
        }]);
    }

    // Get S3 client
    let s3_manager = s3_state.read().await;
    let client = s3_manager
        .get_client(&active_profile)
        .await
        .map_err(|e| e.to_string())?
        .clone();
    drop(s3_manager);

    // List buckets
    let buckets = s3::client::list_buckets(&client)
        .await
        .map_err(|e| e.to_string())?;

    // For custom endpoints (non-AWS providers like Linode, DigitalOcean, MinIO, etc.),
    // the GetBucketLocation API is often unsupported and causes "dispatch failure" errors.
    // Use the profile's configured region directly instead of querying per-bucket.
    let is_custom_endpoint = matches!(
        &active_profile.credential_type,
        crate::credentials::CredentialType::CustomEndpoint { .. }
    );
    let profile_region = client
        .config()
        .region()
        .map(|region| region.as_ref().to_string())
        .or_else(|| active_profile.region.clone())
        .unwrap_or_else(|| "us-east-1".to_string());

    if is_custom_endpoint {
        // Skip GetBucketLocation entirely for custom endpoints
        s3_state.read().await.set_bucket_regions(
            &active_profile,
            buckets.iter().map(|bucket| bucket.name.as_str()),
            &profile_region,
        );
        let buckets_with_regions: Vec<BucketWithRegion> = buckets
            .into_iter()
            .map(|bucket| BucketWithRegion {
                name: bucket.name,
                region: profile_region.clone(),
                creation_date: bucket.creation_date,
                object_count: bucket.object_count,
                total_size: bucket.total_size,
                total_size_formatted: bucket.total_size_formatted,
            })
            .collect();

        return Ok(buckets_with_regions);
    }

    // For standard AWS profiles, fetch regions in PARALLEL for much faster startup
    let client_clone = client.clone();
    let fallback_region = profile_region.clone();
    let futures: Vec<_> = buckets
        .into_iter()
        .map(|bucket| {
            let client_ref = client_clone.clone();
            let bucket_name = bucket.name.clone();
            let fallback = fallback_region.clone();
            async move {
                let region = match s3::client::get_bucket_region(&client_ref, &bucket_name).await {
                    Ok(r) => r,
                    Err(_) => fallback,
                };
                BucketWithRegion {
                    name: bucket.name,
                    region,
                    creation_date: bucket.creation_date,
                    object_count: bucket.object_count,
                    total_size: bucket.total_size,
                    total_size_formatted: bucket.total_size_formatted,
                }
            }
        })
        .collect();

    let buckets_with_regions = futures::stream::iter(futures)
        .buffered(8)
        .collect::<Vec<_>>()
        .await;

    Ok(buckets_with_regions)
}

/// Get the region for a specific bucket
pub async fn get_bucket_region(
    bucket_name: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<String, String> {
    // Get active profile
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "No active profile selected".to_string())?;

    drop(profile_manager);

    if let Err(err) = crate::credentials::ensure_profile_credentials_ready(&active_profile) {
        s3_state.read().await.invalidate_profile(&active_profile.id);
        return Err(err.to_string());
    }

    crate::s3::client::ensure_bucket_allowed(&active_profile, &bucket_name)
        .map_err(|e| e.to_string())?;

    if matches!(
        &active_profile.credential_type,
        crate::credentials::CredentialType::CustomEndpoint { .. }
    ) {
        let region = active_profile
            .region
            .clone()
            .unwrap_or_else(|| "us-east-1".to_string());
        let s3_manager = s3_state.read().await;
        s3_manager.set_bucket_region(&active_profile, &bucket_name, region.clone());
        return Ok(region);
    }

    // Get S3 client
    let s3_manager = s3_state.read().await;
    let client = s3_manager
        .get_client(&active_profile)
        .await
        .map_err(|e| e.to_string())?
        .clone();
    // An endpoint set through the environment or shared configuration is a
    // custom endpoint too: its configured region is the answer.
    if crate::s3::guard::Protection::of(&client) != crate::s3::guard::Protection::Native {
        let region = client
            .config()
            .region()
            .map(|region| region.as_ref().to_string())
            .or_else(|| active_profile.region.clone())
            .unwrap_or_else(|| "us-east-1".to_string());
        s3_manager.set_bucket_region(&active_profile, &bucket_name, region.clone());
        return Ok(region);
    }
    drop(s3_manager);

    // Get region
    s3::client::get_bucket_region(&client, &bucket_name)
        .await
        .map_err(|e| e.to_string())
}

/// Refresh the S3 client (clear cache)
pub async fn refresh_s3_client(s3_state: State<'_, S3State>) -> Result<(), String> {
    let s3_manager = s3_state.read().await;
    s3_manager.clear_cache();
    Ok(())
}
