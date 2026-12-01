// SPDX-License-Identifier: AGPL-3.0-or-later

use super::xml::{inspect_raw_xml, inspect_response_headers, XmlConfigKind};
use super::*;
use crate::commands::test_s3::{header, response, scripted_endpoint};
use crate::credentials::WriteGuard;
use crate::s3::guard::WriteGuardInterceptor;
use aws_sdk_s3::Client;

fn test_client(endpoint: &str, guard: Option<WriteGuard>) -> Client {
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
    Client::from_conf(builder.build())
}

#[test]
fn templates_and_deny_unknown_fields_validate_strictly() {
    for tpl in cors_templates() {
        validate_and_parse_cors_json(tpl.json).expect(tpl.id);
    }
    for tpl in lifecycle_templates() {
        validate_and_parse_lifecycle_json(tpl.json).expect(tpl.id);
    }
    // Typo in field name must be rejected by #[serde(deny_unknown_fields)].
    let typo_cors =
        r#"{"rules":[{"allowed_origins":["*"],"allowed_methods":["GET"],"max_age_second":60}]}"#;
    assert!(validate_and_parse_cors_json(typo_cors).is_err());

    let typo_lc = r#"{"rules":[{"status":"Enabled","filter":{},"expirations":{"days":10}}]}"#;
    assert!(validate_and_parse_lifecycle_json(typo_lc).is_err());
}

#[tokio::test]
async fn cors_round_trip_unknown_xml_readonly_and_exact_404_distinction() {
    let valid_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CORSConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <CORSRule>
<ID>rule-1</ID>
<AllowedOrigin>https://app.example.com</AllowedOrigin>
<AllowedMethod>GET</AllowedMethod>
<AllowedMethod>HEAD</AllowedMethod>
<AllowedHeader>*</AllowedHeader>
<ExposeHeader>ETag</ExposeHeader>
<MaxAgeSeconds>3600</MaxAgeSeconds>
  </CORSRule>
</CORSConfiguration>"#;

    let unknown_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CORSConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <CORSRule>
<AllowedOrigin>https://app.example.com</AllowedOrigin>
<AllowedMethod>GET</AllowedMethod>
<VendorVaryOrigin>true</VendorVaryOrigin>
  </CORSRule>
</CORSConfiguration>"#;

    let no_such_cors = r#"<Error><Code>NoSuchCORSConfiguration</Code><Message>The CORS configuration does not exist</Message></Error>"#;
    let no_such_bucket = r#"<Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist</Message></Error>"#;

    let (endpoint, server) = scripted_endpoint(vec![
        // 1. Valid CORS read -> Editable
        response(200, "Content-Type: application/xml\r\n", valid_xml),
        // 2. Write with matching expected -> re-reads valid_xml, then PUT with Content-MD5
        response(200, "Content-Type: application/xml\r\n", valid_xml),
        response(200, "", ""),
        // 3. Unknown XML field -> GET returns ReadOnly
        response(200, "Content-Type: application/xml\r\n", unknown_xml),
        // 4. Subsequent PUT and DELETE against live unknown XML MUST be refused by backend!
        response(200, "Content-Type: application/xml\r\n", unknown_xml),
        response(200, "Content-Type: application/xml\r\n", unknown_xml),
        // 5. NoSuchCORSConfiguration -> Empty; NoSuchBucket 404 -> Err!
        response(404, "Content-Type: application/xml\r\n", no_such_cors),
        response(404, "Content-Type: application/xml\r\n", no_such_bucket),
    ])
    .await;

    let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

    let read = read_bucket_cors_with_client(&client, "b").await.unwrap();
    let BucketConfigRead::Editable { config, json } = read else {
        panic!("expected Editable, got {read:?}");
    };
    assert_eq!(config.rules.len(), 1);
    assert_eq!(config.rules[0].id.as_deref(), Some("rule-1"));

    write_bucket_cors_with_client(
        &client,
        "b",
        Some(&json),
        &ExpectedBucketConfig::Present(json.clone()),
    )
    .await
    .unwrap();

    let ro = read_bucket_cors_with_client(&client, "b").await.unwrap();
    assert!(
        matches!(ro, BucketConfigRead::ReadOnly { ref reason, .. } if reason.contains("VendorVaryOrigin")),
        "expected ReadOnly mentioning VendorVaryOrigin, got {ro:?}"
    );

    // Backend refuses BOTH overwrite and delete when live XML is ReadOnly.
    let put_err = write_bucket_cors_with_client(
        &client,
        "b",
        Some(&json),
        &ExpectedBucketConfig::Present(json.clone()),
    )
    .await
    .unwrap_err();
    assert!(put_err.to_string().contains("read-only"), "{put_err}");

    let del_err =
        write_bucket_cors_with_client(&client, "b", None, &ExpectedBucketConfig::Present(json))
            .await
            .unwrap_err();
    assert!(del_err.to_string().contains("read-only"), "{del_err}");

    let empty = read_bucket_cors_with_client(&client, "b").await.unwrap();
    assert_eq!(empty, BucketConfigRead::Empty);

    let missing_bucket = read_bucket_cors_with_client(&client, "b").await;
    assert!(
        missing_bucket.is_err(),
        "NoSuchBucket 404 must NOT be classified as Empty"
    );

    let reqs = server.await.unwrap();
    assert_eq!(reqs.len(), 8);
    assert!(reqs[2].starts_with("PUT "));
    assert!(header(&reqs[2], "content-md5").is_some());
}

