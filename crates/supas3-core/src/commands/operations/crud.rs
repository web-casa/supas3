use super::client::{
    detect_region_client, invalidate_bucket_cache, resolve_active_profile, resolve_bucket_client,
};
use crate::commands::profiles::ProfileState;
use crate::error::Result;
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{Delete, ObjectIdentifier};
use std::path::Path;

pub async fn put_object(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    local_path: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    put_object_with_profile(
        bucket_name,
        bucket_region,
        key,
        local_path,
        active_profile,
        &s3_state,
    )
    .await
}

pub(super) async fn put_object_with_profile(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    local_path: Option<String>,
    active_profile: crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<()> {
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, s3_state).await?;

    crate::s3::guard::before_write(
        &client,
        &bucket_name,
        &key,
        None,
        crate::s3::guard::Operation::Put,
    )
    .await?;
    let content_type = local_path
        .as_ref()
        .map(|_| crate::s3::infer_content_type(&key));
    let mut request = client
        .put_object()
        .if_none_match("*")
        .bucket(&bucket_name)
        .key(&key)
        .set_content_type(content_type.clone());

    if let Some(ref path) = local_path {
        // Upload file
        let body = crate::transfer::manager::file_body(Path::new(path), 0)
            .await
            .map_err(|e| crate::error::AppError::IoError(e.to_string()))?;
        request = request.body(body);
    } else {
        // Create empty object (folder)
        request = request.content_length(0).body(ByteStream::from_static(b""));
    }

    if let Err(err) = request.send().await {
        if matches!(
            active_profile.credential_type,
            crate::credentials::CredentialType::CustomEndpoint { .. }
        ) {
            return Err(crate::error::AppError::S3Error(format!(
                "{}",
                aws_sdk_s3::error::DisplayErrorContext(&err)
            )));
        }
        log::warn!("put_object failed, attempting region discovery: {}", err);

        if let Some(new_client) =
            detect_region_client(&active_profile, &bucket_name, s3_state).await?
        {
            let mut retry_request = new_client
                .put_object()
                .if_none_match("*")
                .bucket(&bucket_name)
                .key(&key)
                .set_content_type(content_type);

            if let Some(ref path) = local_path {
                let body = crate::transfer::manager::file_body(Path::new(path), 0)
                    .await
                    .map_err(|e| crate::error::AppError::IoError(e.to_string()))?;
                retry_request = retry_request.body(body);
            } else {
                retry_request = retry_request
                    .content_length(0)
                    .body(ByteStream::from_static(b""));
            }

            retry_request.send().await.map_err(|e| {
                crate::error::AppError::S3Error(format!(
                    "Retry put failed: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&e)
                ))
            })?;
        } else {
            return Err(crate::error::AppError::S3Error(format!(
                "{}",
                aws_sdk_s3::error::DisplayErrorContext(&err)
            )));
        }
    }

    invalidate_bucket_cache(s3_state, &active_profile.id, &bucket_name).await;

    Ok(())
}

pub async fn get_object(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    local_path: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, &s3_state).await?;

    // Get object
    let result = client
        .get_object()
        .bucket(&bucket_name)
        .key(&key)
        .send()
        .await;

    let mut output = match result {
        Ok(output) => output,
        Err(err) => {
            log::warn!("get_object failed, attempting region discovery: {}", err);

            if let Some(new_client) =
                detect_region_client(&active_profile, &bucket_name, &s3_state).await?
            {
                new_client
                    .get_object()
                    .bucket(&bucket_name)
                    .key(&key)
                    .send()
                    .await
                    .map_err(|e| {
                        crate::error::AppError::S3Error(format!("Retry get failed: {}", e))
                    })?
            } else {
                return Err(crate::error::AppError::S3Error(err.to_string()));
            }
        }
    };

    let destination =
        crate::transfer::download::DownloadDestination::from_path(Path::new(&local_path), false)?;
    let mut download = destination.begin()?;

    // Stream to file
    while let Some(bytes) = output
        .body
        .try_next()
        .await
        .map_err(|e| crate::error::AppError::S3Error(e.to_string()))?
    {
        download
            .write_all(&bytes)
            .await
            .map_err(|e| crate::error::AppError::IoError(e.to_string()))?;
    }

    download.finish_writing().await?;
    download.commit()?;
    Ok(())
}

pub async fn delete_object(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    delete_object_with_profile(bucket_name, bucket_region, key, active_profile, &s3_state).await
}

async fn delete_object_with_profile(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    active_profile: crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<()> {
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, s3_state).await?;

    let result = client
        .delete_object()
        .bucket(&bucket_name)
        .key(&key)
        .send()
        .await;

    if let Err(err) = result {
        log::warn!("delete_object failed, attempting region discovery: {}", err);

        if let Some(new_client) =
            detect_region_client(&active_profile, &bucket_name, s3_state).await?
        {
            new_client
                .delete_object()
                .bucket(&bucket_name)
                .key(&key)
                .send()
                .await
                .map_err(|e| {
                    crate::error::AppError::S3Error(format!("Retry delete failed: {}", e))
                })?;
        } else {
            return Err(crate::error::AppError::S3Error(err.to_string()));
        }
    }

    invalidate_bucket_cache(s3_state, &active_profile.id, &bucket_name).await;

    Ok(())
}

