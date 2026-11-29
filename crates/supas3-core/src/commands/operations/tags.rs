// SPDX-License-Identifier: AGPL-3.0-or-later
//! Object tagging: reading, validating, updating, and deleting S3 object tags.
//!
//! S3 `PutObjectTagging` and `DeleteObjectTagging` do not provide server-side
//! atomic conditional headers (`If-Match`). To prevent writing tags onto a
//! newer object version the user has not seen, all operations preserve and
//! forward `version_id` when present, serialize local writes per process, and
//! perform a best-effort read-and-compare against `expected_tags` when given.

use super::acl::{classify_s3_feature_error, s3_error_message, S3FeatureErrorKind};
use super::client::{
    detect_region_client, invalidate_bucket_cache, resolve_active_profile, resolve_bucket_client,
};
use crate::commands::profiles::ProfileState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::guard::is_native_aws;
use crate::s3::S3State;
use aws_sdk_s3::types::{Tag, Tagging};
use aws_sdk_s3::Client;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

/// Maximum number of tags permitted per S3 object.
pub const MAX_OBJECT_TAGS: usize = 10;
/// Maximum tag key length in Unicode scalar values.
pub const MAX_TAG_KEY_CHARS: usize = 128;
/// Maximum tag value length in Unicode scalar values.
pub const MAX_TAG_VALUE_CHARS: usize = 256;

type TagLockMap = HashMap<(String, String), Weak<tokio::sync::Mutex<()>>>;

static TAG_LOCKS: LazyLock<std::sync::Mutex<TagLockMap>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Serializes in-process tag read-modify-write operations on the same `(bucket, key)`
/// across both single-object tag edits and batch tag updates without blocking unrelated objects.
pub(super) async fn lock_object_tags(bucket: &str, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let mutex = {
        let mut map = TAG_LOCKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() > 256 {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        let lock_key = (bucket.to_string(), key.to_string());
        if let Some(existing) = map.get(&lock_key).and_then(Weak::upgrade) {
            existing
        } else {
            let created = Arc::new(tokio::sync::Mutex::new(()));
            map.insert(lock_key, Arc::downgrade(&created));
            created
        }
    };
    mutex.lock_owned().await
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObjectTag {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ObjectTags {
    /// `"available"` | `"unsupported"` | `"access_denied"`
    pub status: String,
    pub message: Option<String>,
    /// Version ID returned by `GetObjectTagging`, used to pin subsequent tag edits.
    pub version_id: Option<String>,
    pub tags: Vec<ObjectTag>,
}

fn is_aws_allowed_tag_char(ch: char) -> bool {
    ch.is_alphabetic()
        || ch.is_numeric()
        || ch == ' '
        || matches!(ch, '+' | '-' | '=' | '.' | '_' | ':' | '/' | '@')
}

/// Validates an object tag set against universal S3 limits and (when targeting
/// native AWS S3) AWS S3's stricter character-set and reserved-prefix rules.
pub fn validate_object_tags(tags: &[ObjectTag], is_aws_native: bool) -> Result<()> {
    if tags.len() > MAX_OBJECT_TAGS {
        return Err(AppError::ConfigError(format!(
            "An object can have at most {MAX_OBJECT_TAGS} tags (got {}).",
            tags.len()
        )));
    }

    let mut seen_keys = HashSet::with_capacity(tags.len());
    for tag in tags {
        if tag.key.is_empty() {
            return Err(AppError::ConfigError(
                "Tag keys cannot be empty.".to_string(),
            ));
        }
        let key_chars = tag.key.chars().count();
        if key_chars > MAX_TAG_KEY_CHARS {
            return Err(AppError::ConfigError(format!(
                "Tag key '{}' exceeds the {MAX_TAG_KEY_CHARS}-character limit ({key_chars}).",
                tag.key
            )));
        }
        let value_chars = tag.value.chars().count();
        if value_chars > MAX_TAG_VALUE_CHARS {
            return Err(AppError::ConfigError(format!(
                "Value for tag '{}' exceeds the {MAX_TAG_VALUE_CHARS}-character limit ({value_chars}).",
                tag.key
            )));
        }
        if tag.key.chars().any(char::is_control) {
            return Err(AppError::ConfigError(format!(
                "Tag key '{}' contains a control character.",
                tag.key
            )));
        }
        if tag.value.chars().any(char::is_control) {
            return Err(AppError::ConfigError(format!(
                "Value for tag '{}' contains a control character.",
                tag.key
            )));
        }
        if !seen_keys.insert(tag.key.as_str()) {
            return Err(AppError::ConfigError(format!(
                "Duplicate tag key '{}'. Tag keys must be unique.",
                tag.key
            )));
        }
        if is_aws_native {
            if tag
                .key
                .as_bytes()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"aws:"))
            {
                return Err(AppError::ConfigError(format!(
                    "Tag key '{}' uses the reserved 'aws:' prefix, which Amazon S3 forbids.",
                    tag.key
                )));
            }
            if let Some(bad) = tag.key.chars().find(|&c| !is_aws_allowed_tag_char(c)) {
                return Err(AppError::ConfigError(format!(
                    "Tag key '{}' contains character '{}' which is not allowed by Amazon S3 (allowed: letters, numbers, spaces, and + - = . _ : / @).",
                    tag.key, bad
                )));
            }
            if let Some(bad) = tag.value.chars().find(|&c| !is_aws_allowed_tag_char(c)) {
                return Err(AppError::ConfigError(format!(
                    "Value for tag '{}' contains character '{}' which is not allowed by Amazon S3 (allowed: letters, numbers, spaces, and + - = . _ : / @).",
                    tag.key, bad
                )));
            }
        }
    }

    Ok(())
}

/// Returns tags sorted stably by key (and value) for deterministic comparison and display.
pub(crate) fn normalize_tags(mut tags: Vec<ObjectTag>) -> Vec<ObjectTag> {
    tags.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.value.cmp(&b.value)));
    tags
}

