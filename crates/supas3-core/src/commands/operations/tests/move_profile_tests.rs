use super::*;
use crate::credentials::{CredentialType, Profile, ProfileManager};
use crate::s3::S3ClientManager;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::RwLock;

#[tokio::test]
async fn changed_move_source_is_never_deleted_unconditionally() {
    let (client, server) =
        crate::commands::test_s3::scripted_client(vec![crate::commands::test_s3::response(
            412,
            "",
            "<Error><Code>PreconditionFailed</Code></Error>",
        )])
        .await;
    let error = delete_copied_source(&client, "bucket", "source", "\"copied\"")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("destination copy remains"));
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("if-match: \"copied\""));
}

#[tokio::test]
async fn move_keeps_its_profile_when_selection_changes_after_copy() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let directory = std::env::temp_dir().join(format!("supas3-move-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let mut profiles = ProfileManager::new(directory.clone(), true).unwrap();
    let profile = profiles
        .add_profile(Profile::new(
            "A".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: endpoint,
                access_key_id: "TEST-A".into(),
                secret_access_key: "test-secret".into(),
            },
            Some("us-east-1".into()),
        ))
        .await
        .unwrap();
    let other = profiles
        .add_profile(Profile::new(
            "B".into(),
            CredentialType::Environment,
            Some("us-east-1".into()),
        ))
        .await
        .unwrap();
    profiles.set_active_profile(&profile.id).await.unwrap();
    let captured = profiles.get_active_profile().await.unwrap().unwrap();
    let profiles = Arc::new(RwLock::new(profiles));
    let server_profiles = profiles.clone();
    let other_id = other.id.clone();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        // A generic custom endpoint cannot be trusted to enforce the copy
        // and delete conditions, so the destination and the source are
        // each checked with a HEAD before the write.
        for _ in 0..6 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap();
            let (status, body) = if request.starts_with("PUT ") {
                server_profiles
                    .write()
                    .await
                    .set_active_profile(&other_id)
                    .await
                    .unwrap();
                ("200 OK", "<CopyObjectResult><ETag>&quot;test&quot;</ETag><LastModified>2026-01-01T00:00:00Z</LastModified></CopyObjectResult>")
            } else if request.starts_with("GET ") {
                (
                    "200 OK",
                    "<AccessControlPolicy><AccessControlList/></AccessControlPolicy>",
                )
            } else if request.starts_with("HEAD /bucket/dest.txt") {
                ("404 Not Found", "")
            } else {
                ("200 OK", "")
            };
            requests.push(request);
            let response = format!(
                "HTTP/1.1 {status}\r\nETag: \"test\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        move_object_with_profile(
            "bucket".into(),
            Some("us-east-1".into()),
            "source.txt".into(),
            "bucket".into(),
            Some("us-east-1".into()),
            "dest.txt".into(),
            captured,
            &s3,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with("HEAD /bucket/source.txt"));
    assert!(requests[2].starts_with("HEAD /bucket/dest.txt"));
    assert!(requests[3].starts_with("PUT /bucket/dest.txt"));
    assert!(requests[4].starts_with("HEAD /bucket/source.txt"));
    assert!(requests[5].starts_with("DELETE /bucket/source.txt"));
    assert!(requests[5].contains("if-match: \"test\""));
    assert!(requests
        .iter()
        .all(|request| request.contains("Credential=TEST-A/")));
    assert_eq!(
        profiles
            .read()
            .await
            .get_active_profile()
            .await
            .unwrap()
            .unwrap()
            .id,
        other.id
    );
    std::fs::remove_dir_all(directory).unwrap();
}