#[tokio::test]
async fn lifecycle_preserves_min_object_size_header_and_downgrades_unknown_enum_or_xml() {
    let full_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Rule>
<ID>r-modern</ID>
<Status>Enabled</Status>
<Filter>
  <And>
    <Prefix>logs/</Prefix>
    <Tag><Key>env</Key><Value>prod</Value></Tag>
    <ObjectSizeGreaterThan>1024</ObjectSizeGreaterThan>
  </And>
</Filter>
<Transition>
  <Days>30</Days>
  <StorageClass>STANDARD_IA</StorageClass>
</Transition>
<NoncurrentVersionExpiration>
  <NoncurrentDays>90</NoncurrentDays>
  <NewerNoncurrentVersions>3</NewerNoncurrentVersions>
</NoncurrentVersionExpiration>
<AbortIncompleteMultipartUpload>
  <DaysAfterInitiation>7</DaysAfterInitiation>
</AbortIncompleteMultipartUpload>
  </Rule>
  <Rule>
<ID>r-legacy</ID>
<Prefix>old/</Prefix>
<Status>Disabled</Status>
<Expiration>
  <Date>2027-01-01T00:00:00Z</Date>
</Expiration>
  </Rule>
</LifecycleConfiguration>"#;

    let unknown_sc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Rule>
<ID>r-future</ID>
<Status>Enabled</Status>
<Filter/>
<Transition>
  <Days>30</Days>
  <StorageClass>QUANTUM_VAULT</StorageClass>
</Transition>
  </Rule>
</LifecycleConfiguration>"#;

    let unknown_attr_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Rule vendor="oss">
<ID>r-attr</ID>
<Status>Enabled</Status>
<Filter/>
<Expiration><Days>7</Days></Expiration>
  </Rule>
</LifecycleConfiguration>"#;

    let (endpoint, server) = scripted_endpoint(vec![
        // 1. Read with all_storage_classes_128K
        response(
            200,
            "Content-Type: application/xml\r\nx-amz-transition-default-minimum-object-size: all_storage_classes_128K\r\n",
            full_xml,
        ),
        // 2. Write updates to varies_by_storage_class -> re-read + PUT
        response(
            200,
            "Content-Type: application/xml\r\nx-amz-transition-default-minimum-object-size: all_storage_classes_128K\r\n",
            full_xml,
        ),
        response(200, "", ""),
        // 3. Unknown TransitionDefaultMinimumObjectSize header -> ReadOnly
        response(
            200,
            "Content-Type: application/xml\r\nx-amz-transition-default-minimum-object-size: future_mode_256K\r\n",
            full_xml,
        ),
        // 4. Unknown TransitionStorageClass enum -> ReadOnly
        response(200, "Content-Type: application/xml\r\n", unknown_sc_xml),
        // 5. Unknown XML attribute -> ReadOnly
        response(200, "Content-Type: application/xml\r\n", unknown_attr_xml),
        // 6. Delete with Expected::Absent when live is Present -> conflict rejected
        response(200, "Content-Type: application/xml\r\n", full_xml),
    ])
    .await;

    let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

    let read = read_bucket_lifecycle_with_client(&client, "b")
        .await
        .unwrap();
    let BucketConfigRead::Editable { mut config, json } = read else {
        panic!("expected Editable, got {read:?}");
    };
    assert_eq!(
        config.transition_default_minimum_object_size,
        Some(TransitionDefaultMinSizeDto::AllStorageClasses128K)
    );
    assert_eq!(config.rules.len(), 2);
    assert_eq!(config.rules[0].id.as_deref(), Some("r-modern"));
    assert_eq!(config.rules[1].prefix.as_deref(), Some("old/"));

    config.transition_default_minimum_object_size =
        Some(TransitionDefaultMinSizeDto::VariesByStorageClass);
    let updated_json = canonical_json(&config).unwrap();
    write_bucket_lifecycle_with_client(
        &client,
        "b",
        Some(&updated_json),
        &ExpectedBucketConfig::Present(json),
    )
    .await
    .unwrap();

    let ro_min_size = read_bucket_lifecycle_with_client(&client, "b")
        .await
        .unwrap();
    assert!(
        matches!(ro_min_size, BucketConfigRead::ReadOnly { ref reason, .. } if reason.contains("future_mode_256K")),
        "{ro_min_size:?}"
    );

    let ro_sc = read_bucket_lifecycle_with_client(&client, "b")
        .await
        .unwrap();
    assert!(
        matches!(ro_sc, BucketConfigRead::ReadOnly { ref reason, .. } if reason.contains("QUANTUM_VAULT")),
        "{ro_sc:?}"
    );

    let ro_attr = read_bucket_lifecycle_with_client(&client, "b")
        .await
        .unwrap();
    assert!(
        matches!(ro_attr, BucketConfigRead::ReadOnly { ref reason, .. } if reason.contains("@vendor")),
        "{ro_attr:?}"
    );

    let del_conflict =
        write_bucket_lifecycle_with_client(&client, "b", None, &ExpectedBucketConfig::Absent)
            .await
            .unwrap_err();
    assert!(del_conflict.to_string().contains("added"), "{del_conflict}");

    let reqs = server.await.unwrap();
    assert_eq!(reqs.len(), 7);
    assert_eq!(
        header(&reqs[2], "x-amz-transition-default-minimum-object-size"),
        Some("varies_by_storage_class")
    );
    assert!(header(&reqs[2], "content-md5").is_some());
}