pub(crate) async fn read_object_tags_with_client(
    client: &Client,
    bucket_name: &str,
    key: &str,
    version_id: Option<&str>,
) -> Result<ObjectTags> {
    let response = tokio::time::timeout(
        Duration::from_secs(60),
        client
            .get_object_tagging()
            .bucket(bucket_name)
            .key(key)
            .set_version_id(version_id.map(str::to_string))
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Reading object tags timed out.".into()))?;

    match response {
        Ok(output) => {
            let version_id = output
                .version_id()
                .map(str::to_string)
                .or_else(|| version_id.map(str::to_string));
            let tags = normalize_tags(
                output
                    .tag_set()
                    .iter()
                    .map(|tag| ObjectTag {
                        key: tag.key().to_string(),
                        value: tag.value().to_string(),
                    })
                    .collect(),
            );
            Ok(ObjectTags {
                status: "available".to_string(),
                message: None,
                version_id,
                tags,
            })
        }
        Err(error) => {
            let error_string = s3_error_message(&error);
            match classify_s3_feature_error(&error) {
                S3FeatureErrorKind::AccessDenied => Ok(ObjectTags {
                    status: "access_denied".to_string(),
                    message: Some(
                        "Your credentials do not allow viewing or editing tags for this object."
                            .to_string(),
                    ),
                    version_id: version_id.map(str::to_string),
                    tags: Vec::new(),
                }),
                S3FeatureErrorKind::Unsupported | S3FeatureErrorKind::AclDisabled => {
                    Ok(ObjectTags {
                        status: "unsupported".to_string(),
                        message: Some(
                            "Object tags are not supported by this bucket or service.".to_string(),
                        ),
                        version_id: version_id.map(str::to_string),
                        tags: Vec::new(),
                    })
                }
                S3FeatureErrorKind::Other => Err(AppError::S3Error(error_string)),
            }
        }
    }
}

pub(crate) async fn write_object_tags_with_client(
    client: &Client,
    bucket_name: &str,
    key: &str,
    version_id: Option<&str>,
    tags: Vec<ObjectTag>,
    expected_tags: Option<Vec<ObjectTag>>,
) -> Result<()> {
    validate_object_tags(&tags, is_native_aws(client))?;

    let _guard = lock_object_tags(bucket_name, key).await;
    let mut effective_version_id = version_id.map(str::to_string);

    if let Some(expected) = expected_tags {
        let current = read_object_tags_with_client(client, bucket_name, key, version_id).await?;
        if current.status != "available" {
            return Err(AppError::S3Error(current.message.unwrap_or_else(|| {
                "Could not verify the object's current tags before saving.".to_string()
            })));
        }
        if current.tags != normalize_tags(expected) {
            return Err(AppError::S3Error(
                "The object's tags changed since they were opened. Refresh and try again; nothing was changed."
                    .to_string(),
            ));
        }
        // Pin subsequent write/delete to the version we just verified when the
        // caller did not supply one explicitly (prevents writing to a newer version).
        if effective_version_id.is_none() {
            effective_version_id = current.version_id;
        }
    }

    if tags.is_empty() {
        tokio::time::timeout(
            Duration::from_secs(60),
            client
                .delete_object_tagging()
                .bucket(bucket_name)
                .key(key)
                .set_version_id(effective_version_id)
                .send(),
        )
        .await
        .map_err(|_| AppError::S3Error("Clearing object tags timed out.".into()))?
        .map_err(|error| map_tag_write_error(&error))?;
    } else {
        let mut sdk_tags = Vec::with_capacity(tags.len());
        for tag in &tags {
            let built = Tag::builder()
                .key(&tag.key)
                .value(&tag.value)
                .build()
                .map_err(|err| {
                    AppError::ConfigError(format!("Invalid tag '{}': {err}", tag.key))
                })?;
            sdk_tags.push(built);
        }
        let tagging = Tagging::builder()
            .set_tag_set(Some(sdk_tags))
            .build()
            .map_err(|err| AppError::ConfigError(format!("Invalid tag set: {err}")))?;

        tokio::time::timeout(
            Duration::from_secs(60),
            client
                .put_object_tagging()
                .bucket(bucket_name)
                .key(key)
                .set_version_id(effective_version_id)
                .tagging(tagging)
                .send(),
        )
        .await
        .map_err(|_| AppError::S3Error("Saving object tags timed out.".into()))?
        .map_err(|error| map_tag_write_error(&error))?;
    }

    Ok(())
}

fn map_tag_write_error<E: aws_sdk_s3::error::ProvideErrorMetadata>(
    error: &aws_sdk_s3::error::SdkError<E>,
) -> AppError {
    let detail = s3_error_message(error);
    match classify_s3_feature_error(error) {
        S3FeatureErrorKind::AccessDenied => {
            AppError::AccessDenied(format!("The service refused the tag change: {detail}"))
        }
        S3FeatureErrorKind::Unsupported | S3FeatureErrorKind::AclDisabled => AppError::S3Error(
            format!("Object tagging is not supported by this bucket or service ({detail})"),
        ),
        S3FeatureErrorKind::Other => AppError::S3Error(format!("Updating tags failed: {detail}")),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn get_object_tags(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    version_id: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectTags> {
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, &s3_state).await?;

    match read_object_tags_with_client(&client, &bucket_name, &key, version_id.as_deref()).await {
        Ok(result) => Ok(result),
        Err(err) if is_native_aws(&client) => {
            if let Some(new_client) =
                detect_region_client(&active_profile, &bucket_name, &s3_state).await?
            {
                read_object_tags_with_client(&new_client, &bucket_name, &key, version_id.as_deref())
                    .await
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn put_object_tags(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    version_id: Option<String>,
    tags: Vec<ObjectTag>,
    expected_tags: Option<Vec<ObjectTag>>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, &s3_state).await?;

    write_object_tags_with_client(
        &client,
        &bucket_name,
        &key,
        version_id.as_deref(),
        tags,
        expected_tags,
    )
    .await?;

    invalidate_bucket_cache(&s3_state, &active_profile.id, &bucket_name).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn delete_object_tags(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    version_id: Option<String>,
    expected_tags: Option<Vec<ObjectTag>>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    put_object_tags(
        bucket_name,
        bucket_region,
        key,
        version_id,
        Vec::new(),
        expected_tags,
        expected_profile_id,
        profile_state,
        s3_state,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{header, response, scripted_endpoint};
    use crate::credentials::{Addressing, CredentialType, Profile, WriteGuard};
    use crate::s3::guard::{BucketDomainInterceptor, WriteGuardInterceptor};
    use crate::s3::S3ClientManager;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    fn tag(k: &str, v: &str) -> ObjectTag {
        ObjectTag {
            key: k.to_string(),
            value: v.to_string(),
        }
    }

    fn test_client(
        endpoint: &str,
        guard: Option<WriteGuard>,
        bound_bucket: Option<&str>,
    ) -> Client {
        let mut builder = aws_sdk_s3::config::Builder::new()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "AKIA", "SECRET", None, None, "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard().with_max_attempts(1));
        if let Some(guard) = guard {
            builder = builder.interceptor(WriteGuardInterceptor::new(guard));
        }
        if let Some(bucket) = bound_bucket {
            builder = builder.interceptor(BucketDomainInterceptor::new(bucket));
        }
        Client::from_conf(builder.build())
    }

    #[test]
    fn validate_object_tags_enforces_limits_unicode_and_aws_rules() {
        // Valid AWS tags including UTF-8 letters/numbers/spaces and allowed symbols.
        validate_object_tags(
            &[
                tag("env", "prod-1"),
                tag("团队", "核心_研发 +v2/a@b:c=d.e"),
                tag("empty_val", ""),
            ],
            true,
        )
        .unwrap();

        // Max 10 tags limit.
        let eleven: Vec<_> = (0..11).map(|i| tag(&format!("k{i}"), "v")).collect();
        assert!(validate_object_tags(&eleven, true).is_err());
        assert!(validate_object_tags(&eleven[..10], true).is_ok());

        // Empty key rejected.
        assert!(validate_object_tags(&[tag("", "v")], false).is_err());

        // Duplicate key (case-sensitive) rejected; different case allowed.
        assert!(validate_object_tags(&[tag("Env", "1"), tag("Env", "2")], true).is_err());
        assert!(validate_object_tags(&[tag("Env", "1"), tag("env", "2")], true).is_ok());

        // Non-BMP Unicode characters count as 1 Unicode scalar each, not 4 UTF-8 bytes.
        let non_bmp_128 = "🚀".repeat(128);
        let non_bmp_129 = "🚀".repeat(129);
        assert!(validate_object_tags(&[tag(&non_bmp_128, "ok")], false).is_ok());
        assert!(validate_object_tags(&[tag(&non_bmp_129, "ok")], false).is_err());
        let value_256 = "中".repeat(256);
        let value_257 = "中".repeat(257);
        assert!(validate_object_tags(&[tag("k", &value_256)], true).is_ok());
        assert!(validate_object_tags(&[tag("k", &value_257)], true).is_err());

        // Control chars rejected everywhere.
        assert!(validate_object_tags(&[tag("k\n1", "v")], false).is_err());
        assert!(validate_object_tags(&[tag("k", "v\t1")], false).is_err());

        // AWS reserved prefix & illegal chars rejected on native AWS, allowed on custom endpoints.
        assert!(validate_object_tags(&[tag("aws:owner", "me")], true).is_err());
        assert!(validate_object_tags(&[tag("AWS:owner", "me")], true).is_err());
        assert!(validate_object_tags(&[tag("aws:owner", "me")], false).is_ok());

        assert!(validate_object_tags(&[tag("bad<key>", "v")], true).is_err());
        assert!(validate_object_tags(&[tag("k", "bad?val%1")], true).is_err());
        assert!(validate_object_tags(&[tag("k", "🚀")], true).is_err());
        assert!(validate_object_tags(&[tag("bad<key>", "bad?val%1")], false).is_ok());
    }

    #[tokio::test]
    async fn read_object_tags_classifies_403_with_not_implemented_text_as_access_denied() {
        let forbidden_body = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>AccessDenied</Code><Message>This operation is not implemented for your IAM role</Message></Error>"#;
        let not_impl_body = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>NotImplemented</Code><Message>Not implemented</Message></Error>"#;
        let ok_body = r#"<?xml version="1.0" encoding="UTF-8"?><Tagging><TagSet><Tag><Key>b</Key><Value>2</Value></Tag><Tag><Key>a</Key><Value>1</Value></Tag></TagSet></Tagging>"#;

        let (endpoint, _server) = scripted_endpoint(vec![
            response(403, "Content-Type: application/xml\r\n", forbidden_body),
            response(501, "Content-Type: application/xml\r\n", not_impl_body),
            response(
                200,
                "Content-Type: application/xml\r\nx-amz-version-id: ver-42\r\n",
                ok_body,
            ),
        ])
        .await;

        let client = test_client(&endpoint, Some(WriteGuard::CheckFirst), None);

        let denied = read_object_tags_with_client(&client, "b", "k", None)
            .await
            .unwrap();
        assert_eq!(denied.status, "access_denied");

        let unsup = read_object_tags_with_client(&client, "b", "k", None)
            .await
            .unwrap();
        assert_eq!(unsup.status, "unsupported");

        let ok = read_object_tags_with_client(&client, "b", "k", None)
            .await
            .unwrap();
        assert_eq!(ok.status, "available");
        assert_eq!(ok.version_id.as_deref(), Some("ver-42"));
        assert_eq!(ok.tags, vec![tag("a", "1"), tag("b", "2")]);
    }

    #[tokio::test]
    async fn write_object_tags_pins_version_detects_conflict_and_uses_delete_for_empty() {
        let initial_xml = r#"<?xml version="1.0" encoding="UTF-8"?><Tagging><TagSet><Tag><Key>a</Key><Value>1</Value></Tag></TagSet></Tagging>"#;
        let changed_xml = r#"<?xml version="1.0" encoding="UTF-8"?><Tagging><TagSet><Tag><Key>a</Key><Value>999</Value></Tag></TagSet></Tagging>"#;

        let (endpoint, server) = scripted_endpoint(vec![
            // 1. Conflict check reads changed tags -> aborts before PUT.
            response(200, "Content-Type: application/xml\r\n", changed_xml),
            // 2. Matching expected tags -> PUT ?tagging&versionId=v7 with Content-MD5.
            response(200, "Content-Type: application/xml\r\n", initial_xml),
            response(200, "", ""),
            // 3. Empty tag set -> DELETE ?tagging&versionId=v7.
            response(204, "", ""),
        ])
        .await;

        let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite), None);

        let err = write_object_tags_with_client(
            &client,
            "b",
            "doc.txt",
            Some("v7"),
            vec![tag("a", "2")],
            Some(vec![tag("a", "1")]),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");

        write_object_tags_with_client(
            &client,
            "b",
            "doc.txt",
            Some("v7"),
            vec![tag("a", "2")],
            Some(vec![tag("a", "1")]),
        )
        .await
        .unwrap();

        write_object_tags_with_client(&client, "b", "doc.txt", Some("v7"), vec![], None)
            .await
            .unwrap();

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].starts_with("GET "));
        assert!(requests[0].contains("versionId=v7"));
        assert!(requests[2].starts_with("PUT "));
        assert!(requests[2].contains("versionId=v7"));
        assert!(header(&requests[2], "content-md5").is_some());
        assert!(requests[3].starts_with("DELETE "));
        assert!(requests[3].contains("tagging"));
        assert!(requests[3].contains("versionId=v7"));
    }

    #[tokio::test]
    async fn env_configured_custom_endpoint_uses_custom_tag_rules() {
        // A client with WriteGuardInterceptor (as built for AWS_ENDPOINT_URL) is NOT native AWS.
        let (endpoint, server) = scripted_endpoint(vec![response(200, "", "")]).await;
        let client = test_client(&endpoint, Some(WriteGuard::CheckFirst), None);
        assert!(!is_native_aws(&client));
        write_object_tags_with_client(
            &client,
            "b",
            "k",
            None,
            vec![tag("aws:custom", "ok?")],
            None,
        )
        .await
        .unwrap();
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn tags_command_enforces_bucket_domain_boundary() {
        let mut profile = Profile::new(
            "bound".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "https://cdn.example.com".into(),
                access_key_id: "AKIA".into(),
                secret_access_key: "SECRET".into(),
            },
            Some("us-east-1".into()),
        );
        profile.compat.addressing = Addressing::BucketDomain;
        profile.compat.default_bucket = Some("allowed-bucket".into());
        let profile_id = profile.id.clone();

        let temp = tempfile::tempdir().unwrap();
        let mut manager =
            crate::credentials::ProfileManager::new(temp.path().to_path_buf(), true).unwrap();
        manager.add_profile(profile).await.unwrap();
        manager.set_active_profile(&profile_id).await.unwrap();

        let profile_state: ProfileState = Arc::new(RwLock::new(manager));
        let s3_state: S3State = Arc::new(RwLock::new(S3ClientManager::new()));

        let err = get_object_tags(
            "other-bucket".into(),
            None,
            "k".into(),
            None,
            profile_id,
            State::new(&profile_state),
            State::new(&s3_state),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("bound to bucket"), "{err}");
    }
}
