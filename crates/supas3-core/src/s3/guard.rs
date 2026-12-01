// SPDX-License-Identifier: AGPL-3.0-or-later
//! Overwrite protection for services whose conditional writes differ from S3.
//!
//! The imported backend protects every write with `If-None-Match: *` (do not
//! overwrite) or `If-Match: <etag>` (only replace what was read). Measured
//! against real buckets, those headers are rejected by OSS, silently ignored
//! by COS, and only partly honoured elsewhere. Two pieces keep the callers
//! unchanged:
//!
//! * an interceptor on the client rewrites or removes the headers a service
//!   cannot take, using the provider's own no-overwrite header where one
//!   exists (still atomic);
//! * [`before_write`] performs a check-then-write where no header can do the
//!   job. That check is not atomic: a concurrent writer can still slip in
//!   between the check and the write.

use crate::credentials::WriteGuard;
use crate::error::AppError;
use aws_sdk_s3::config::interceptors::BeforeTransmitInterceptorContextMut;
use aws_sdk_s3::config::{ConfigBag, Intercept, RuntimeComponents};
use aws_sdk_s3::error::BoxError;
use aws_sdk_s3::Client;

/// How writes through one client are protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protection {
    /// Amazon S3 itself: every conditional header works.
    Native,
    /// A custom endpoint configured with the given guard.
    Custom(WriteGuard),
}

/// The write being protected. Services differ per operation, not only per
/// header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Put,
    CompleteMultipart,
    Copy,
    Delete,
}

/// Why [`before_write`] refused a write.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// The object is not in the state the caller expected.
    Conflict(String),
    /// The state could not be checked.
    Unchecked(AppError),
}

impl From<Refusal> for AppError {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Conflict(message) => AppError::S3Error(message),
            Refusal::Unchecked(error) => error,
        }
    }
}

impl Protection {
    /// Reads back the protection a client was built with.
    pub(crate) fn of(client: &Client) -> Self {
        client
            .config()
            .interceptors()
            .find_map(|interceptor| WriteGuardInterceptor::guard_named(interceptor.name()))
            .map_or(Self::Native, Self::Custom)
    }

    /// Whether the service itself refuses to overwrite an existing object for
    /// this operation. Based on measurements: custom endpoints honour
    /// `If-None-Match` on PutObject but ignore it on CopyObject, and not all
    /// honour it when completing a multipart upload.
    fn refuses_overwrite_atomically(self, operation: Operation) -> bool {
        match self {
            Self::Native => true,
            Self::Custom(WriteGuard::OssForbidOverwrite | WriteGuard::CosForbidOverwrite) => true,
            Self::Custom(WriteGuard::Conditional | WriteGuard::IdriveE2) => {
                operation == Operation::Put
            }
            Self::Custom(WriteGuard::CheckFirst) => false,
        }
    }

    /// Whether the service itself enforces `If-Match` for this write. Measured:
    /// OSS rejects the header on uploads, COS ignores it on uploads but honours
    /// it on DeleteObject, and generic endpoints ignored it on deletes.
    pub(crate) fn enforces_if_match(self, operation: Operation) -> bool {
        match self {
            Self::Native => true,
            Self::Custom(WriteGuard::CosForbidOverwrite) => operation == Operation::Delete,
            Self::Custom(_) => false,
        }
    }

    /// Whether the service enforces `If-Match` on `GetObject` (including ranged
    /// reads), so multi-range downloads and streaming range copies cannot
    /// silently splice bytes across a concurrent overwrite.
    ///
    /// Measured: AWS S3, OSS, COS, R2, and MinIO return 412 on mismatch.
    /// IDrive e2 and unverified `CheckFirst` services fail closed here and
    /// require an explicit `version_id` or single-stream transfer.
    pub(crate) fn enforces_conditional_get(self) -> bool {
        match self {
            Self::Native => true,
            Self::Custom(
                WriteGuard::Conditional
                | WriteGuard::OssForbidOverwrite
                | WriteGuard::CosForbidOverwrite,
            ) => true,
            Self::Custom(WriteGuard::IdriveE2 | WriteGuard::CheckFirst) => false,
        }
    }
}

/// Whether `client` enforces `If-Match` on ranged `GetObject` requests.
pub(crate) fn enforces_conditional_get(client: &Client) -> bool {
    Protection::of(client).enforces_conditional_get()
}

/// Whether `client` talks to native AWS S3 (no custom endpoint configured in
/// the profile, environment, or shared AWS config).
pub(crate) fn is_native_aws(client: &Client) -> bool {
    Protection::of(client) == Protection::Native
}

/// Metadata IDrive e2 sets on each object; never written by a client.
const E2_INTERNAL_METADATA: &[&str] = &["x-amz-meta-e2iid", "x-amz-meta-erid"];

/// Whether a request is addressed to an IDrive e2 host.
fn request_goes_to_e2(uri: &str) -> bool {
    let host = uri
        .split("://")
        .nth(1)
        .unwrap_or(uri)
        .split(['/', '?'])
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    host.ends_with(".idrivee2.com")
}

/// An object's metadata without what e2 adds itself, for writing it to
/// another object anywhere: elsewhere it means nothing, and on e2 it would
/// be there twice.
pub(crate) fn without_e2_metadata(
    metadata: Option<std::collections::HashMap<String, String>>,
) -> Option<std::collections::HashMap<String, String>> {
    metadata.map(|mut metadata| {
        for internal in E2_INTERNAL_METADATA {
            metadata.remove(internal.trim_start_matches("x-amz-meta-"));
        }
        metadata
    })
}

/// Whether a lone full-control grant without a grantee ID is the default
/// ACL for this client.
pub(crate) fn owner_grant_without_id_is_default(client: &Client) -> bool {
    // Measured on IDrive e2 and MinIO: the default ACL is one full-control
    // grant whose grantee has no ID. It can only be the owner's, and holds
    // nothing to carry over. Amazon S3 always names the grantee.
    matches!(Protection::of(client), Protection::Custom(_))
}

/// What the interface needs to know about how a client writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteTraits {
    /// The client talks to a custom endpoint, whether entered in the
    /// connection or picked up from the environment or shared configuration.
    pub custom_endpoint: bool,
    /// The service itself refuses to save over an object that has changed.
    /// Where it does not, the check and the write are two requests.
    pub refuses_changed_saves: bool,
}