fn build_delete_request(chunk: &[String]) -> Result<Delete> {
    let mut delete_ids = Vec::new();
    for key in chunk {
        let obj_id = ObjectIdentifier::builder().key(key).build().map_err(|e| {
            crate::error::AppError::S3Error(format!("Invalid object key '{}': {}", key, e))
        })?;
        delete_ids.push(obj_id);
    }

    Delete::builder()
        .set_objects(Some(delete_ids))
        .build()
        .map_err(|e| {
            crate::error::AppError::S3Error(format!("Failed to build delete request: {}", e))
        })
}

fn validate_delete_result(
    bucket_name: &str,
    response: &aws_sdk_s3::operation::delete_objects::DeleteObjectsOutput,
) -> Result<()> {
    let Some(errors) = response.errors.as_ref() else {
        return Ok(());
    };

    if errors.is_empty() {
        return Ok(());
    }

    let failures = errors
        .iter()
        .map(|err| {
            let key = err.key.as_deref().unwrap_or("<unknown>");
            let code = err.code.as_deref().unwrap_or("Unknown");
            let message = err.message.as_deref().unwrap_or("Delete failed");
            format!("{key} ({code}: {message})")
        })
        .collect::<Vec<_>>()
        .join(", ");

    Err(crate::error::AppError::S3Error(format!(
        "Failed to delete some objects in bucket '{}': {}",
        bucket_name, failures
    )))
}

async fn delete_keys_individually(
    client: &aws_sdk_s3::Client,
    bucket_name: &str,
    keys: &[String],
) -> Result<()> {
    for key in keys {
        client
            .delete_object()
            .bucket(bucket_name)
            .key(key)
            .send()
            .await
            .map_err(|err| {
                crate::error::AppError::S3Error(format!(
                    "Fallback delete failed for '{}': {}",
                    key, err
                ))
            })?;
    }

    Ok(())
}

pub async fn delete_objects(
    bucket_name: String,
    bucket_region: Option<String>,
    keys: Vec<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }

    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    delete_objects_with_profile(bucket_name, bucket_region, keys, active_profile, &s3_state).await
}

/// Deletes every object under a folder prefix, the folder's own placeholder
/// included. The whole prefix is listed before anything is deleted, so a
/// listing that fails or exceeds the listing limits deletes nothing. Returns
/// how many objects were deleted.
pub async fn delete_prefix(
    bucket_name: String,
    bucket_region: Option<String>,
    prefix: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<usize> {
    // An empty prefix would be the whole bucket; that is never a folder.
    if prefix.is_empty() || !prefix.ends_with('/') {
        return Err(crate::error::AppError::ConfigError(
            "A folder to delete must be a non-empty prefix ending with '/'.".into(),
        ));
    }
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (client, region) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, &s3_state).await?;
    let keys: Vec<String> = crate::s3::listing::list_recursive(&client, &bucket_name, &prefix)
        .await?
        .into_iter()
        .filter_map(|object| object.key)
        .collect();
    let count = keys.len();
    if count > 0 {
        delete_objects_with_profile(bucket_name, region, keys, active_profile, &s3_state).await?;
    }
    Ok(count)
}

pub(super) async fn delete_objects_with_profile(
    bucket_name: String,
    bucket_region: Option<String>,
    keys: Vec<String>,
    active_profile: crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<()> {
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, s3_state).await?;

    let result = async {
        // Delete in batches of 1000. Some S3-compatible providers support single-object
        // deletion but return service errors for DeleteObjects, so fall back per key.
        for chunk in keys.chunks(1000) {
            let delete = build_delete_request(chunk)?;

            let result = client
                .delete_objects()
                .bucket(&bucket_name)
                .delete(delete.clone())
                .send()
                .await;

            match result {
                Ok(output) => validate_delete_result(&bucket_name, &output)?,
                Err(err) => {
                    // Retry logic for bulk delete
                    log::warn!(
                        "delete_objects failed, attempting region discovery: {}",
                        err
                    );
                    if let Some(new_client) =
                        detect_region_client(&active_profile, &bucket_name, s3_state).await?
                    {
                        match new_client
                            .delete_objects()
                            .bucket(&bucket_name)
                            .delete(delete)
                            .send()
                            .await
                        {
                            Ok(output) => validate_delete_result(&bucket_name, &output)?,
                            Err(retry_err) => {
                                log::warn!(
                                    "delete_objects retry failed, falling back to single deletes: {}",
                                    retry_err
                                );
                                delete_keys_individually(&new_client, &bucket_name, chunk).await?;
                            }
                        }
                    } else {
                        log::warn!(
                             "delete_objects region discovery failed, falling back to single deletes: {}",
                             err
                         );
                        delete_keys_individually(&client, &bucket_name, chunk).await?;
                    }
                }
            }
        }

        Ok(())
    }
    .await;

    invalidate_bucket_cache(s3_state, &active_profile.id, &bucket_name).await;

    result
}