#[test]
fn raw_xml_inspector_rejects_cdata_comments_uppercase_pi_duplicates_and_mixed_text() {
    // CDATA inside <Prefix> would be silently deserialized as "" by aws-smithy-xml.
    assert!(inspect_raw_xml(
        "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><Prefix><![CDATA[logs/]]></Prefix></Filter><Expiration><Days>30</Days></Expiration></Rule></LifecycleConfiguration>",
        XmlConfigKind::Lifecycle,
    )
    .is_err());

    // Comment inside <Prefix> would truncate text after comment in aws-smithy-xml.
    assert!(inspect_raw_xml(
        "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><Prefix>logs/<!-- note -->tmp/</Prefix></Filter><Expiration><Days>30</Days></Expiration></Rule></LifecycleConfiguration>",
        XmlConfigKind::Lifecycle,
    )
    .is_err());

    // Uppercase <?XML ...?> or mid-document <?xml ...?> must be rejected.
    assert!(inspect_raw_xml(
        "<?XML version=\"1.0\"?><CORSConfiguration><CORSRule><AllowedOrigin>*</AllowedOrigin><AllowedMethod>GET</AllowedMethod></CORSRule></CORSConfiguration>",
        XmlConfigKind::Cors,
    )
    .is_err());
    assert!(inspect_raw_xml(
        "<CORSConfiguration><?xml version=\"1.0\"?><CORSRule><AllowedOrigin>*</AllowedOrigin><AllowedMethod>GET</AllowedMethod></CORSRule></CORSConfiguration>",
        XmlConfigKind::Cors,
    )
    .is_err());

    // Valid lowercase prologue <?xml ...?> is accepted.
    assert!(inspect_raw_xml(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CORSConfiguration><CORSRule><AllowedOrigin>*</AllowedOrigin><AllowedMethod>GET</AllowedMethod></CORSRule></CORSConfiguration>",
        XmlConfigKind::Cors,
    )
    .is_ok());

    // Duplicate singleton <Expiration> or <Filter><Tag> must be rejected (last-write-wins loss).
    assert!(inspect_raw_xml(
        "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><Prefix>a/</Prefix></Filter><Expiration><Days>7</Days></Expiration><Expiration><Days>30</Days></Expiration></Rule></LifecycleConfiguration>",
        XmlConfigKind::Lifecycle,
    )
    .is_err());
    assert!(inspect_raw_xml(
        "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><Tag><Key>a</Key><Value>1</Value></Tag><Tag><Key>b</Key><Value>2</Value></Tag></Filter><Expiration><Days>7</Days></Expiration></Rule></LifecycleConfiguration>",
        XmlConfigKind::Lifecycle,
    )
    .is_err());

    // Multiple <And><Tag> siblings ARE repeatable and accepted.
    assert!(inspect_raw_xml(
        "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><And><Tag><Key>a</Key><Value>1</Value></Tag><Tag><Key>b</Key><Value>2</Value></Tag></And></Filter><Expiration><Days>7</Days></Expiration></Rule></LifecycleConfiguration>",
        XmlConfigKind::Lifecycle,
    )
    .is_ok());

    // Non-whitespace text inside container element must be rejected.
    assert!(inspect_raw_xml(
        "<CORSConfiguration>stray<CORSRule><AllowedOrigin>*</AllowedOrigin><AllowedMethod>GET</AllowedMethod></CORSRule></CORSConfiguration>",
        XmlConfigKind::Cors,
    )
    .is_err());

    // Non-UTF-8 x-amz-* response header must be rejected; x-amz-request-charged is allowed.
    assert!(
        inspect_response_headers(&[("x-amz-request-id".into(), None)], XmlConfigKind::Cors,)
            .is_err()
    );
    assert!(inspect_response_headers(
        &[("x-amz-request-charged".into(), Some("requester".into()))],
        XmlConfigKind::Encryption,
    )
    .is_ok());
}