/// Reads the traits back from the client that will actually be used.
pub fn write_traits(client: &Client) -> WriteTraits {
    let protection = Protection::of(client);
    WriteTraits {
        custom_endpoint: protection != Protection::Native,
        refuses_changed_saves: protection.enforces_if_match(Operation::Put),
    }
}

/// Checks the destination before a write when the service cannot enforce the
/// condition itself. `expected_etag` is `Some` when a known object is being
/// replaced or removed, `None` when the object must not exist yet.
///
/// Returns immediately, without a request, whenever the service's own header
/// already provides the protection.
pub(crate) async fn before_write(
    client: &Client,
    bucket: &str,
    key: &str,
    expected_etag: Option<&str>,
    operation: Operation,
) -> Result<(), Refusal> {
    let protection = Protection::of(client);
    let needs_check = match expected_etag {
        Some(_) => !protection.enforces_if_match(operation),
        None => !protection.refuses_overwrite_atomically(operation),
    };
    if !needs_check {
        return Ok(());
    }

    check_object_state(client, bucket, key, expected_etag).await
}

/// Advisory preflight `HEAD` before starting a large transfer (multipart
/// upload, URL import, or cross-cloud copy). Even when the service enforces
/// conditional headers on the final write, catching an already-existing or
/// changed destination up front avoids wasting gigabytes of bandwidth.
///
/// Only definite conflicts (`Refusal::Conflict`) stop the transfer here;
/// inconclusive `HEAD` errors (for example S3 returning 403 for a nonexistent
/// key when a write-only principal lacks `s3:ListBucket`) are ignored so the
/// authoritative final write (`before_write` + conditional headers) decides.
pub(crate) async fn preflight_before_large_write(
    client: &Client,
    bucket: &str,
    key: &str,
    expected_etag: Option<&str>,
) -> Result<(), Refusal> {
    match check_object_state(client, bucket, key, expected_etag).await {
        Ok(()) => Ok(()),
        Err(conflict @ Refusal::Conflict(_)) => Err(conflict),
        Err(Refusal::Unchecked(error)) => {
            log::debug!("Advisory preflight HEAD for s3://{bucket}/{key} was inconclusive ({error}); deferring to final write guard");
            Ok(())
        }
    }
}

async fn check_object_state(
    client: &Client,
    bucket: &str,
    key: &str,
    expected_etag: Option<&str>,
) -> Result<(), Refusal> {
    let head = client.head_object().bucket(bucket).key(key).send().await;
    let current = match head {
        Ok(output) => Some(output.e_tag().unwrap_or_default().to_string()),
        Err(error) if error.as_service_error().is_some_and(|e| e.is_not_found()) => None,
        Err(error) => {
            return Err(Refusal::Unchecked(AppError::S3Error(format!(
                "Could not check {key} before writing: {}",
                aws_sdk_s3::error::DisplayErrorContext(&error)
            ))))
        }
    };
    match (expected_etag, current) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(Refusal::Conflict(format!(
            "{key} already exists and was not overwritten"
        ))),
        (Some(_), None) => Err(Refusal::Conflict(format!(
            "{key} no longer exists, so it was left untouched"
        ))),
        (Some(expected), Some(current)) if same_etag(expected, &current) => Ok(()),
        (Some(_), Some(_)) => Err(Refusal::Conflict(format!(
            "{key} has changed since it was read, so it was left untouched"
        ))),
    }
}

/// Whether two ETags name the same object state, strictly enough to authorize
/// a write or a delete.
///
/// ETags are opaque and compared exactly, with one measured exception: OSS
/// reports MD5-style ETags in upper case where the same value was read in
/// lower case elsewhere, so values that are hex digests (optionally with a
/// multipart `-N` suffix) compare without case. Empty and weak ETags never
/// match: neither identifies content precisely.
pub fn same_etag(left: &str, right: &str) -> bool {
    fn strong(etag: &str) -> Option<&str> {
        let etag = etag.trim();
        if etag.starts_with("W/") {
            return None;
        }
        let bare = etag
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(etag);
        (!bare.is_empty()).then_some(bare)
    }
    fn is_digest(etag: &str) -> bool {
        let (hex, parts) = etag.split_once('-').unwrap_or((etag, "1"));
        hex.len() == 32
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !parts.is_empty()
            && parts.bytes().all(|byte| byte.is_ascii_digit())
    }
    match (strong(left), strong(right)) {
        (Some(left), Some(right)) if is_digest(left) && is_digest(right) => {
            left.eq_ignore_ascii_case(right)
        }
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// Adapts conditional headers on outgoing writes to what the service accepts.
#[derive(Debug)]
pub(crate) struct WriteGuardInterceptor {
    guard: WriteGuard,
}

impl WriteGuardInterceptor {
    pub(crate) fn new(guard: WriteGuard) -> Self {
        Self { guard }
    }

    // The interceptor's name is the only thing readable back from a built
    // client, so it carries the guard.
    fn name_of(guard: WriteGuard) -> &'static str {
        match guard {
            WriteGuard::Conditional => "supas3-write-guard:conditional",
            WriteGuard::OssForbidOverwrite => "supas3-write-guard:oss",
            WriteGuard::CosForbidOverwrite => "supas3-write-guard:cos",
            WriteGuard::CheckFirst => "supas3-write-guard:check-first",
            WriteGuard::IdriveE2 => "supas3-write-guard:idrive-e2",
        }
    }

    fn guard_named(name: &str) -> Option<WriteGuard> {
        [
            WriteGuard::Conditional,
            WriteGuard::OssForbidOverwrite,
            WriteGuard::CosForbidOverwrite,
            WriteGuard::CheckFirst,
            WriteGuard::IdriveE2,
        ]
        .into_iter()
        .find(|guard| Self::name_of(*guard) == name)
    }
}

impl Intercept for WriteGuardInterceptor {
    fn name(&self) -> &'static str {
        Self::name_of(self.guard)
    }

    fn modify_before_signing(
        &self,
        context: &mut BeforeTransmitInterceptorContextMut<'_>,
        _runtime_components: &RuntimeComponents,
        _config: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let request = context.request_mut();
        ensure_content_md5_for_custom_xml_write(request)?;
        // Reads keep their conditions: every measured service honours
        // If-Match on GET and HEAD.
        let method = request.method().to_string();
        if !matches!(method.as_str(), "PUT" | "POST" | "DELETE") {
            return Ok(());
        }
        // e2 adds these to every object itself. Written back with the rest of
        // an object's metadata, they end up twice, and the object can no
        // longer be read through the SDK.
        // Also for e2 connected with another preset, as before e2 had its
        // own, whatever that preset's guard.
        let to_e2 = self.guard == WriteGuard::IdriveE2 || request_goes_to_e2(request.uri());
        let headers = request.headers_mut();
        if to_e2 {
            for internal in E2_INTERNAL_METADATA {
                headers.remove(*internal);
            }
        }
        let operation = if method == "DELETE" {
            Operation::Delete
        } else if method == "PUT" && headers.contains_key("x-amz-copy-source") {
            Operation::Copy
        } else {
            Operation::Put
        };
        if self.guard == WriteGuard::Conditional {
            // Conditional endpoints keep `If-None-Match` on PutObject, but none
            // of them are verified to enforce destination `If-Match` on CopyObject.
            if operation == Operation::Copy
                && !Protection::Custom(self.guard).enforces_if_match(operation)
            {
                headers.remove("if-match");
            }
            return Ok(());
        }
        // e2 honours If-None-Match on PutObject; elsewhere it is ignored and
        // `before_write` has checked already, so it stays.
        if self.guard != WriteGuard::IdriveE2 && headers.remove("if-none-match").is_some() {
            if let Some(header) = self.guard.forbid_overwrite_header() {
                headers.insert(header, "true");
            }
        }
        // Replaced by the ETag comparison in `before_write`, except where the
        // service enforces it itself.
        if !Protection::Custom(self.guard).enforces_if_match(operation) {
            headers.remove("if-match");
        }
        Ok(())
    }
}

