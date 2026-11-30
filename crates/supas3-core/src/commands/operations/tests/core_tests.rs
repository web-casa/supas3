#[test]
fn properties_seen_are_compared_whole() {
    let mut metadata = std::collections::HashMap::new();
    metadata.insert("e2iid".to_string(), "1".to_string());
    let seen = super::SeenProperties {
        etag: "\"e\"".into(),
        content_type: Some("text/plain".into()),
        metadata: metadata.clone(),
        storage_class: Some("STANDARD".into()),
        last_modified: Some("2026-10-22T10:00:00Z".into()),
    };
    let now = Some("2026-10-22T10:00:00Z");
    assert!(seen.matches(Some("text/plain"), Some(&metadata), Some("STANDARD"), now));
    // S3 omits default STANDARD on some responses; None and STANDARD compare equal.
    assert!(seen.matches(Some("text/plain"), Some(&metadata), None, now));
    assert!(!seen.matches(
        Some("text/plain"),
        Some(&metadata),
        Some("STANDARD_IA"),
        now
    ));
    assert!(!seen.matches(Some("text/html"), Some(&metadata), Some("STANDARD"), now));
    assert!(!seen.matches(Some("text/plain"), None, Some("STANDARD"), now));
    assert!(!seen.matches(
        Some("text/plain"),
        Some(&metadata),
        Some("STANDARD"),
        Some("2026-10-22T10:00:01Z")
    ));
    let bare = super::SeenProperties {
        content_type: None,
        metadata: Default::default(),
        storage_class: None,
        ..seen
    };
    // No metadata reported is the same as none seen.
    assert!(bare.matches(None, None, None, now));
    assert!(bare.matches(None, None, Some("STANDARD"), now));
    assert!(!bare.matches(Some("application/octet-stream"), None, None, now));
}

use super::{
    classify_acl_error, copy_source, encode_object_tags, multipart_copy_content_type,
    quoted_acl_value,
};
use crate::credentials::{CredentialType, Profile};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{Tag, Tagging};

#[test]
fn e2s_owner_grant_without_an_id_is_its_default_acl() {
    use super::acl_to_preserve;
    use aws_sdk_s3::operation::get_object_acl::GetObjectAclOutput;
    use aws_sdk_s3::types::{Grant, Grantee, Owner, Permission, Type};
    let grant = |id: Option<&str>, permission: Permission| {
        let mut grantee = Grantee::builder().r#type(Type::CanonicalUser);
        if let Some(id) = id {
            grantee = grantee.id(id);
        }
        Grant::builder()
            .permission(permission)
            .grantee(grantee.build().unwrap())
            .build()
    };
    let acl = |grants: Vec<Grant>| {
        GetObjectAclOutput::builder()
            .owner(Owner::builder().id("owner").build())
            .set_grants(Some(grants))
            .build()
    };
    // The owner's grant, by ID, is carried over as it always was.
    let own = acl(vec![grant(Some("owner"), Permission::FullControl)]);
    assert!(acl_to_preserve(&own, false).unwrap().is_some());
    // e2: the owner's grant without an ID is the default there only.
    let e2 = acl(vec![grant(None, Permission::FullControl)]);
    assert!(acl_to_preserve(&e2, true).unwrap().is_none());
    assert!(acl_to_preserve(&e2, false).is_err());
    // Another grant beside it is carried over, or refused if unreadable.
    let shared = acl(vec![
        grant(Some("owner"), Permission::FullControl),
        grant(Some("friend"), Permission::Read),
    ]);
    assert!(acl_to_preserve(&shared, true).unwrap().is_some());
    let with_e2_owner = acl(vec![
        grant(None, Permission::FullControl),
        grant(Some("friend"), Permission::Read),
    ]);
    assert!(acl_to_preserve(&with_e2_owner, true).is_err());
    // A grant with no permission is malformed.
    let malformed = acl(vec![
        grant(Some("owner"), Permission::FullControl),
        Grant::builder()
            .grantee(
                Grantee::builder()
                    .r#type(Type::CanonicalUser)
                    .id("x")
                    .build()
                    .unwrap(),
            )
            .build(),
    ]);
    assert!(acl_to_preserve(&malformed, true).is_err());
    // Someone else's single grant is not the default.
    let other = acl(vec![grant(Some("someone"), Permission::FullControl)]);
    assert!(acl_to_preserve(&other, false).unwrap().is_some());
}

#[test]
fn copy_source_encodes_keys_and_pins_versioned_objects() {
    assert_eq!(
        copy_source("bucket", "folder/a file#.txt", None),
        "bucket/folder%2Fa%20file%23.txt"
    );
    assert_eq!(
        copy_source("bucket", "folder/a.txt", Some("version+one=")),
        "bucket/folder%2Fa.txt?versionId=version%2Bone%3D"
    );
}

#[test]
fn multipart_copy_tag_header_is_url_encoded() {
    let tags = vec![
        Tag::builder()
            .key("team name")
            .value("web+docs")
            .build()
            .unwrap(),
        Tag::builder().key("empty").value("").build().unwrap(),
    ];

    assert_eq!(
        encode_object_tags(&tags).as_deref(),
        Some("team%20name=web%2Bdocs&empty=")
    );
    assert_eq!(encode_object_tags(&[]), None);
}