#[tokio::test]
async fn keyed_write_locks_evict_idle_entries_on_drop() {
    let locks: KeyedWriteLocks<(String, String)> = KeyedWriteLocks::new();
    {
        let _g = locks.lock(("p1".into(), "b1".into())).await;
        assert_eq!(locks.map.lock().unwrap().len(), 1);
    }
    assert!(
        locks.map.lock().unwrap().is_empty(),
        "idle keyed mutex entry must be evicted when the last guard drops"
    );
}

#[tokio::test]
async fn bucket_encryption_normalizes_missing_validates_aes256_and_degrades_blocked_types() {
    // Validation rules
    assert!(validate_bucket_encryption_dto(&BucketEncryptionDto {
        algorithm: BucketEncryptionAlgorithm::Aes256,
        kms_master_key_id: Some("alias/my-key".into()),
        bucket_key_enabled: None,
    })
    .is_err());
    assert!(validate_bucket_encryption_dto(&BucketEncryptionDto {
        algorithm: BucketEncryptionAlgorithm::Aes256,
        kms_master_key_id: None,
        bucket_key_enabled: Some(true),
    })
    .is_err());
    let valid_kms = validate_bucket_encryption_dto(&BucketEncryptionDto {
        algorithm: BucketEncryptionAlgorithm::AwsKms,
        kms_master_key_id: Some("  alias/prod  ".into()),
        bucket_key_enabled: Some(true),
    })
    .unwrap();
    assert_eq!(valid_kms.kms_master_key_id.as_deref(), Some("alias/prod"));

    let err_404 = "<Error><Code>ServerSideEncryptionConfigurationNotFoundError</Code></Error>";
    let err_400 = "<Error><Code>NoSuchServerSideEncryptionRule</Code></Error>";
    let empty_200 = "<ServerSideEncryptionConfiguration/>";
    let valid_kms_xml = r#"<ServerSideEncryptionConfiguration>
  <Rule>
    <ApplyServerSideEncryptionByDefault>
      <SSEAlgorithm>aws:kms</SSEAlgorithm>
      <KMSMasterKeyID>alias/prod</KMSMasterKeyID>
    </ApplyServerSideEncryptionByDefault>
    <BucketKeyEnabled>true</BucketKeyEnabled>
  </Rule>
</ServerSideEncryptionConfiguration>"#;
    let blocked_types_xml = r#"<ServerSideEncryptionConfiguration>
  <Rule>
    <ApplyServerSideEncryptionByDefault>
      <SSEAlgorithm>AES256</SSEAlgorithm>
    </ApplyServerSideEncryptionByDefault>
    <BlockedEncryptionTypes>
      <EncryptionType>SSE-C</EncryptionType>
    </BlockedEncryptionTypes>
  </Rule>
</ServerSideEncryptionConfiguration>"#;
    let unknown_alg_xml = r#"<ServerSideEncryptionConfiguration>
  <Rule>
    <ApplyServerSideEncryptionByDefault>
      <SSEAlgorithm>aws:fsx</SSEAlgorithm>
    </ApplyServerSideEncryptionByDefault>
  </Rule>
</ServerSideEncryptionConfiguration>"#;

    let (endpoint, server) = scripted_endpoint(vec![
        // 1-3: 404, 400, and 200 empty all normalize to Empty
        response(404, "Content-Type: application/xml\r\n", err_404),
        response(400, "Content-Type: application/xml\r\n", err_400),
        response(200, "Content-Type: application/xml\r\n", empty_200),
        // 4: Valid KMS read -> Editable
        response(200, "Content-Type: application/xml\r\n", valid_kms_xml),
        // 5: PUT encryption (re-read + PUT with Content-MD5)
        response(200, "Content-Type: application/xml\r\n", valid_kms_xml),
        response(200, "", ""),
        // 6: DELETE encryption (re-read + DELETE)
        response(200, "Content-Type: application/xml\r\n", valid_kms_xml),
        response(204, "", ""),
        // 7: BlockedEncryptionTypes -> ReadOnly & refuses overwrite
        response(200, "Content-Type: application/xml\r\n", blocked_types_xml),
        response(200, "Content-Type: application/xml\r\n", blocked_types_xml),
        // 8: Unknown SSE algorithm -> ReadOnly
        response(200, "Content-Type: application/xml\r\n", unknown_alg_xml),
    ])
    .await;

    let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

    for _ in 0..3 {
        assert_eq!(
            read_bucket_encryption_with_client(&client, "b")
                .await
                .unwrap(),
            BucketConfigRead::Empty
        );
    }

    let BucketConfigRead::Editable { config, json } =
        read_bucket_encryption_with_client(&client, "b")
            .await
            .unwrap()
    else {
        panic!("expected Editable KMS config");
    };
    assert_eq!(config.algorithm, BucketEncryptionAlgorithm::AwsKms);
    assert_eq!(config.kms_master_key_id.as_deref(), Some("alias/prod"));
    assert_eq!(config.bucket_key_enabled, Some(true));

    write_bucket_encryption_with_client(
        &client,
        "b",
        Some(&BucketEncryptionDto {
            algorithm: BucketEncryptionAlgorithm::Aes256,
            kms_master_key_id: None,
            bucket_key_enabled: None,
        }),
        &ExpectedBucketConfig::Present(json.clone()),
    )
    .await
    .unwrap();

    write_bucket_encryption_with_client(
        &client,
        "b",
        None,
        &ExpectedBucketConfig::Present(json.clone()),
    )
    .await
    .unwrap();

    assert!(matches!(
        read_bucket_encryption_with_client(&client, "b")
            .await
            .unwrap(),
        BucketConfigRead::ReadOnly { .. }
    ));
    assert!(write_bucket_encryption_with_client(
        &client,
        "b",
        None,
        &ExpectedBucketConfig::Present(json),
    )
    .await
    .is_err());

    assert!(matches!(
        read_bucket_encryption_with_client(&client, "b")
            .await
            .unwrap(),
        BucketConfigRead::ReadOnly { .. }
    ));

    let reqs = server.await.unwrap();
    let put_req = reqs
        .iter()
        .find(|r| r.starts_with("PUT /b/?encryption"))
        .expect("PUT ?encryption sent");
    assert!(
        header(put_req, "content-md5").is_some(),
        "custom endpoint PUT ?encryption must carry Content-MD5"
    );
    assert!(reqs.iter().any(|r| r.starts_with("DELETE /b/?encryption")));
}

