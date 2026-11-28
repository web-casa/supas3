use super::acl::{classify_acl_error, map_acl_error, parse_object_canned_acl, s3_error_message};
use super::client::{
    detect_region_client, invalidate_bucket_cache, resolve_active_profile, resolve_bucket_client,
};
use crate::commands::profiles::ProfileState;
use crate::credentials::Profile;
use crate::error::Result;
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::Client;

async fn list_keys_for_permission_target(
    client: &Client,
    bucket_name: &str,
    key: &str,
    is_folder: bool,
) -> Result<Vec<String>> {
    if !is_folder {
        return Ok(vec![key.to_string()]);
    }

    let mut keys: Vec<String> = crate::s3::listing::list_recursive(client, bucket_name, key)
        .await?
        .into_iter()
        .filter_map(|object| object.key)
        .collect();
    if keys.is_empty() {
        keys.push(key.to_string());
    }

    Ok(keys)
}

/// Resolves the permission target keys together with the effective region-specific
/// client (updated if bucket-region discovery was needed for listing) so subsequent
/// ACL requests reuse that same client.
async fn resolve_permission_targets(
    active_profile: &Profile,
    bucket_name: &str,
    bucket_region: Option<String>,
    key: &str,
    is_folder: bool,
    s3_state: &S3State,
) -> Result<(Vec<String>, Client)> {
    let (mut client, _) =
        resolve_bucket_client(active_profile, bucket_name, bucket_region, s3_state).await?;

    let target_keys =
        match list_keys_for_permission_target(&client, bucket_name, key, is_folder).await {
            Ok(keys) => keys,
            Err(err) => {
                log::warn!(
                    "Permission target listing failed, attempting region discovery: {}",
                    err
                );
                if let Some(new_client) =
                    detect_region_client(active_profile, bucket_name, s3_state).await?
                {
                    client = new_client;
                    list_keys_for_permission_target(&client, bucket_name, key, is_folder).await?
                } else {
                    return Err(err);
                }
            }
        };

    Ok((target_keys, client))
}
#[derive(serde::Serialize)]
pub struct ObjectAclGrant {
    pub grantee_type: Option<String>,
    pub display_name: Option<String>,
    pub id: Option<String>,
    pub uri: Option<String>,
    pub email_address: Option<String>,
    pub permission: Option<String>,
}

#[derive(serde::Serialize)]
pub struct ObjectPermissions {
    pub key: String,
    pub is_folder: bool,
    pub status: String,
    pub message: Option<String>,
    pub owner_display_name: Option<String>,
    pub owner_id: Option<String>,
    pub grants: Vec<ObjectAclGrant>,
    pub target_count: usize,
}

#[derive(serde::Serialize)]
pub struct SetObjectPermissionsResult {
    pub affected_count: usize,
}

