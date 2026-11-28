use crate::commands::profiles::ProfileState;
use crate::credentials::Profile;
use crate::error::Result;
use crate::s3::S3State;
use aws_sdk_s3::Client;

pub(in crate::commands) fn validate_operation_profile(
    expected: Option<&str>,
    actual: &str,
) -> Result<()> {
    if expected != Some(actual) {
        return Err(crate::error::AppError::ConfigError(
            "The active profile changed. Copy or select the items again.".to_string(),
        ));
    }
    Ok(())
}

pub(super) async fn resolve_active_profile(
    expected_profile_id: Option<&str>,
    profile_state: &ProfileState,
) -> Result<Profile> {
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    validate_operation_profile(expected_profile_id, &active_profile.id)?;
    Ok(active_profile)
}

pub(super) async fn resolve_bucket_client(
    active_profile: &Profile,
    bucket_name: &str,
    bucket_region: Option<String>,
    s3_state: &S3State,
) -> Result<(Client, Option<String>)> {
    crate::s3::client::ensure_bucket_allowed(active_profile, bucket_name)?;
    let s3_manager = s3_state.read().await;
    let resolved_region = s3_manager
        .get_bucket_region(active_profile, bucket_name)
        .or(bucket_region);
    let client = if let Some(ref region) = resolved_region {
        s3_manager
            .get_client_for_region(active_profile, region)
            .await?
            .clone()
    } else {
        s3_manager.get_client(active_profile).await?.clone()
    };
    Ok((client, resolved_region))
}

pub(super) async fn detect_and_cache_bucket_region(
    active_profile: &Profile,
    bucket_name: &str,
    s3_state: &S3State,
) -> Result<Option<String>> {
    let retry_client = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_client(active_profile).await?.clone()
    };

    let detected_region = crate::s3::get_bucket_region(&retry_client, bucket_name)
        .await
        .ok();

    if let Some(ref new_region) = detected_region {
        let s3_manager = s3_state.read().await;
        s3_manager.set_bucket_region(active_profile, bucket_name, new_region.clone());
    }

    Ok(detected_region)
}

pub(super) async fn detect_region_client(
    active_profile: &Profile,
    bucket_name: &str,
    s3_state: &S3State,
) -> Result<Option<Client>> {
    let Some(new_region) =
        detect_and_cache_bucket_region(active_profile, bucket_name, s3_state).await?
    else {
        return Ok(None);
    };
    let s3_manager = s3_state.read().await;
    Ok(Some(
        s3_manager
            .get_client_for_region(active_profile, &new_region)
            .await?
            .clone(),
    ))
}

pub(super) async fn invalidate_bucket_cache(
    s3_state: &S3State,
    profile_id: &str,
    bucket_name: &str,
) {
    s3_state
        .read()
        .await
        .remove_bucket_cache(profile_id, bucket_name);
}