#[tokio::test]
async fn public_access_block_enforces_relaxation_confirmation_for_unchecking_or_deleting() {
    let missing_xml = "<Error><Code>NoSuchPublicAccessBlockConfiguration</Code></Error>";
    let partial_xml = r#"<PublicAccessBlockConfiguration>
  <BlockPublicAcls>true</BlockPublicAcls>
  <IgnorePublicAcls>true</IgnorePublicAcls>
  <BlockPublicPolicy>false</BlockPublicPolicy>
  <RestrictPublicBuckets>false</RestrictPublicBuckets>
</PublicAccessBlockConfiguration>"#;

    let (endpoint, server) = scripted_endpoint(vec![
        // 1: Missing -> Empty
        response(404, "Content-Type: application/xml\r\n", missing_xml),
        // 2: Read partial -> Editable
        response(200, "Content-Type: application/xml\r\n", partial_xml),
        // 3: Tightening (false -> true) succeeds WITHOUT confirm_relaxation
        response(200, "Content-Type: application/xml\r\n", partial_xml),
        response(200, "", ""),
        // 4: Relaxing (true -> false) WITHOUT confirm_relaxation is refused
        response(200, "Content-Type: application/xml\r\n", partial_xml),
        // 5: Deleting WITHOUT confirm_relaxation is refused
        response(200, "Content-Type: application/xml\r\n", partial_xml),
        // 6: Deleting WITH confirm_relaxation succeeds
        response(200, "Content-Type: application/xml\r\n", partial_xml),
        response(204, "", ""),
    ])
    .await;

    let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

    assert_eq!(
        read_public_access_block_with_client(&client, "b")
            .await
            .unwrap(),
        BucketConfigRead::Empty
    );

    let BucketConfigRead::Editable { config, json } =
        read_public_access_block_with_client(&client, "b")
            .await
            .unwrap()
    else {
        panic!("expected Editable PAB");
    };
    assert!(config.block_public_acls && !config.block_public_policy);
    let expected = ExpectedBucketConfig::Present(json);

    // Tightening needs no relaxation confirmation
    write_public_access_block_with_client(
        &client,
        "b",
        Some(&PublicAccessBlockDto::block_all()),
        &expected,
        false,
    )
    .await
    .unwrap();

    // Turning true -> false without confirm_relaxation fails closed
    let relaxed = PublicAccessBlockDto {
        block_public_acls: false,
        ..config
    };
    assert!(
        write_public_access_block_with_client(&client, "b", Some(&relaxed), &expected, false)
            .await
            .is_err()
    );

    // Deleting without confirm_relaxation fails closed
    assert!(
        write_public_access_block_with_client(&client, "b", None, &expected, false)
            .await
            .is_err()
    );

    // Deleting with confirm_relaxation succeeds
    write_public_access_block_with_client(&client, "b", None, &expected, true)
        .await
        .unwrap();

    let reqs = server.await.unwrap();
    let put_req = reqs
        .iter()
        .find(|r| r.starts_with("PUT /b/?publicAccessBlock"))
        .expect("PUT ?publicAccessBlock sent");
    assert!(header(put_req, "content-md5").is_some());
}

