use super::copy_object_from_head;
use crate::commands::test_s3::{response, scripted_client};
use aws_sdk_s3::operation::head_object::HeadObjectOutput;

const LARGE_SIZE: u64 = 5 * 1024 * 1024 * 1024 + 1;

#[tokio::test]
async fn ordinary_copy_preserves_acl_and_refuses_destination_replacement() {
    let (client, server) = scripted_client(vec![response(
        200,
        "",
        "<CopyObjectResult><ETag>&quot;copy&quot;</ETag></CopyObjectResult>",
    )])
    .await;
    let acl = super::CopyAclHeaders {
        read: vec!["uri=\"http://acs.amazonaws.com/groups/global/AllUsers\"".into()],
        ..Default::default()
    };
    copy_object_from_head(
        (&client, "source", "file"),
        (&client, "dest", "file"),
        &head(10),
        Some(&acl),
        None,
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();
    assert!(requests[0].contains("if-none-match: *"));
    assert!(requests[0]
        .contains("x-amz-grant-read: uri=\"http://acs.amazonaws.com/groups/global/AllUsers\""));
}

fn head(size: u64) -> HeadObjectOutput {
    HeadObjectOutput::builder()
        .content_length(size as i64)
        .e_tag("\"source\"")
        .version_id("v1")
        .content_type("text/plain")
        .cache_control("max-age=60")
        .metadata("owner", "supas3")
        .build()
}

fn start_responses() -> Vec<String> {
    vec![
        response(200, "", "<Tagging><TagSet><Tag><Key>team</Key><Value>docs</Value></Tag></TagSet></Tagging>"),
        response(200, "", "<InitiateMultipartUploadResult><UploadId>upload</UploadId></InitiateMultipartUploadResult>"),
    ]
}

#[tokio::test]
async fn large_copy_uses_contiguous_parts_and_preserves_metadata() {
    let plan = crate::s3::plan_multipart_upload(LARGE_SIZE).unwrap();
    let mut responses = start_responses();
    responses.extend(plan.parts.iter().map(|_| {
        response(
            200,
            "",
            "<CopyPartResult><ETag>&quot;part&quot;</ETag></CopyPartResult>",
        )
    }));
    responses.push(response(200, "", "<CompleteMultipartUploadResult><ETag>&quot;complete&quot;</ETag></CompleteMultipartUploadResult>"));
    let (client, server) = scripted_client(responses).await;
    copy_object_from_head(
        (&client, "source", "original.txt"),
        (&client, "destination", "renamed.txt"),
        &head(LARGE_SIZE),
        None,
        None,
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with("GET /source/original.txt?tagging"));
    assert!(requests[0].contains("versionId=v1"));
    assert!(requests[1].starts_with("POST /destination/renamed.txt?uploads"));
    for header in [
        "content-type: text/plain",
        "cache-control: max-age=60",
        "x-amz-meta-owner: supas3",
        "x-amz-tagging: team=docs",
    ] {
        assert!(requests[1].contains(header));
    }
    for (request, part) in requests[2..requests.len() - 1].iter().zip(plan.parts) {
        assert!(request.starts_with("PUT /destination/renamed.txt?"));
        assert!(request.contains("x-amz-copy-source: source/original.txt?versionId=v1"));
        assert!(request.contains("x-amz-copy-source-if-match: \"source\""));
        assert!(request.contains(&format!(
            "x-amz-copy-source-range: bytes={}-{}",
            part.offset,
            part.offset + part.length - 1
        )));
    }
    assert!(requests
        .last()
        .unwrap()
        .starts_with("POST /destination/renamed.txt?uploadId=upload"));
}

#[tokio::test]
async fn failed_large_copy_aborts_without_completing_or_deleting_the_source() {
    let mut responses = start_responses();
    responses.push(response(
        412,
        "",
        "<Error><Code>PreconditionFailed</Code></Error>",
    ));
    responses.push(response(204, "", ""));
    let (client, server) = scripted_client(responses).await;
    assert!(copy_object_from_head(
        (&client, "source", "original.txt"),
        (&client, "destination", "renamed.txt"),
        &head(LARGE_SIZE),
        None,
        None,
    )
    .await
    .is_err(),);
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].starts_with("DELETE /destination/renamed.txt?"));
    assert!(requests[3].contains("uploadId=upload"));
}

#[tokio::test]
async fn objects_at_the_single_copy_limit_keep_using_copy_object() {
    let (client, server) = scripted_client(vec![response(
        200,
        "",
        "<CopyObjectResult><ETag>&quot;copy&quot;</ETag></CopyObjectResult>",
    )])
    .await;
    copy_object_from_head(
        (&client, "source", "original.txt"),
        (&client, "destination", "renamed.txt"),
        &head(LARGE_SIZE - 1),
        None,
        None,
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("PUT /destination/renamed.txt"));
    assert!(requests[0].contains("x-amz-copy-source: source/original.txt?versionId=v1"));
}