pub async fn get_object_permissions(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    is_folder: bool,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectPermissions> {
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (mut target_keys, client) = resolve_permission_targets(
        &active_profile,
        &bucket_name,
        bucket_region,
        &key,
        is_folder,
        &s3_state,
    )
    .await?;

    target_keys.sort();
    let representative_key = target_keys
        .first()
        .cloned()
        .ok_or_else(|| crate::error::AppError::S3Error("No permission target found".to_string()))?;

    let output = match client
        .get_object_acl()
        .bucket(&bucket_name)
        .key(&representative_key)
        .send()
        .await
    {
        Ok(output) => output,
        Err(err) => {
            let error_string = s3_error_message(&err);
            if let Some((status, message)) = classify_acl_error(&error_string) {
                return Ok(ObjectPermissions {
                    key,
                    is_folder,
                    status: status.to_string(),
                    message: Some(message.to_string()),
                    owner_display_name: None,
                    owner_id: None,
                    grants: Vec::new(),
                    target_count: target_keys.len(),
                });
            }
            return Err(crate::error::AppError::S3Error(error_string));
        }
    };

    let grants = output
        .grants()
        .iter()
        .map(|grant| {
            let grantee = grant.grantee();
            ObjectAclGrant {
                grantee_type: grantee.map(|g| g.r#type().as_str().to_string()),
                display_name: grantee
                    .and_then(|g| g.display_name())
                    .map(|value| value.to_string()),
                id: grantee.and_then(|g| g.id()).map(|value| value.to_string()),
                uri: grantee.and_then(|g| g.uri()).map(|value| value.to_string()),
                email_address: grantee
                    .and_then(|g| g.email_address())
                    .map(|value| value.to_string()),
                permission: grant.permission().map(|value| value.as_str().to_string()),
            }
        })
        .collect();

    Ok(ObjectPermissions {
        key,
        is_folder,
        status: "available".to_string(),
        message: None,
        owner_display_name: output
            .owner()
            .and_then(|owner| owner.display_name())
            .map(|value| value.to_string()),
        owner_id: output
            .owner()
            .and_then(|owner| owner.id())
            .map(|value| value.to_string()),
        grants,
        target_count: target_keys.len(),
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn set_object_permissions(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    is_folder: bool,
    canned_acl: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<SetObjectPermissionsResult> {
    let acl = parse_object_canned_acl(&canned_acl)?;
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (target_keys, client) = resolve_permission_targets(
        &active_profile,
        &bucket_name,
        bucket_region,
        &key,
        is_folder,
        &s3_state,
    )
    .await?;

    for target_key in &target_keys {
        client
            .put_object_acl()
            .bucket(&bucket_name)
            .key(target_key)
            .acl(acl.clone())
            .send()
            .await
            .map_err(map_acl_error)?;
    }

    invalidate_bucket_cache(&s3_state, &active_profile.id, &bucket_name).await;

    Ok(SetObjectPermissionsResult {
        affected_count: target_keys.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::resolve_permission_targets;
    use crate::commands::test_s3::{response, scripted_endpoint};
    use crate::credentials::{CredentialType, Profile};
    use crate::s3::S3ClientManager;
    use aws_sdk_s3::Client;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    fn test_native_client(endpoint: &str, region: &'static str) -> Client {
        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new(region))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "AKIA", "SECRET", None, None, "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard().with_max_attempts(1))
            .build();
        Client::from_conf(config)
    }

    #[tokio::test]
    async fn resolve_permission_targets_reuses_discovered_region_client() {
        let err_body = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>AuthorizationHeaderMalformed</Code><Message>wrong region</Message></Error>"#;
        let loc_body = r#"<?xml version="1.0" encoding="UTF-8"?><LocationConstraint>eu-west-1</LocationConstraint>"#;
        let list_body = r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>b</Name><IsTruncated>false</IsTruncated><Contents><Key>dir/a.txt</Key><Size>1</Size></Contents></ListBucketResult>"#;
        let (endpoint, server) = scripted_endpoint(vec![
            response(400, "Content-Type: application/xml\r\n", err_body),
            response(200, "Content-Type: application/xml\r\n", loc_body),
            response(200, "Content-Type: application/xml\r\n", list_body),
        ])
        .await;

        let profile = Profile::new(
            "perm-region".into(),
            CredentialType::Manual {
                access_key_id: "AKIA".into(),
                secret_access_key: "SECRET".into(),
            },
            Some("us-east-1".into()),
        );
        let manager = S3ClientManager::new();
        manager.insert_test_client(
            &profile,
            "us-east-1",
            test_native_client(&endpoint, "us-east-1"),
        );
        manager.insert_test_client(
            &profile,
            "eu-west-1",
            test_native_client(&endpoint, "eu-west-1"),
        );
        let s3_state = Arc::new(RwLock::new(manager));

        let (keys, effective_client) = resolve_permission_targets(
            &profile,
            "b",
            Some("us-east-1".into()),
            "dir/",
            true,
            &s3_state,
        )
        .await
        .expect("region discovery should retry and succeed");

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[2].contains("/eu-west-1/s3/"),
            "retry request must sign for discovered region: {}",
            requests[2]
        );
        assert_eq!(keys, vec!["dir/a.txt"]);
        assert_eq!(
            s3_state
                .read()
                .await
                .get_bucket_region(&profile, "b")
                .as_deref(),
            Some("eu-west-1")
        );
        // The returned client itself must be signed for the discovered region.
        assert_eq!(
            effective_client.config().region().map(|r| r.as_ref()),
            Some("eu-west-1")
        );
    }
}