#[tokio::test]
async fn bucket_object_lock_enforces_irreversible_and_relaxation_confirmations_and_readonly_event_hold(
) {
    // Mutual exclusion of days and years
    assert!(DefaultRetentionDto {
        mode: ObjectRetentionMode::Governance,
        days: Some(30),
        years: Some(1),
    }
    .validate()
    .is_err());
    assert!(DefaultRetentionDto {
        mode: ObjectRetentionMode::Governance,
        days: Some(0),
        years: None,
    }
    .validate()
    .is_err());

    let not_found = "<Error><Code>ObjectLockConfigurationNotFoundError</Code></Error>";
    let gov_30d_xml = r#"<ObjectLockConfiguration>
  <ObjectLockEnabled>Enabled</ObjectLockEnabled>
  <Rule>
    <DefaultRetention>
      <Mode>GOVERNANCE</Mode>
      <Days>30</Days>
    </DefaultRetention>
  </Rule>
</ObjectLockConfiguration>"#;
    let event_hold_xml = r#"<ObjectLockConfiguration>
  <ObjectLockEnabled>Enabled</ObjectLockEnabled>
  <Rule>
    <DefaultRetention>
      <Mode>GOVERNANCE</Mode>
      <Days>30</Days>
      <DefaultEventHold><Days>10</Days></DefaultEventHold>
    </DefaultRetention>
  </Rule>
</ObjectLockConfiguration>"#;

    let (endpoint, server) = scripted_endpoint(vec![
        // 1: Enable from Empty WITHOUT confirm_irreversible -> refused
        response(404, "Content-Type: application/xml\r\n", not_found),
        // 2: Enable from Empty WITH confirm_irreversible -> PUT
        response(404, "Content-Type: application/xml\r\n", not_found),
        response(200, "", ""),
        // 3: Read gov_30d -> Editable
        response(200, "Content-Type: application/xml\r\n", gov_30d_xml),
        // 4: Shorten 30d -> 7d WITHOUT confirm_relaxation -> refused
        response(200, "Content-Type: application/xml\r\n", gov_30d_xml),
        // 5: Remove default retention WITHOUT confirm_relaxation -> refused
        response(200, "Content-Type: application/xml\r\n", gov_30d_xml),
        // 6: Remove default retention WITH confirm_relaxation -> PUT
        response(200, "Content-Type: application/xml\r\n", gov_30d_xml),
        response(200, "", ""),
        // 7: Upgrade to COMPLIANCE WITHOUT confirm_irreversible -> refused
        response(200, "Content-Type: application/xml\r\n", gov_30d_xml),
        // 8: DefaultEventHold -> ReadOnly
        response(200, "Content-Type: application/xml\r\n", event_hold_xml),
    ])
    .await;

    let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

    let enable_cfg = BucketObjectLockConfigDto {
        enabled: true,
        default_retention: None,
    };
    assert!(write_object_lock_configuration_with_client(
        &client,
        "b",
        &enable_cfg,
        &ExpectedBucketConfig::Absent,
        false,
        false,
    )
    .await
    .is_err());
    write_object_lock_configuration_with_client(
        &client,
        "b",
        &enable_cfg,
        &ExpectedBucketConfig::Absent,
        true,
        false,
    )
    .await
    .unwrap();

    let BucketConfigRead::Editable { json, .. } =
        read_object_lock_configuration_with_client(&client, "b")
            .await
            .unwrap()
    else {
        panic!("expected Editable ObjectLockConfiguration");
    };
    let expected = ExpectedBucketConfig::Present(json);

    let shorter = BucketObjectLockConfigDto {
        enabled: true,
        default_retention: Some(DefaultRetentionDto {
            mode: ObjectRetentionMode::Governance,
            days: Some(7),
            years: None,
        }),
    };
    assert!(write_object_lock_configuration_with_client(
        &client, "b", &shorter, &expected, false, false
    )
    .await
    .is_err());
    assert!(write_object_lock_configuration_with_client(
        &client,
        "b",
        &enable_cfg,
        &expected,
        false,
        false,
    )
    .await
    .is_err());
    write_object_lock_configuration_with_client(&client, "b", &enable_cfg, &expected, false, true)
        .await
        .unwrap();

    let compliance_cfg = BucketObjectLockConfigDto {
        enabled: true,
        default_retention: Some(DefaultRetentionDto {
            mode: ObjectRetentionMode::Compliance,
            days: Some(60),
            years: None,
        }),
    };
    assert!(write_object_lock_configuration_with_client(
        &client,
        "b",
        &compliance_cfg,
        &expected,
        false,
        false,
    )
    .await
    .is_err());

    assert!(matches!(
        read_object_lock_configuration_with_client(&client, "b")
            .await
            .unwrap(),
        BucketConfigRead::ReadOnly { .. }
    ));

    let reqs = server.await.unwrap();
    let put_req = reqs
        .iter()
        .find(|r| r.starts_with("PUT /b/?object-lock"))
        .expect("PUT ?object-lock sent");
    assert!(header(put_req, "content-md5").is_some());
}

