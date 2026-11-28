use super::save_object_text;
use crate::commands::test_s3::{response, scripted_client};

fn head(etag: &str) -> String {
    response(200, &format!("ETag: {etag}\r\nContent-Type: text/plain\r\nCache-Control: max-age=60\r\nx-amz-meta-owner: supas3\r\nx-amz-version-id: v1\r\n"), "")
}

fn acl() -> String {
    response(200, "", "<AccessControlPolicy><Owner><ID>owner</ID></Owner><AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>")
}

fn tags() -> String {
    response(200, "", "<Tagging><TagSet><Tag><Key>team name</Key><Value>web+docs</Value></Tag></TagSet></Tagging>")
}

#[tokio::test]
async fn save_preserves_attributes_and_returns_the_written_etag() {
    let (client, server) = scripted_client(vec![
        head("\"old\""),
        acl(),
        tags(),
        response(200, "ETag: \"new\"\r\n", ""),
    ])
    .await;
    assert_eq!(
        save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
            .await
            .unwrap()
            .as_deref(),
        Some("\"new\"")
    );
    let requests = server.await.unwrap();
    assert!(requests[1].contains("versionId=v1"));
    assert!(requests[2].contains("versionId=v1"));
    let put = requests[3].to_ascii_lowercase();
    assert!(put.starts_with("put /bucket/file.txt"));
    for header in [
        "if-match: \"old\"",
        "content-type: text/plain",
        "cache-control: max-age=60",
        "x-amz-meta-owner: supas3",
        "x-amz-grant-full-control: id=\"owner\"",
        "x-amz-tagging: team%20name=web%2bdocs",
    ] {
        assert!(put.contains(header), "Missing {header}: {put}");
    }
    assert!(put.contains("edited"));
}

#[tokio::test]
async fn disabled_acls_retry_without_grants_and_keep_the_write_condition() {
    let (client, server) = scripted_client(vec![
        head("\"old\""), acl(), tags(),
        response(400, "", "<Error><Code>AccessControlListNotSupported</Code><Message>ACLs are disabled</Message></Error>"),
        response(200, "ETag: \"new\"\r\n", ""),
    ]).await;
    assert_eq!(
        save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
            .await
            .unwrap()
            .as_deref(),
        Some("\"new\"")
    );
    let requests = server.await.unwrap();
    assert!(requests[3].contains("x-amz-grant-full-control:"));
    assert!(!requests[4].contains("x-amz-grant-"));
    assert!(requests[4].contains("if-match: \"old\""));
    assert!(requests[4].contains("x-amz-tagging: team%20name=web%2Bdocs"));
}

#[tokio::test]
async fn providers_without_acls_or_tags_can_still_save_conditionally() {
    let unsupported = response(501, "", "<Error><Code>NotImplemented</Code></Error>");
    let (client, server) = scripted_client(vec![
        head("\"old\""),
        unsupported.clone(),
        unsupported,
        response(200, "ETag: \"new\"\r\n", ""),
    ])
    .await;
    save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
        .await
        .unwrap();
    let requests = server.await.unwrap();
    assert!(!requests[3].contains("x-amz-grant-"));
    assert!(requests[3].contains("if-match: \"old\""));
}

#[tokio::test]
async fn changed_objects_are_rejected_before_writing() {
    let (client, server) = scripted_client(vec![head("\"changed\"")]).await;
    let error = save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed since it was opened"));
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_concurrent_write_is_reported_as_a_conflict() {
    let (client, server) = scripted_client(vec![
        head("\"old\""),
        acl(),
        tags(),
        response(412, "", "<Error><Code>PreconditionFailed</Code></Error>"),
    ])
    .await;
    let error = save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("changed since it was opened"));
    assert_eq!(server.await.unwrap().len(), 4);
}

#[tokio::test]
async fn unreadable_permissions_prevent_a_destructive_save() {
    let (client, server) = scripted_client(vec![
        head("\"old\""),
        response(403, "", "<Error><Code>AccessDenied</Code></Error>"),
    ])
    .await;
    let error = save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("permissions could not be preserved"));
    assert_eq!(server.await.unwrap().len(), 2);
}