fn has_query_param(uri: &str, name: &str) -> bool {
    let Some((_, query)) = uri.split_once('?') else {
        return false;
    };
    let query = query.split('#').next().unwrap_or(query);
    query.split('&').any(|part| {
        part == name
            || part
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('='))
    })
}

/// All `PUT` subresources whose XML request bodies require `Content-MD5` on
/// S3-compatible custom endpoints (OSS, COS, OBS, MinIO Object Lock, etc.).
const XML_WRITE_PUT_SUBRESOURCES: &[&str] = &[
    "tagging",
    "cors",
    "lifecycle",
    "encryption",
    "publicAccessBlock",
    "object-lock",
    "retention",
    "legal-hold",
];

/// OSS, COS, OBS, and other S3-compatible services still require `Content-MD5`
/// on XML write subresources (`POST ?delete`, `POST ?restore`, and every `PUT`
/// subresource in [`XML_WRITE_PUT_SUBRESOURCES`]), which modern AWS SDK
/// versions no longer attach automatically. Every measured service accepts it,
/// so it is injected deterministically before SigV4 signing.
///
/// Fails closed if the request body is not buffered in memory so a required
/// `Content-MD5` is never silently omitted.
fn ensure_content_md5_for_custom_xml_write(
    request: &mut aws_sdk_s3::config::http::HttpRequest,
) -> Result<(), BoxError> {
    use md5::Digest;
    let method = request.method();
    let uri = request.uri();
    let needs_md5 = (method == "POST"
        && (has_query_param(uri, "delete") || has_query_param(uri, "restore")))
        || (method == "PUT"
            && XML_WRITE_PUT_SUBRESOURCES
                .iter()
                .any(|sub| has_query_param(uri, sub)));
    if !needs_md5 || request.headers().contains_key("content-md5") {
        return Ok(());
    }
    let Some(body) = request.body().bytes() else {
        return Err(
            "Cannot compute required Content-MD5 for custom endpoint XML write: request body is not buffered in memory"
                .into(),
        );
    };
    let digest = aws_smithy_types::base64::encode(md5::Md5::digest(body));
    request.headers_mut().insert("content-md5", digest);
    Ok(())
}

/// Marker stored in an [`aws_sdk_s3::config::http::HttpRequest`]'s extension
/// map once [`BucketDomainInterceptor`] has stripped the leading `/{bucket}`
/// segment, preventing double-stripping even if `modify_before_signing` is
/// invoked more than once on the same request instance.
#[derive(Debug, Clone, Copy)]
struct BucketDomainStripped;

/// Rewrites path-style S3 requests (`/{bucket}/...`) onto the root of a
/// bucket-bound custom domain (`/...`) before SigV4 signing, and refuses any
/// request targeting a different bucket or cross-bucket `x-amz-copy-source`.
#[derive(Debug)]
pub(crate) struct BucketDomainInterceptor {
    bound_bucket: String,
    encoded_bucket: String,
}

impl BucketDomainInterceptor {
    pub(crate) fn new(bound_bucket: impl Into<String>) -> Self {
        let bound_bucket = bound_bucket.into();
        let encoded_bucket = urlencoding::encode(&bound_bucket).into_owned();
        Self {
            bound_bucket,
            encoded_bucket,
        }
    }

    fn strip_bound_bucket_segment<'a>(&self, path: &'a str) -> Option<&'a str> {
        for candidate in [self.encoded_bucket.as_str(), self.bound_bucket.as_str()] {
            if let Some(rest) = path
                .strip_prefix('/')
                .and_then(|after_slash| after_slash.strip_prefix(candidate))
            {
                if rest.is_empty() {
                    return Some("/");
                }
                if rest.starts_with('/') {
                    return Some(rest);
                }
            }
        }
        None
    }

    fn check_copy_source(&self, value: &str) -> Result<(), BoxError> {
        let trimmed = value.trim();
        let without_leading_slash = trimmed.strip_prefix('/').unwrap_or(trimmed);
        let source_bucket = without_leading_slash
            .split_once('/')
            .map(|(bucket, _)| bucket)
            .unwrap_or(without_leading_slash);
        if source_bucket != self.bound_bucket && source_bucket != self.encoded_bucket {
            return Err(format!(
                "Bucket-bound custom domain for '{}' cannot copy from bucket '{source_bucket}'.",
                self.bound_bucket
            )
            .into());
        }
        Ok(())
    }
}