#[test]
fn acl_preservation_escapes_values_and_classifies_provider_errors() {
    assert_eq!(
        quoted_acl_value("id", "user\\\"one").unwrap(),
        "id=\"user\\\\\\\"one\""
    );
    assert!(quoted_acl_value("id", "bad\nvalue").is_err());
    assert_eq!(
        classify_acl_error("AccessControlListNotSupported"),
        Some((
            "unsupported",
            "ACL permissions are not supported for this bucket or provider. The bucket may use Object Ownership with ACLs disabled."
        ))
    );
    assert!(matches!(
        classify_acl_error("403 AccessDenied"),
        Some(("access_denied", _))
    ));
    // 403 must still classify as access_denied even if the message mentions "not implemented".
    assert!(matches!(
        classify_acl_error(
            "AccessDenied (HTTP 403): This policy is not implemented for guest users"
        ),
        Some(("access_denied", _))
    ));
}

/// Run with SUPAS3_S3_TEST_ENDPOINT=http://127.0.0.1:<port> against MinIO.
#[tokio::test]
#[ignore = "requires an S3-compatible integration-test endpoint"]
async fn multipart_content_type_copy_preserves_object_state() {
    let endpoint = std::env::var("SUPAS3_S3_TEST_ENDPOINT")
        .expect("SUPAS3_S3_TEST_ENDPOINT must identify the test S3 endpoint");
    let access_key =
        std::env::var("SUPAS3_S3_TEST_ACCESS_KEY").unwrap_or_else(|_| "minioadmin".into());
    let secret_key =
        std::env::var("SUPAS3_S3_TEST_SECRET_KEY").unwrap_or_else(|_| "minioadmin".into());
    let profile = Profile::new(
        "content-type-integration".to_string(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: access_key,
            secret_access_key: secret_key,
        },
        Some("us-east-1".to_string()),
    );
    let sdk_config = crate::s3::client::load_sdk_config(&profile, None)
        .await
        .unwrap();
    let client = crate::s3::client::client_from_sdk_config(&sdk_config, &profile);
    let bucket = format!("supas3-content-type-{}", uuid::Uuid::new_v4().simple());
    let key = "folder/a file.bin";
    client
        .create_bucket()
        .bucket(&bucket)
        .send()
        .await
        .expect("test bucket should be created");

    let path = std::env::temp_dir().join(format!(
        "supas3-content-type-{}.bin",
        uuid::Uuid::new_v4().simple()
    ));
    let file = tokio::fs::File::create(&path)
        .await
        .expect("sparse test file should be created");
    let size = 129 * 1024 * 1024;
    file.set_len(size)
        .await
        .expect("sparse test file should be sized");
    drop(file);

    client
        .put_object()
        .bucket(&bucket)
        .key(key)
        .content_type("application/octet-stream")
        .cache_control("max-age=60")
        .metadata("owner", "supas3")
        .body(
            ByteStream::from_path(&path)
                .await
                .expect("test body should be readable"),
        )
        .send()
        .await
        .expect("source object should be uploaded");
    client
        .put_object_tagging()
        .bucket(&bucket)
        .key(key)
        .tagging(
            Tagging::builder()
                .tag_set(
                    Tag::builder()
                        .key("team name")
                        .value("web+docs")
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("source tags should be applied");

    let head = client
        .head_object()
        .bucket(&bucket)
        .key(key)
        .send()
        .await
        .expect("source metadata should be readable");
    multipart_copy_content_type(
        &client,
        &bucket,
        key,
        "text/html; charset=utf-8",
        &head,
        None,
    )
    .await
    .expect("multipart copy should complete");

    let copied = client
        .head_object()
        .bucket(&bucket)
        .key(key)
        .send()
        .await
        .expect("copied metadata should be readable");
    assert_eq!(copied.content_length(), Some(size as i64));
    assert_eq!(copied.content_type(), Some("text/html; charset=utf-8"));
    assert_eq!(copied.cache_control(), Some("max-age=60"));
    assert_eq!(
        copied
            .metadata()
            .and_then(|metadata| metadata.get("owner"))
            .map(String::as_str),
        Some("supas3")
    );

    let tags = client
        .get_object_tagging()
        .bucket(&bucket)
        .key(key)
        .send()
        .await
        .expect("copied tags should be readable");
    assert_eq!(tags.tag_set().len(), 1);
    assert_eq!(tags.tag_set()[0].key(), "team name");
    assert_eq!(tags.tag_set()[0].value(), "web+docs");
    let incomplete = client
        .list_multipart_uploads()
        .bucket(&bucket)
        .send()
        .await
        .expect("multipart uploads should be listable");
    assert!(incomplete.uploads().is_empty());

    client
        .delete_object()
        .bucket(&bucket)
        .key(key)
        .send()
        .await
        .expect("test object should be deleted");
    client
        .delete_bucket()
        .bucket(&bucket)
        .send()
        .await
        .expect("test bucket should be deleted");
    tokio::fs::remove_file(path)
        .await
        .expect("sparse test file should be deleted");
}
