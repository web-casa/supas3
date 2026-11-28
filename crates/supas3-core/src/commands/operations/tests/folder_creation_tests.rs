use super::put_object_with_profile;
use crate::commands::test_s3::{response, scripted_endpoint};
use crate::credentials::{CredentialType, Profile};
use crate::s3::S3ClientManager;
use std::sync::Arc;
use tokio::sync::RwLock;

#[tokio::test]
#[ignore = "requires a disposable S3-compatible bucket"]
async fn folder_round_trip_against_compatibility_endpoint() {
    let bucket = std::env::var("SUPAS3_S3_TEST_BUCKET").unwrap();
    let region = std::env::var("SUPAS3_S3_TEST_REGION").unwrap_or_else(|_| "us-east-1".into());
    let profile = Profile::new(
        "Compatibility test".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: std::env::var("SUPAS3_S3_TEST_ENDPOINT").unwrap(),
            access_key_id: std::env::var("SUPAS3_S3_TEST_ACCESS_KEY").unwrap(),
            secret_access_key: std::env::var("SUPAS3_S3_TEST_SECRET_KEY").unwrap(),
        },
        Some(region),
    );
    let key = format!("supas3-test-{}/", uuid::Uuid::new_v4());
    let state = Arc::new(RwLock::new(S3ClientManager::new()));
    put_object_with_profile(
        bucket.clone(),
        None,
        key.clone(),
        None,
        profile.clone(),
        &state,
    )
    .await
    .unwrap();
    let client = crate::s3::client::build_s3_client(&profile, None)
        .await
        .unwrap();
    let result = client.head_object().bucket(&bucket).key(&key).send().await;
    client
        .delete_object()
        .bucket(&bucket)
        .key(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(result.unwrap().content_length(), Some(0));
}

#[tokio::test]
async fn empty_folder_put_signs_a_fixed_content_length() {
    let (endpoint, server) = scripted_endpoint(vec![response(200, "", "")]).await;
    let profile = Profile::new(
        "Garage".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: "TEST".into(),
            secret_access_key: "test-secret".into(),
        },
        Some("garage".into()),
    );
    let state = Arc::new(RwLock::new(S3ClientManager::new()));
    put_object_with_profile(
        "bucket".into(),
        None,
        "folder/".into(),
        None,
        profile,
        &state,
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();
    let request = requests[0].to_lowercase();
    assert!(request.starts_with("put /bucket/folder/"));
    assert!(request.contains("content-length: 0\r\n"));
    assert!(request.contains("signedheaders=content-length;"));
    assert!(!request.contains("transfer-encoding: chunked"));
}

#[tokio::test]
async fn folder_copy_normalizes_missing_trailing_slash_on_destination() {
    let list_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>bucket</Name>
  <Prefix>src/</Prefix>
  <IsTruncated>false</IsTruncated>
  <Contents>
<Key>src/nested.txt</Key>
<ETag>"abc"</ETag>
<Size>5</Size>
  </Contents>
</ListBucketResult>"#;
    let copy_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CopyObjectResult><ETag>"abc"</ETag></CopyObjectResult>"#;
    let unsupported = response(501, "", "<Error><Code>NotImplemented</Code></Error>");
    let (endpoint, server) = scripted_endpoint(vec![
        // 1. list_recursive
        response(200, "Content-Type: application/xml\r\n", list_xml),
        // 2. head_object(source)
        response(200, "ETag: \"abc\"\r\nContent-Type: text/plain\r\n", ""),
        // 3. get_object_acl(source) -> NotImplemented (ignored)
        unsupported,
        // 4. before_write(HEAD dest) -> 404 (not found)
        response(404, "", ""),
        // 5. copy_object -> must target /bucket/dest/nested.txt, NOT /bucket/destnested.txt
        response(200, "Content-Type: application/xml\r\n", copy_xml),
        // 6. put_object_with_profile for folder marker /bucket/dest/
        response(200, "ETag: \"d41d8cd98f00b204e9800998ecf8427e\"\r\n", ""),
    ])
    .await;
    let profile = Profile::new(
        "Test".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: "TEST".into(),
            secret_access_key: "test-secret".into(),
        },
        Some("us-east-1".into()),
    );
    let state = Arc::new(RwLock::new(S3ClientManager::new()));
    super::copy_object_with_profile(
        "bucket".into(),
        None,
        "src/".into(),
        "bucket".into(),
        None,
        "dest".into(),
        profile,
        &state,
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();
    assert!(
        requests
            .iter()
            .any(|req| req.starts_with("PUT /bucket/dest/nested.txt")),
        "expected child copy under dest/, got: {requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|req| req.starts_with("PUT /bucket/destnested.txt")),
        "child must not escape dest/ when destination_key lacks trailing slash"
    );
}