#[tokio::test]
async fn object_retention_and_legal_hold_pin_versions_separate_set_vs_clear_and_protect_compliance()
{
    use crate::commands::test_s3::head_response;

    let not_enabled_400 = "<Error><Code>InvalidRequest</Code><Message>Bucket is missing Object Lock Configuration</Message></Error>";
    let no_obj_lock_404 = "<Error><Code>NoSuchObjectLockConfiguration</Code><Message>The specified object does not have a ObjectLock configuration</Message></Error>";
    let gov_xml = "<Retention><Mode>GOVERNANCE</Mode><RetainUntilDate>2099-01-10T00:00:00Z</RetainUntilDate></Retention>";
    let comp_xml = "<Retention><Mode>COMPLIANCE</Mode><RetainUntilDate>2099-01-10T00:00:00Z</RetainUntilDate></Retention>";
    let event_hold_obj_xml = "<Retention><Mode>GOVERNANCE</Mode><RetainUntilDate>2099-01-10T00:00:00Z</RetainUntilDate><EventHold>ON</EventHold></Retention>";
    let lh_on_xml = "<LegalHold><Status>ON</Status></LegalHold>";

    let (endpoint, server) = scripted_endpoint(vec![
        // 1: HeadObject fallback pins version_id + verifies ETag
        head_response(200, 10, "ETag: \"etag-1\"\r\nx-amz-version-id: ver-1\r\n"),
        // 2: 400 InvalidRequest -> NotEnabled
        response(400, "Content-Type: application/xml\r\n", not_enabled_400),
        // 3: 404 NoSuchObjectLockConfiguration -> Empty { version_id }
        response(404, "Content-Type: application/xml\r\n", no_obj_lock_404),
        // 4: Read gov_xml -> Editable
        response(200, "Content-Type: application/xml\r\n", gov_xml),
        // 5: Shorten active GOVERNANCE without bypass -> refused
        response(200, "Content-Type: application/xml\r\n", gov_xml),
        // 6: Clear active GOVERNANCE without bypass -> refused
        response(200, "Content-Type: application/xml\r\n", gov_xml),
        // 7: Clear active GOVERNANCE WITH bypass -> sends empty <Retention/> + bypass header + Content-MD5
        response(200, "Content-Type: application/xml\r\n", gov_xml),
        response(200, "", ""),
        // 8: Read comp_xml -> Editable
        response(200, "Content-Type: application/xml\r\n", comp_xml),
        // 9: Downgrade COMPLIANCE -> GOVERNANCE refused
        response(200, "Content-Type: application/xml\r\n", comp_xml),
        // 10: Clear active COMPLIANCE refused even with bypass
        response(200, "Content-Type: application/xml\r\n", comp_xml),
        // 11: EventHold XML -> ReadOnly
        response(200, "Content-Type: application/xml\r\n", event_hold_obj_xml),
        // 12: Legal Hold read ON + put OFF
        response(200, "Content-Type: application/xml\r\n", lh_on_xml),
        response(200, "Content-Type: application/xml\r\n", lh_on_xml),
        response(200, "", ""),
    ])
    .await;

    let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

    // Explicit version_id avoids any HeadObject RTT.
    let explicit = resolve_pinned_object_version(&client, "b", "doc.pdf", Some("v-explicit"), None)
        .await
        .unwrap()
        .ok()
        .unwrap();
    assert_eq!(explicit, "v-explicit");

    // Fallback HeadObject pins ver-1 and checks ETag.
    let pinned = resolve_pinned_object_version(&client, "b", "doc.pdf", None, Some("\"etag-1\""))
        .await
        .unwrap()
        .ok()
        .unwrap();
    assert_eq!(pinned, "ver-1");

    assert_eq!(
        read_object_retention_with_client(&client, "b", "doc.pdf", "ver-1")
            .await
            .unwrap(),
        ObjectLockRead::NotEnabled
    );
    assert_eq!(
        read_object_retention_with_client(&client, "b", "doc.pdf", "ver-1")
            .await
            .unwrap(),
        ObjectLockRead::Empty {
            version_id: "ver-1".into()
        }
    );

    let ObjectLockRead::Editable { json: gov_json, .. } =
        read_object_retention_with_client(&client, "b", "doc.pdf", "ver-1")
            .await
            .unwrap()
    else {
        panic!("expected Editable GOVERNANCE retention");
    };
    let expected_gov = ExpectedBucketConfig::Present(gov_json);

    // Past retain_until_date fails before network round-trip.
    assert!(write_object_retention_with_client(
        &client,
        "b",
        "doc.pdf",
        "ver-1",
        &ObjectRetentionUpdate::Set {
            mode: ObjectRetentionMode::Governance,
            retain_until_date: "2020-01-01T00:00:00Z".into(),
        },
        &expected_gov,
        false,
        false,
    )
    .await
    .is_err());

    // Shortening active GOVERNANCE without bypass fails closed.
    assert!(write_object_retention_with_client(
        &client,
        "b",
        "doc.pdf",
        "ver-1",
        &ObjectRetentionUpdate::Set {
            mode: ObjectRetentionMode::Governance,
            retain_until_date: "2099-01-02T00:00:00Z".into(),
        },
        &expected_gov,
        false,
        false,
    )
    .await
    .is_err());

    // Clearing active GOVERNANCE without bypass fails closed; with bypass succeeds!
    assert!(write_object_retention_with_client(
        &client,
        "b",
        "doc.pdf",
        "ver-1",
        &ObjectRetentionUpdate::Clear,
        &expected_gov,
        false,
        false,
    )
    .await
    .is_err());
    write_object_retention_with_client(
        &client,
        "b",
        "doc.pdf",
        "ver-1",
        &ObjectRetentionUpdate::Clear,
        &expected_gov,
        false,
        true,
    )
    .await
    .unwrap();

    // Active COMPLIANCE cannot be downgraded or cleared even with bypass.
    let ObjectLockRead::Editable {
        json: comp_json, ..
    } = read_object_retention_with_client(&client, "b", "doc.pdf", "ver-1")
        .await
        .unwrap()
    else {
        panic!("expected Editable COMPLIANCE retention");
    };
    let expected_comp = ExpectedBucketConfig::Present(comp_json);
    assert!(write_object_retention_with_client(
        &client,
        "b",
        "doc.pdf",
        "ver-1",
        &ObjectRetentionUpdate::Set {
            mode: ObjectRetentionMode::Governance,
            retain_until_date: "2099-02-01T00:00:00Z".into(),
        },
        &expected_comp,
        true,
        true,
    )
    .await
    .is_err());
    assert!(write_object_retention_with_client(
        &client,
        "b",
        "doc.pdf",
        "ver-1",
        &ObjectRetentionUpdate::Clear,
        &expected_comp,
        true,
        true,
    )
    .await
    .is_err());

    // EventHold degrades to ReadOnly.
    assert!(matches!(
        read_object_retention_with_client(&client, "b", "doc.pdf", "ver-1")
            .await
            .unwrap(),
        ObjectLockRead::ReadOnly { .. }
    ));

    // Legal Hold read + independent toggle OFF.
    let ObjectLockRead::Editable {
        state: lh_state,
        json: lh_json,
        ..
    } = read_object_legal_hold_with_client(&client, "b", "doc.pdf", "ver-1")
        .await
        .unwrap()
    else {
        panic!("expected Editable Legal Hold");
    };
    assert!(lh_state.enabled);
    write_object_legal_hold_with_client(
        &client,
        "b",
        "doc.pdf",
        "ver-1",
        false,
        &ExpectedBucketConfig::Present(lh_json),
    )
    .await
    .unwrap();

    let reqs = server.await.unwrap();
    let clear_req = reqs
        .iter()
        .find(|r| r.starts_with("PUT /b/doc.pdf?retention"))
        .expect("PUT ?retention sent");
    assert!(clear_req.contains("versionId=ver-1"));
    assert_eq!(
        header(clear_req, "x-amz-bypass-governance-retention"),
        Some("true")
    );
    assert!(header(clear_req, "content-md5").is_some());
    assert!(!clear_req.contains("<Mode>"));

    let lh_req = reqs
        .iter()
        .find(|r| r.starts_with("PUT /b/doc.pdf?legal-hold"))
        .expect("PUT ?legal-hold sent");
    assert!(lh_req.contains("versionId=ver-1"));
    assert!(header(lh_req, "content-md5").is_some());
    assert!(lh_req.contains("<Status>OFF</Status>"));

    // Subsecond RFC 3339 preservation (`SecondsFormat::AutoSi`): `.789Z` is never truncated.
    let (_, in_future, canonical_subsec) =
        parse_rfc3339_instant("2099-05-01T12:34:56.789Z").unwrap();
    assert!(in_future);
    assert_eq!(canonical_subsec, "2099-05-01T12:34:56.789Z");
}