impl Intercept for BucketDomainInterceptor {
    fn name(&self) -> &'static str {
        "supas3-bucket-domain"
    }

    fn modify_before_signing(
        &self,
        context: &mut BeforeTransmitInterceptorContextMut<'_>,
        _runtime_components: &RuntimeComponents,
        _config: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let request = context.request_mut();
        if let Some(copy_source) = request.headers().get("x-amz-copy-source") {
            self.check_copy_source(copy_source)?;
        }
        if request.extension::<BucketDomainStripped>().is_some() {
            return Ok(());
        }
        let uri = request.uri().to_string();
        let scheme_end = uri.find("://").ok_or_else(|| {
            format!("Bucket-bound custom domain expected absolute URI, got '{uri}'")
        })?;
        let after_scheme = &uri[scheme_end + 3..];
        let path_offset = after_scheme
            .find(['/', '?'])
            .map(|idx| scheme_end + 3 + idx)
            .unwrap_or(uri.len());
        let origin = &uri[..path_offset];
        let path_and_query = &uri[path_offset..];
        let (path, query) = match path_and_query.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (path_and_query, None),
        };
        let Some(stripped_path) = self.strip_bound_bucket_segment(path) else {
            return Err(format!(
                "Bucket-bound custom domain for '{}' refused request for path '{path}'.",
                self.bound_bucket
            )
            .into());
        };
        let rewritten = match query {
            Some(q) => format!("{origin}{stripped_path}?{q}"),
            None => format!("{origin}{stripped_path}"),
        };
        request.set_uri(rewritten)?;
        request.add_extension(BucketDomainStripped);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{response, scripted_endpoint};

    async fn client_with(
        guard: Option<WriteGuard>,
        responses: Vec<String>,
    ) -> (Client, tokio::task::JoinHandle<Vec<String>>) {
        let (endpoint, server) = scripted_endpoint(responses).await;
        let mut config = aws_sdk_s3::config::Builder::new()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "TEST", "secret", None, None, "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard().with_max_attempts(1));
        if let Some(guard) = guard {
            config = config.interceptor(WriteGuardInterceptor::new(guard));
        }
        (Client::from_conf(config.build()), server)
    }

    fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.lines().find_map(|line| {
            let (found, value) = line.split_once(':')?;
            found.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    #[test]
    fn e2_metadata_is_recognised_by_host_and_dropped_by_name() {
        assert!(request_goes_to_e2(
            "https://s3.ap-northeast-1.idrivee2.com/bucket/key?x-id=PutObject"
        ));
        assert!(request_goes_to_e2(
            "https://bucket.s3.us-west-1.idrivee2.com:443/key"
        ));
        assert!(!request_goes_to_e2("https://idrivee2.com.example.org/key"));
        assert!(!request_goes_to_e2(
            "https://bucket.oss-cn-hangzhou.aliyuncs.com/key"
        ));
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("e2iid".to_string(), "1".to_string());
        metadata.insert("erid".to_string(), "2".to_string());
        metadata.insert("owner".to_string(), "me".to_string());
        let kept = without_e2_metadata(Some(metadata)).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept["owner"], "me");
    }

    #[test]
    fn digest_etags_ignore_case_and_quoting() {
        let lower = "\"900150983cd24fb0d6963f7d28e17f72\"";
        let upper = "\"900150983CD24FB0D6963F7D28E17F72\"";
        assert!(same_etag(lower, upper));
        assert!(same_etag("900150983cd24fb0d6963f7d28e17f72", upper));
        assert!(same_etag(
            "\"08f0aef6bc05752969bdedde2e48b6d7-2\"",
            "\"08F0AEF6BC05752969BDEDDE2E48B6D7-2\""
        ));
        // The part count is part of the value.
        assert!(!same_etag(
            "\"08f0aef6bc05752969bdedde2e48b6d7-2\"",
            "\"08f0aef6bc05752969bdedde2e48b6d7-3\""
        ));
        assert!(!same_etag(lower, "\"900150983cd24fb0d6963f7d28e17f73\""));
    }

    #[test]
    fn opaque_weak_and_empty_etags_are_compared_strictly() {
        assert!(same_etag("\"TokenA\"", "\"TokenA\""));
        assert!(
            !same_etag("\"TokenA\"", "\"tokena\""),
            "opaque values keep their case"
        );
        assert!(
            !same_etag("W/\"TokenA\"", "\"TokenA\""),
            "a weak ETag cannot authorize a write"
        );
        assert!(!same_etag("W/\"TokenA\"", "W/\"TokenA\""));
        for empty in ["", "\"\"", "  "] {
            assert!(!same_etag(empty, empty), "{empty:?}");
            assert!(!same_etag(empty, "\"TokenA\""));
        }
    }

    #[tokio::test]
    async fn cos_keeps_if_match_on_delete_and_needs_no_check() {
        let (client, server) = client_with(
            Some(WriteGuard::CosForbidOverwrite),
            vec![response(204, "", "")],
        )
        .await;
        // No scripted HEAD: the service enforces the condition itself.
        before_write(&client, "b", "k", Some("\"etag\""), Operation::Delete)
            .await
            .unwrap();
        client
            .delete_object()
            .bucket("b")
            .key("k")
            .if_match("\"etag\"")
            .send()
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("DELETE "));
        assert_eq!(header(&requests[0], "if-match"), Some("\"etag\""));

        // OSS ignored a conditional delete, so there it is checked and stripped.
        let (client, server) = client_with(
            Some(WriteGuard::OssForbidOverwrite),
            vec![
                response(200, "ETag: \"etag\"\r\n", ""),
                response(204, "", ""),
            ],
        )
        .await;
        before_write(&client, "b", "k", Some("\"etag\""), Operation::Delete)
            .await
            .unwrap();
        client
            .delete_object()
            .bucket("b")
            .key("k")
            .if_match("\"etag\"")
            .send()
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("HEAD "));
        assert_eq!(header(&requests[1], "if-match"), None);
    }

    #[tokio::test]
    async fn the_protection_is_read_back_from_the_client() {
        let (native, _) = client_with(None, vec![]).await;
        assert_eq!(Protection::of(&native), Protection::Native);
        assert_eq!(
            write_traits(&native),
            WriteTraits {
                custom_endpoint: false,
                refuses_changed_saves: true,
            }
        );
        for guard in [
            WriteGuard::Conditional,
            WriteGuard::OssForbidOverwrite,
            WriteGuard::CosForbidOverwrite,
            WriteGuard::CheckFirst,
        ] {
            let (client, _) = client_with(Some(guard), vec![]).await;
            assert_eq!(Protection::of(&client), Protection::Custom(guard));
            // No custom endpoint was measured to enforce `If-Match` on a save.
            assert_eq!(
                write_traits(&client),
                WriteTraits {
                    custom_endpoint: true,
                    refuses_changed_saves: false,
                }
            );
        }
    }

    #[tokio::test]
    async fn provider_headers_replace_if_none_match_on_writes() {
        for (guard, expected) in [
            (
                WriteGuard::OssForbidOverwrite,
                Some("x-oss-forbid-overwrite"),
            ),
            (
                WriteGuard::CosForbidOverwrite,
                Some("x-cos-forbid-overwrite"),
            ),
            (WriteGuard::CheckFirst, None),
        ] {
            let (client, server) = client_with(Some(guard), vec![response(200, "", "")]).await;
            client
                .put_object()
                .bucket("b")
                .key("k")
                .if_none_match("*")
                .send()
                .await
                .unwrap();
            let requests = server.await.unwrap();
            assert_eq!(header(&requests[0], "if-none-match"), None, "{guard:?}");
            for name in ["x-oss-forbid-overwrite", "x-cos-forbid-overwrite"] {
                let wanted = (expected == Some(name)).then_some("true");
                assert_eq!(header(&requests[0], name), wanted, "{guard:?} {name}");
            }
        }
    }

    #[tokio::test]
    async fn batch_delete_carries_the_md5_of_its_body_on_custom_endpoints() {
        use aws_sdk_s3::types::{Delete, ObjectIdentifier};
        use md5::Digest;
        let delete = || {
            Delete::builder()
                .objects(ObjectIdentifier::builder().key("a").build().unwrap())
                .objects(ObjectIdentifier::builder().key("b").build().unwrap())
                .build()
                .unwrap()
        };
        let reply = || response(200, "", "<DeleteResult/>");

        for guard in [WriteGuard::Conditional, WriteGuard::OssForbidOverwrite] {
            let (client, server) = client_with(Some(guard), vec![reply()]).await;
            client
                .delete_objects()
                .bucket("b")
                .delete(delete())
                .send()
                .await
                .unwrap();
            let requests = server.await.unwrap();
            let body = requests[0].split_once("\r\n\r\n").unwrap().1;
            let expected = aws_smithy_types::base64::encode(md5::Md5::digest(body.as_bytes()));
            assert_eq!(
                header(&requests[0], "content-md5"),
                Some(expected.as_str()),
                "{guard:?}"
            );
        }

        // Amazon S3 itself is left exactly as the SDK sends it.
        let (client, server) = client_with(None, vec![reply()]).await;
        client
            .delete_objects()
            .bucket("b")
            .delete(delete())
            .send()
            .await
            .unwrap();
        assert_eq!(header(&server.await.unwrap()[0], "content-md5"), None);
    }

    #[tokio::test]
    async fn other_requests_get_no_content_md5() {
        let (client, server) = client_with(
            Some(WriteGuard::CosForbidOverwrite),
            vec![response(200, "", "")],
        )
        .await;
        client
            .put_object()
            .bucket("b")
            .key("delete")
            .body(aws_sdk_s3::primitives::ByteStream::from_static(b"x"))
            .send()
            .await
            .unwrap();
        assert_eq!(header(&server.await.unwrap()[0], "content-md5"), None);
    }

    #[tokio::test]
    async fn an_unconditional_write_gets_no_provider_header() {
        let (client, server) = client_with(
            Some(WriteGuard::OssForbidOverwrite),
            vec![response(200, "", "")],
        )
        .await;
        client
            .put_object()
            .bucket("b")
            .key("k")
            .send()
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert_eq!(header(&requests[0], "x-oss-forbid-overwrite"), None);
    }

    #[tokio::test]
    async fn if_match_is_removed_from_writes_but_kept_on_reads() {
        let (client, server) = client_with(
            Some(WriteGuard::OssForbidOverwrite),
            vec![response(200, "", ""), response(200, "", "")],
        )
        .await;
        client
            .put_object()
            .bucket("b")
            .key("k")
            .if_match("\"etag\"")
            .send()
            .await
            .unwrap();
        client
            .get_object()
            .bucket("b")
            .key("k")
            .if_match("\"etag\"")
            .send()
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert_eq!(header(&requests[0], "if-match"), None);
        assert_eq!(header(&requests[1], "if-match"), Some("\"etag\""));
    }

    #[tokio::test]
    async fn standard_conditional_endpoints_keep_their_headers() {
        let (client, server) =
            client_with(Some(WriteGuard::Conditional), vec![response(200, "", "")]).await;
        client
            .put_object()
            .bucket("b")
            .key("k")
            .if_none_match("*")
            .send()
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert_eq!(header(&requests[0], "if-none-match"), Some("*"));
    }

    #[tokio::test]
    async fn no_request_is_made_when_the_service_protects_the_write_itself() {
        // An empty script: any request would hang and fail the test.
        let (native, _) = client_with(None, vec![]).await;
        before_write(&native, "b", "k", None, Operation::Copy)
            .await
            .unwrap();
        before_write(&native, "b", "k", Some("\"e\""), Operation::Put)
            .await
            .unwrap();

        let (oss, _) = client_with(Some(WriteGuard::OssForbidOverwrite), vec![]).await;
        before_write(&oss, "b", "k", None, Operation::Put)
            .await
            .unwrap();
        before_write(&oss, "b", "k", None, Operation::Copy)
            .await
            .unwrap();
        before_write(&oss, "b", "k", None, Operation::CompleteMultipart)
            .await
            .unwrap();

        let (generic, _) = client_with(Some(WriteGuard::Conditional), vec![]).await;
        before_write(&generic, "b", "k", None, Operation::Put)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn creating_checks_first_where_the_service_would_overwrite() {
        let exists = || response(200, "ETag: \"abc\"\r\n", "");
        let missing = || response(404, "", "");

        let (client, server) = client_with(Some(WriteGuard::CheckFirst), vec![exists()]).await;
        let refused = before_write(&client, "b", "k", None, Operation::Put).await;
        assert!(matches!(refused, Err(Refusal::Conflict(_))));
        assert!(server.await.unwrap()[0].starts_with("HEAD "));

        let (client, _) = client_with(Some(WriteGuard::CheckFirst), vec![missing()]).await;
        before_write(&client, "b", "k", None, Operation::Put)
            .await
            .unwrap();

        // Copy and multipart completion ignore If-None-Match on generic endpoints.
        let (client, _) = client_with(Some(WriteGuard::Conditional), vec![exists()]).await;
        let refused = before_write(&client, "b", "k", None, Operation::Copy).await;
        assert!(matches!(refused, Err(Refusal::Conflict(_))));
        let (client, _) = client_with(Some(WriteGuard::Conditional), vec![missing()]).await;
        before_write(&client, "b", "k", None, Operation::CompleteMultipart)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn replacing_compares_the_current_etag_on_custom_endpoints() {
        let current = |etag: &str| response(200, &format!("ETag: {etag}\r\n"), "");
        for guard in [
            WriteGuard::Conditional,
            WriteGuard::OssForbidOverwrite,
            WriteGuard::CosForbidOverwrite,
            WriteGuard::CheckFirst,
        ] {
            // OSS reports upper-case ETags; the same content must still match.
            let (client, _) = client_with(
                Some(guard),
                vec![current("\"900150983CD24FB0D6963F7D28E17F72\"")],
            )
            .await;
            before_write(
                &client,
                "b",
                "k",
                Some("\"900150983cd24fb0d6963f7d28e17f72\""),
                Operation::Put,
            )
            .await
            .unwrap();

            let (client, _) = client_with(Some(guard), vec![current("\"other\"")]).await;
            let changed = before_write(
                &client,
                "b",
                "k",
                Some("\"900150983cd24fb0d6963f7d28e17f72\""),
                Operation::Put,
            )
            .await;
            assert!(matches!(changed, Err(Refusal::Conflict(_))), "{guard:?}");

            let (client, _) = client_with(Some(guard), vec![response(404, "", "")]).await;
            let gone = before_write(
                &client,
                "b",
                "k",
                Some("\"900150983cd24fb0d6963f7d28e17f72\""),
                Operation::Put,
            )
            .await;
            assert!(matches!(gone, Err(Refusal::Conflict(_))), "{guard:?}");
        }
    }

    #[tokio::test]
    async fn a_failed_check_is_not_reported_as_a_conflict() {
        let (client, _) =
            client_with(Some(WriteGuard::CheckFirst), vec![response(403, "", "")]).await;
        let refused = before_write(&client, "b", "k", None, Operation::Put).await;
        assert!(matches!(refused, Err(Refusal::Unchecked(_))));
    }

    #[tokio::test]
    async fn preflight_before_large_write_checks_even_on_atomic_providers() {
        let (native_exists, server) =
            client_with(None, vec![response(200, "ETag: \"abc\"\r\n", "")]).await;
        let refused = preflight_before_large_write(&native_exists, "b", "k", None).await;
        assert!(matches!(refused, Err(Refusal::Conflict(_))));
        assert!(server.await.unwrap()[0].starts_with("HEAD "));

        let (oss_ok, _) = client_with(
            Some(WriteGuard::OssForbidOverwrite),
            vec![response(
                200,
                "ETag: \"900150983CD24FB0D6963F7D28E17F72\"\r\n",
                "",
            )],
        )
        .await;
        preflight_before_large_write(
            &oss_ok,
            "b",
            "k",
            Some("\"900150983cd24fb0d6963f7d28e17f72\""),
        )
        .await
        .unwrap();

        // A write-only principal without ListBucket gets 403 on HEAD for a
        // nonexistent key; advisory preflight must not block the real write.
        let (write_only, _) = client_with(None, vec![response(403, "", "")]).await;
        preflight_before_large_write(&write_only, "b", "k", None)
            .await
            .unwrap();
    }

    async fn bucket_domain_client(
        bound_bucket: &str,
        max_attempts: u32,
        responses: Vec<String>,
    ) -> (Client, tokio::task::JoinHandle<Vec<String>>) {
        let (endpoint, server) = scripted_endpoint(responses).await;
        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new("cn-hangzhou"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "TESTAK",
                "testsecret",
                None,
                None,
                "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(
                aws_sdk_s3::config::retry::RetryConfig::standard().with_max_attempts(max_attempts),
            )
            .interceptor(WriteGuardInterceptor::new(WriteGuard::OssForbidOverwrite))
            .interceptor(BucketDomainInterceptor::new(bound_bucket))
            .build();
        (Client::from_conf(config), server)
    }

    fn request_target(request: &str) -> &str {
        request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
    }

    #[tokio::test]
    async fn bucket_domain_strips_exact_leading_bucket_on_normal_root_unicode_and_retries() {
        // 1. Normal PutObject, bucket-root ListObjectsV2, Unicode/special key, and key starting with bucket name.
        let list_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>my-bucket</Name><IsTruncated>false</IsTruncated></ListBucketResult>";
        let delete_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"></DeleteResult>";
        let (client, server) = bucket_domain_client(
            "my-bucket",
            1,
            vec![
                response(200, "", ""),
                response(200, "Content-Type: application/xml\r\n", list_xml),
                response(200, "", ""),
                response(200, "", ""),
                response(200, "Content-Type: application/xml\r\n", delete_xml),
            ],
        )
        .await;

        client
            .put_object()
            .bucket("my-bucket")
            .key("docs/hello.txt")
            .if_none_match("*")
            .send()
            .await
            .unwrap();
        client
            .list_objects_v2()
            .bucket("my-bucket")
            .prefix("docs/")
            .send()
            .await
            .unwrap();
        client
            .put_object()
            .bucket("my-bucket")
            .key("中文 空格/a+b&c.txt")
            .send()
            .await
            .unwrap();
        client
            .put_object()
            .bucket("my-bucket")
            .key("my-bucket/nested.txt")
            .send()
            .await
            .unwrap();
        client
            .delete_objects()
            .bucket("my-bucket")
            .delete(
                aws_sdk_s3::types::Delete::builder()
                    .objects(
                        aws_sdk_s3::types::ObjectIdentifier::builder()
                            .key("docs/hello.txt")
                            .build()
                            .unwrap(),
                    )
                    .build()
                    .unwrap(),
            )
            .send()
            .await
            .unwrap();

        let requests = server.await.unwrap();
        assert_eq!(
            request_target(&requests[0]),
            "/docs/hello.txt?x-id=PutObject"
        );
        assert_eq!(header(&requests[0], "x-oss-forbid-overwrite"), Some("true"));
        assert!(header(&requests[0], "authorization")
            .unwrap()
            .contains("AWS4-HMAC-SHA256"));
        // Bucket-root query becomes `/?list-type=2...` (never `/my-bucket?...`).
        let list_target = request_target(&requests[1]);
        assert!(list_target.starts_with("/?"), "{list_target}");
        assert!(list_target.contains("list-type=2"), "{list_target}");
        // Unicode & special characters preserved without bucket prefix.
        assert_eq!(
            request_target(&requests[2]),
            "/%E4%B8%AD%E6%96%87%20%E7%A9%BA%E6%A0%BC/a%2Bb%26c.txt?x-id=PutObject"
        );
        // Key starting with bucket name strips ONLY the outer bucket segment once.
        assert_eq!(
            request_target(&requests[3]),
            "/my-bucket/nested.txt?x-id=PutObject"
        );
        // Batch delete hits `/?delete` and still attaches Content-MD5.
        assert!(request_target(&requests[4]).starts_with("/?delete"));
        assert!(header(&requests[4], "content-md5").is_some());

        // 2. Retry test: attempt 1 fails 500, attempt 2 succeeds on key literally named `my-bucket/nested.txt`.
        // Must NEVER double-strip on retry.
        let (retry_client, retry_server) = bucket_domain_client(
            "my-bucket",
            2,
            vec![
                response(500, "", "<Error><Code>InternalError</Code></Error>"),
                response(200, "", "ok"),
            ],
        )
        .await;
        retry_client
            .get_object()
            .bucket("my-bucket")
            .key("my-bucket/nested.txt")
            .send()
            .await
            .unwrap();
        let retry_requests = retry_server.await.unwrap();
        assert_eq!(retry_requests.len(), 2);
        assert_eq!(
            request_target(&retry_requests[0]),
            "/my-bucket/nested.txt?x-id=GetObject"
        );
        assert_eq!(
            request_target(&retry_requests[1]),
            "/my-bucket/nested.txt?x-id=GetObject"
        );

        // 3. Presigned URL uses stripped canonical URI and carries SigV4 query signature.
        let presigned = retry_client
            .get_object()
            .bucket("my-bucket")
            .key("dir/中文.txt")
            .presigned(
                aws_sdk_s3::presigning::PresigningConfig::expires_in(
                    std::time::Duration::from_secs(300),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let parsed = url::Url::parse(presigned.uri()).unwrap();
        assert_eq!(parsed.path(), "/dir/%E4%B8%AD%E6%96%87.txt");
        assert!(parsed.query().unwrap_or("").contains("X-Amz-Signature="));
    }

    #[tokio::test]
    async fn bucket_domain_refuses_other_buckets_prefix_collisions_and_cross_bucket_copy() {
        // Empty scripted server: any transmitted request would fail/hang; interceptor must fail closed before wire.
        let (client, _server) = bucket_domain_client("my-bucket", 1, vec![]).await;

        let err_other = client
            .get_object()
            .bucket("other-bucket")
            .key("a.txt")
            .send()
            .await
            .unwrap_err();
        assert!(
            format!("{}", aws_sdk_s3::error::DisplayErrorContext(&err_other))
                .contains("refused request"),
            "{}",
            aws_sdk_s3::error::DisplayErrorContext(&err_other)
        );

        let err_prefix = client
            .get_object()
            .bucket("my-bucket-other")
            .key("a.txt")
            .send()
            .await
            .unwrap_err();
        assert!(
            format!("{}", aws_sdk_s3::error::DisplayErrorContext(&err_prefix))
                .contains("refused request"),
            "{}",
            aws_sdk_s3::error::DisplayErrorContext(&err_prefix)
        );

        let err_copy = client
            .copy_object()
            .bucket("my-bucket")
            .key("dest.txt")
            .copy_source("other-bucket/src.txt")
            .send()
            .await
            .unwrap_err();
        assert!(
            format!("{}", aws_sdk_s3::error::DisplayErrorContext(&err_copy))
                .contains("cannot copy from bucket"),
            "{}",
            aws_sdk_s3::error::DisplayErrorContext(&err_copy)
        );
    }

    #[tokio::test]
    async fn custom_xml_writes_tagging_cors_lifecycle_carry_exact_content_md5() {
        use aws_sdk_s3::types::{
            BucketLifecycleConfiguration, CorsConfiguration, CorsRule, ExpirationStatus,
            LifecycleExpiration, LifecycleRule, Tag, Tagging,
        };
        use md5::Digest;

        let (client, server) = client_with(
            Some(WriteGuard::OssForbidOverwrite),
            vec![
                response(200, "", ""),
                response(200, "", ""),
                response(200, "", ""),
            ],
        )
        .await;

        client
            .put_object_tagging()
            .bucket("b")
            .key("k")
            .version_id("v1")
            .tagging(
                Tagging::builder()
                    .tag_set(Tag::builder().key("env").value("prod").build().unwrap())
                    .build()
                    .unwrap(),
            )
            .send()
            .await
            .unwrap();

        client
            .put_bucket_cors()
            .bucket("b")
            .cors_configuration(
                CorsConfiguration::builder()
                    .cors_rules(
                        CorsRule::builder()
                            .allowed_origins("https://example.com")
                            .allowed_methods("GET")
                            .build()
                            .unwrap(),
                    )
                    .build()
                    .unwrap(),
            )
            .send()
            .await
            .unwrap();

        client
            .put_bucket_lifecycle_configuration()
            .bucket("b")
            .lifecycle_configuration(
                BucketLifecycleConfiguration::builder()
                    .rules(
                        LifecycleRule::builder()
                            .status(ExpirationStatus::Enabled)
                            .expiration(LifecycleExpiration::builder().days(30).build())
                            .build()
                            .unwrap(),
                    )
                    .build()
                    .unwrap(),
            )
            .send()
            .await
            .unwrap();

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 3);
        for req in &requests {
            let body = req.split_once("\r\n\r\n").unwrap().1;
            let expected = aws_smithy_types::base64::encode(md5::Md5::digest(body.as_bytes()));
            assert_eq!(
                header(req, "content-md5"),
                Some(expected.as_str()),
                "request missing/wrong Content-MD5: {req}"
            );
        }
        assert!(request_target(&requests[0]).contains("tagging"));
        assert!(request_target(&requests[0]).contains("versionId=v1"));
        assert!(request_target(&requests[1]).contains("cors"));
        assert!(request_target(&requests[2]).contains("lifecycle"));
    }

    #[test]
    fn content_md5_helper_preserves_existing_header_matches_exact_query_and_fails_closed_on_stream()
    {
        use aws_sdk_s3::config::http::HttpRequest;
        use aws_smithy_types::body::SdkBody;

        // Exact query parameter matching avoids substring false positives.
        assert!(has_query_param("/b/k?tagging&versionId=1", "tagging"));
        assert!(has_query_param("/b?cors=", "cors"));
        assert!(has_query_param("/b?x=1&lifecycle", "lifecycle"));
        assert!(!has_query_param("/b?prefix=cors", "cors"));
        assert!(!has_query_param("/b?mytagging=1", "tagging"));
        assert!(!has_query_param("/b/lifecycle", "lifecycle"));

        // Preserves an already-supplied Content-MD5 header untouched.
        let mut req = HttpRequest::new(SdkBody::from("<CORSConfiguration/>"));
        req.set_method("PUT").unwrap();
        req.set_uri("https://s3.example.com/b?cors").unwrap();
        req.headers_mut().insert("content-md5", "PREEXISTING==");
        ensure_content_md5_for_custom_xml_write(&mut req).unwrap();
        assert_eq!(req.headers().get("content-md5"), Some("PREEXISTING=="));

        // Non-matching query parameter gets no Content-MD5.
        let mut non_matching = HttpRequest::new(SdkBody::from("hello"));
        non_matching.set_method("PUT").unwrap();
        non_matching
            .set_uri("https://s3.example.com/b/k?prefix=tagging")
            .unwrap();
        ensure_content_md5_for_custom_xml_write(&mut non_matching).unwrap();
        assert_eq!(non_matching.headers().get("content-md5"), None);

        // Non-in-memory streaming body MUST fail closed rather than silently omitting Content-MD5.
        let mut streaming = HttpRequest::new(SdkBody::taken());
        streaming.set_method("PUT").unwrap();
        streaming
            .set_uri("https://s3.example.com/b/k?tagging")
            .unwrap();
        let err = ensure_content_md5_for_custom_xml_write(&mut streaming).unwrap_err();
        assert!(
            err.to_string().contains("Content-MD5"),
            "unexpected error: {err}"
        );

        // Every PUT subresource in XML_WRITE_PUT_SUBRESOURCES receives Content-MD5
        // (including with `=` or `&versionId=...`), while lookalike prefixes do not.
        for sub in XML_WRITE_PUT_SUBRESOURCES {
            for suffix in ["", "=", "&versionId=v1"] {
                let mut r = HttpRequest::new(SdkBody::from("<Config/>"));
                r.set_method("PUT").unwrap();
                r.set_uri(format!("https://s3.example.com/b/k?{sub}{suffix}"))
                    .unwrap();
                ensure_content_md5_for_custom_xml_write(&mut r).unwrap();
                assert!(
                    r.headers().get("content-md5").is_some(),
                    "missing Content-MD5 for ?{sub}{suffix}"
                );
            }
            let mut lookalike = HttpRequest::new(SdkBody::from("<Config/>"));
            lookalike.set_method("PUT").unwrap();
            lookalike
                .set_uri(format!("https://s3.example.com/b/k?{sub}Extra=1"))
                .unwrap();
            ensure_content_md5_for_custom_xml_write(&mut lookalike).unwrap();
            assert_eq!(
                lookalike.headers().get("content-md5"),
                None,
                "lookalike ?{sub}Extra=1 must not match"
            );
        }
    }

    #[tokio::test]
    async fn copy_object_destination_if_match_kept_on_native_and_stripped_on_custom_endpoints() {
        let copy_xml = "<CopyObjectResult><ETag>\"new\"</ETag></CopyObjectResult>";

        let (native, native_server) = client_with(None, vec![response(200, "", copy_xml)]).await;
        native
            .copy_object()
            .bucket("b")
            .key("k")
            .copy_source("b/k")
            .if_match("\"expected\"")
            .copy_source_if_match("\"expected\"")
            .send()
            .await
            .unwrap();
        let native_reqs = native_server.await.unwrap();
        assert_eq!(header(&native_reqs[0], "if-match"), Some("\"expected\""));
        assert_eq!(
            header(&native_reqs[0], "x-amz-copy-source-if-match"),
            Some("\"expected\"")
        );

        for guard in [
            WriteGuard::Conditional,
            WriteGuard::OssForbidOverwrite,
            WriteGuard::CosForbidOverwrite,
            WriteGuard::CheckFirst,
        ] {
            let (custom, server) =
                client_with(Some(guard), vec![response(200, "", copy_xml)]).await;
            custom
                .copy_object()
                .bucket("b")
                .key("k")
                .copy_source("b/k")
                .if_match("\"expected\"")
                .copy_source_if_match("\"expected\"")
                .send()
                .await
                .unwrap();
            let reqs = server.await.unwrap();
            assert_eq!(
                header(&reqs[0], "if-match"),
                None,
                "custom guard {guard:?} must strip unsupported destination If-Match on CopyObject"
            );
        }
    }
}
