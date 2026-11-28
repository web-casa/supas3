use super::delete_objects_with_profile;
use crate::commands::test_s3::{response, scripted_endpoint};
use crate::credentials::{CredentialType, Profile};
use crate::s3::{FolderContent, S3ClientManager};
use std::sync::Arc;
use tokio::sync::RwLock;

#[tokio::test]
async fn partial_delete_reports_the_failed_key_and_invalidates_cached_results() {
    let (endpoint, server) = scripted_endpoint(vec![response(200, "", "<DeleteResult><Deleted><Key>deleted.txt</Key></Deleted><Error><Key>denied.txt</Key><Code>AccessDenied</Code><Message>Denied</Message></Error></DeleteResult>")]).await;
    let profile = Profile::new(
        "test".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: "TEST".into(),
            secret_access_key: "test-secret".into(),
        },
        Some("us-east-1".into()),
    );
    let manager = S3ClientManager::new();
    manager.set_sorted_folder_content(
        &profile.id,
        "bucket",
        "",
        "name",
        "asc",
        FolderContent::default(),
    );
    let state = Arc::new(RwLock::new(manager));
    let error = delete_objects_with_profile(
        "bucket".into(),
        None,
        vec!["deleted.txt".into(), "denied.txt".into()],
        profile.clone(),
        &state,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("denied.txt (AccessDenied"));
    assert!(state
        .read()
        .await
        .get_sorted_folder_content(&profile.id, "bucket", "", "name", "asc")
        .is_none());
    assert_eq!(server.await.unwrap().len(), 1);
}
