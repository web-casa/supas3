// SPDX-License-Identifier: AGPL-3.0-or-later
//! Raw HTTP response capture and strict XML / header whitelist inspection.

use aws_sdk_s3::config::interceptors::AfterDeserializationInterceptorContextRef;
use aws_sdk_s3::config::{ConfigBag, Intercept, RuntimeComponents};
use aws_sdk_s3::error::BoxError;
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Raw response capture & strict XML whitelist inspector (fixes Codex P1-3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct CapturedResponse {
    status: u16,
    /// `(lowercase_header_name, utf8_value_or_none_if_non_utf8)` captured via `iter_bytes()`.
    headers: Vec<(String, Option<String>)>,
    body: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub(super) struct RawResponseCapture {
    slot: Arc<Mutex<Option<CapturedResponse>>>,
}

impl RawResponseCapture {
    pub(super) fn new() -> (Self, Arc<Mutex<Option<CapturedResponse>>>) {
        let slot = Arc::new(Mutex::new(None));
        (Self { slot: slot.clone() }, slot)
    }
}

impl Intercept for RawResponseCapture {
    fn name(&self) -> &'static str {
        "supas3-bucket-config-raw-capture"
    }

    fn read_after_deserialization(
        &self,
        context: &AfterDeserializationInterceptorContextRef<'_>,
        _runtime_components: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> std::result::Result<(), BoxError> {
        let response = context.response();
        let captured = CapturedResponse {
            status: response.status().as_u16(),
            headers: response
                .headers()
                .iter_bytes()
                .map(|(k, v)| {
                    (
                        k.to_ascii_lowercase(),
                        std::str::from_utf8(v).ok().map(str::to_string),
                    )
                })
                .collect(),
            body: response.body().bytes().map(|b| b.to_vec()),
        };
        let mut guard = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(captured);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum XmlConfigKind {
    Cors,
    Lifecycle,
    Encryption,
    PublicAccessBlock,
    ObjectLockConfiguration,
    ObjectRetention,
    ObjectLegalHold,
}

pub(super) fn inspect_response_headers(
    headers: &[(String, Option<String>)],
    kind: XmlConfigKind,
) -> std::result::Result<(), String> {
    for (name, val) in headers {
        if !name.starts_with("x-amz-") {
            continue;
        }
        if val.is_none() {
            return Err(format!(
                "Response contains non-UTF-8 S3 configuration header '{name}'"
            ));
        }
        let allowed = matches!(
            name.as_str(),
            "x-amz-request-id"
                | "x-amz-id-2"
                | "x-amz-bucket-region"
                | "x-amz-trace-id"
                | "x-amz-date"
                | "x-amz-version-id"
                | "x-amz-expected-bucket-owner"
                | "x-amz-server-side-encryption"
                | "x-amz-content-sha256"
                | "x-amz-request-charged"
        ) || name.starts_with("x-amz-checksum-")
            || name.starts_with("x-amz-cf-")
            || name.starts_with("x-amz-server-side-encryption-")
            || (matches!(kind, XmlConfigKind::Lifecycle)
                && name == "x-amz-transition-default-minimum-object-size");
        if !allowed {
            return Err(format!(
                "Response contains unrecognized S3 configuration header '{name}'"
            ));
        }
    }
    Ok(())
}

fn is_allowed_xml_path(kind: XmlConfigKind, path: &[&str]) -> bool {
    match kind {
        XmlConfigKind::Cors => matches!(
            path,
            ["CORSConfiguration"]
                | ["CORSConfiguration", "CORSRule"]
                | ["CORSConfiguration", "CORSRule", "ID"]
                | ["CORSConfiguration", "CORSRule", "AllowedOrigin"]
                | ["CORSConfiguration", "CORSRule", "AllowedMethod"]
                | ["CORSConfiguration", "CORSRule", "AllowedHeader"]
                | ["CORSConfiguration", "CORSRule", "ExposeHeader"]
                | ["CORSConfiguration", "CORSRule", "MaxAgeSeconds"]
        ),
        XmlConfigKind::Lifecycle => matches!(
            path,
            ["LifecycleConfiguration"]
                | ["LifecycleConfiguration", "Rule"]
                | ["LifecycleConfiguration", "Rule", "ID"]
                | ["LifecycleConfiguration", "Rule", "Prefix"]
                | ["LifecycleConfiguration", "Rule", "Status"]
                | ["LifecycleConfiguration", "Rule", "Filter"]
                | ["LifecycleConfiguration", "Rule", "Filter", "Prefix"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "ObjectSizeGreaterThan"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "ObjectSizeLessThan"
                ]
                | ["LifecycleConfiguration", "Rule", "Filter", "Tag"]
                | ["LifecycleConfiguration", "Rule", "Filter", "Tag", "Key"]
                | ["LifecycleConfiguration", "Rule", "Filter", "Tag", "Value"]
                | ["LifecycleConfiguration", "Rule", "Filter", "And"]
                | ["LifecycleConfiguration", "Rule", "Filter", "And", "Prefix"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "And",
                    "ObjectSizeGreaterThan"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "And",
                    "ObjectSizeLessThan"
                ]
                | ["LifecycleConfiguration", "Rule", "Filter", "And", "Tag"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "And",
                    "Tag",
                    "Key"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "And",
                    "Tag",
                    "Value"
                ]
                | ["LifecycleConfiguration", "Rule", "Expiration"]
                | ["LifecycleConfiguration", "Rule", "Expiration", "Date"]
                | ["LifecycleConfiguration", "Rule", "Expiration", "Days"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Expiration",
                    "ExpiredObjectDeleteMarker"
                ]
                | ["LifecycleConfiguration", "Rule", "Transition"]
                | ["LifecycleConfiguration", "Rule", "Transition", "Date"]
                | ["LifecycleConfiguration", "Rule", "Transition", "Days"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Transition",
                    "StorageClass"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition",
                    "NoncurrentDays"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition",
                    "NewerNoncurrentVersions"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition",
                    "StorageClass"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionExpiration"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionExpiration",
                    "NoncurrentDays"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionExpiration",
                    "NewerNoncurrentVersions"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "AbortIncompleteMultipartUpload"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "AbortIncompleteMultipartUpload",
                    "DaysAfterInitiation"
                ]
        ),
        // Intentionally excludes `<BlockedEncryptionTypes>` so buckets using it
        // degrade safely to ReadOnly rather than silently dropping it on save.
        XmlConfigKind::Encryption => matches!(
            path,
            ["ServerSideEncryptionConfiguration"]
                | ["ServerSideEncryptionConfiguration", "Rule"]
                | [
                    "ServerSideEncryptionConfiguration",
                    "Rule",
                    "ApplyServerSideEncryptionByDefault"
                ]
                | [
                    "ServerSideEncryptionConfiguration",
                    "Rule",
                    "ApplyServerSideEncryptionByDefault",
                    "SSEAlgorithm"
                ]
                | [
                    "ServerSideEncryptionConfiguration",
                    "Rule",
                    "ApplyServerSideEncryptionByDefault",
                    "KMSMasterKeyID"
                ]
                | [
                    "ServerSideEncryptionConfiguration",
                    "Rule",
                    "BucketKeyEnabled"
                ]
        ),
        XmlConfigKind::PublicAccessBlock => matches!(
            path,
            ["PublicAccessBlockConfiguration"]
                | ["PublicAccessBlockConfiguration", "BlockPublicAcls"]
                | ["PublicAccessBlockConfiguration", "IgnorePublicAcls"]
                | ["PublicAccessBlockConfiguration", "BlockPublicPolicy"]
                | ["PublicAccessBlockConfiguration", "RestrictPublicBuckets"]
        ),
        // Intentionally excludes `<DefaultEventHold>` so unmodeled event-hold
        // rules degrade safely to ReadOnly.
        XmlConfigKind::ObjectLockConfiguration => matches!(
            path,
            ["ObjectLockConfiguration"]
                | ["ObjectLockConfiguration", "ObjectLockEnabled"]
                | ["ObjectLockConfiguration", "Rule"]
                | ["ObjectLockConfiguration", "Rule", "DefaultRetention"]
                | [
                    "ObjectLockConfiguration",
                    "Rule",
                    "DefaultRetention",
                    "Mode"
                ]
                | [
                    "ObjectLockConfiguration",
                    "Rule",
                    "DefaultRetention",
                    "Days"
                ]
                | [
                    "ObjectLockConfiguration",
                    "Rule",
                    "DefaultRetention",
                    "Years"
                ]
        ),
        // Intentionally excludes `<EventHold>` and `<EventHoldDuration>`.
        XmlConfigKind::ObjectRetention => matches!(
            path,
            ["Retention"] | ["Retention", "Mode"] | ["Retention", "RetainUntilDate"]
        ),
        XmlConfigKind::ObjectLegalHold => {
            matches!(path, ["LegalHold"] | ["LegalHold", "Status"])
        }
    }
}

fn is_repeatable_xml_path(kind: XmlConfigKind, path: &[&str]) -> bool {
    match kind {
        XmlConfigKind::Cors => matches!(
            path,
            ["CORSConfiguration", "CORSRule"]
                | ["CORSConfiguration", "CORSRule", "AllowedOrigin"]
                | ["CORSConfiguration", "CORSRule", "AllowedMethod"]
                | ["CORSConfiguration", "CORSRule", "AllowedHeader"]
                | ["CORSConfiguration", "CORSRule", "ExposeHeader"]
        ),
        XmlConfigKind::Lifecycle => matches!(
            path,
            ["LifecycleConfiguration", "Rule"]
                | ["LifecycleConfiguration", "Rule", "Transition"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition"
                ]
                | ["LifecycleConfiguration", "Rule", "Filter", "And", "Tag"]
        ),
        XmlConfigKind::Encryption => {
            matches!(path, ["ServerSideEncryptionConfiguration", "Rule"])
        }
        XmlConfigKind::PublicAccessBlock
        | XmlConfigKind::ObjectLockConfiguration
        | XmlConfigKind::ObjectRetention
        | XmlConfigKind::ObjectLegalHold => false,
    }
}

fn is_container_xml_path(kind: XmlConfigKind, path: &[&str]) -> bool {
    match kind {
        XmlConfigKind::Cors => matches!(
            path,
            ["CORSConfiguration"] | ["CORSConfiguration", "CORSRule"]
        ),
        XmlConfigKind::Lifecycle => matches!(
            path,
            ["LifecycleConfiguration"]
                | ["LifecycleConfiguration", "Rule"]
                | ["LifecycleConfiguration", "Rule", "Filter"]
                | ["LifecycleConfiguration", "Rule", "Filter", "Tag"]
                | ["LifecycleConfiguration", "Rule", "Filter", "And"]
                | ["LifecycleConfiguration", "Rule", "Filter", "And", "Tag"]
                | ["LifecycleConfiguration", "Rule", "Expiration"]
                | ["LifecycleConfiguration", "Rule", "Transition"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionExpiration"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "AbortIncompleteMultipartUpload"
                ]
        ),
        XmlConfigKind::Encryption => matches!(
            path,
            ["ServerSideEncryptionConfiguration"]
                | ["ServerSideEncryptionConfiguration", "Rule"]
                | [
                    "ServerSideEncryptionConfiguration",
                    "Rule",
                    "ApplyServerSideEncryptionByDefault"
                ]
        ),
        XmlConfigKind::PublicAccessBlock => matches!(path, ["PublicAccessBlockConfiguration"]),
        XmlConfigKind::ObjectLockConfiguration => matches!(
            path,
            ["ObjectLockConfiguration"]
                | ["ObjectLockConfiguration", "Rule"]
                | ["ObjectLockConfiguration", "Rule", "DefaultRetention"]
        ),
        XmlConfigKind::ObjectRetention => matches!(path, ["Retention"]),
        XmlConfigKind::ObjectLegalHold => matches!(path, ["LegalHold"]),
    }
}

/// Strictly inspects raw S3 XML before trusting SDK deserialization.
/// Rejects unknown elements, duplicate singleton elements, unexpected attributes,
/// CDATA sections, XML comments, non-prologue processing instructions, DOCTYPE
/// declarations, mixed text in containers, or malformed nesting so provider
/// extensions or SDK parser quirks can never silently corrupt or widen rules on save.
pub(super) fn inspect_raw_xml(xml: &str, kind: XmlConfigKind) -> std::result::Result<(), String> {
    let s = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<String> = Vec::new();
    let mut seen_children: Vec<std::collections::HashSet<String>> = Vec::new();
    let mut saw_root = false;
    let mut saw_xml_decl = false;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            let text = &s[start..i];
            if !text.trim().is_empty() {
                if stack.is_empty() {
                    return Err("Unexpected text outside XML root element".to_string());
                }
                let path_refs: Vec<&str> = stack.iter().map(String::as_str).collect();
                if is_container_xml_path(kind, &path_refs) {
                    return Err(format!(
                        "Unexpected text inside XML container element '<{}>'",
                        path_refs.join("/")
                    ));
                }
            }
            continue;
        }

        // Starts with '<'
        let rest = &s[i..];
        if rest.starts_with("<!--") {
            return Err(
                "XML contains comments that cannot be preserved or parsed losslessly by the SDK"
                    .to_string(),
            );
        }
        if rest.starts_with("<![CDATA[") {
            return Err(
                "XML contains CDATA section that the SDK parser does not deserialize losslessly"
                    .to_string(),
            );
        }
        if rest.starts_with("<?") {
            let Some(end) = rest.find("?>") else {
                return Err("Unterminated XML processing instruction".to_string());
            };
            let pi = &rest[2..end];
            let target = pi.split_whitespace().next().unwrap_or("");
            // XML 1.0 §2.8: only a single lowercase `<?xml ...?>` declaration at the
            // very start of the document is valid; uppercase or mid-document PIs are
            // ignored/truncated by `aws-smithy-xml`.
            if target != "xml" || saw_root || !stack.is_empty() || saw_xml_decl {
                return Err(format!(
                    "Unsupported XML processing instruction '<?{target}'"
                ));
            }
            saw_xml_decl = true;
            i += end + 2;
            continue;
        }
        if rest.starts_with("<!") {
            return Err("Unsupported XML declaration (e.g. DOCTYPE)".to_string());
        }

        if rest.starts_with("</") {
            let Some(close_rel) = rest.find('>') else {
                return Err("Unterminated closing XML tag".to_string());
            };
            let name = rest[2..close_rel].trim();
            let Some(expected) = stack.pop() else {
                return Err(format!("Unexpected closing tag '</{name}>'"));
            };
            seen_children.pop();
            if expected != name {
                return Err(format!(
                    "Mismatched closing tag '</{name}>' (expected '</{expected}>')"
                ));
            }
            i += close_rel + 1;
            continue;
        }

        // Parse opening or self-closing tag respecting quoted attribute values.
        let mut cursor = i + 1;
        let mut quote: Option<u8> = None;
        let mut close_pos = None;
        while cursor < bytes.len() {
            let b = bytes[cursor];
            match quote {
                Some(q) => {
                    if b == q {
                        quote = None;
                    }
                }
                None => {
                    if b == b'"' || b == b'\'' {
                        quote = Some(b);
                    } else if b == b'>' {
                        close_pos = Some(cursor);
                        break;
                    }
                }
            }
            cursor += 1;
        }
        let Some(end_idx) = close_pos else {
            return Err("Unterminated XML start tag".to_string());
        };

        let inner = s[i + 1..end_idx].trim();
        let (tag_body, self_closing) = match inner.strip_suffix('/') {
            Some(stripped) => (stripped.trim_end(), true),
            None => (inner, false),
        };
        if tag_body.is_empty() {
            return Err("Empty XML tag".to_string());
        }

        let name_end = tag_body
            .find(|c: char| c.is_whitespace())
            .unwrap_or(tag_body.len());
        let elem_name = &tag_body[..name_end];
        let attrs_raw = tag_body[name_end..].trim();

        if stack.is_empty() {
            if saw_root {
                return Err("Multiple XML root elements".to_string());
            }
            saw_root = true;
        }

        stack.push(elem_name.to_string());
        let path_refs: Vec<&str> = stack.iter().map(String::as_str).collect();
        if !is_allowed_xml_path(kind, &path_refs) {
            return Err(format!(
                "Unrecognized XML element '<{}>' (SDK would silently drop it on save)",
                path_refs.join("/")
            ));
        }

        // Reject duplicate singleton elements (aws-sdk-s3 overwrites earlier siblings via last-write-wins).
        if let Some(parent_seen) = seen_children.last_mut() {
            if !is_repeatable_xml_path(kind, &path_refs)
                && !parent_seen.insert(elem_name.to_string())
            {
                return Err(format!(
                    "Duplicate singleton XML element '<{}>' (SDK would silently discard earlier value)",
                    path_refs.join("/")
                ));
            }
        }

        // Inspect attributes: only `xmlns` / `xmlns:*` on the root element are accepted.
        if !attrs_raw.is_empty() {
            let is_root = stack.len() == 1;
            inspect_xml_attributes(attrs_raw, &path_refs, is_root)?;
        }

        if self_closing {
            stack.pop();
        } else {
            seen_children.push(std::collections::HashSet::new());
        }
        i = end_idx + 1;
    }

    if !stack.is_empty() {
        return Err(format!("Unclosed XML element '<{}>'", stack.join("/")));
    }
    if !saw_root {
        return Err("Empty XML response body".to_string());
    }
    Ok(())
}

fn inspect_xml_attributes(
    attrs: &str,
    path: &[&str],
    is_root: bool,
) -> std::result::Result<(), String> {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let attr_name = &attrs[name_start..i];
        if attr_name.is_empty() {
            return Err(format!("Malformed XML attribute on '<{}>'", path.join("/")));
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(format!(
                "Malformed XML attribute '{attr_name}' on '<{}>'",
                path.join("/")
            ));
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            return Err(format!(
                "Unquoted XML attribute '{attr_name}' on '<{}>'",
                path.join("/")
            ));
        }
        let q = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != q {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(format!(
                "Unterminated value for XML attribute '{attr_name}' on '<{}>'",
                path.join("/")
            ));
        }
        let _val = &attrs[val_start..i];
        i += 1;

        let allowed_xmlns = is_root && (attr_name == "xmlns" || attr_name.starts_with("xmlns:"));
        if !allowed_xmlns {
            return Err(format!(
                "Unrecognized XML attribute '@{attr_name}' on '<{}>' (SDK would drop it on save)",
                path.join("/")
            ));
        }
    }
    Ok(())
}

pub(super) fn verify_captured_response(
    slot: &Arc<Mutex<Option<CapturedResponse>>>,
    kind: XmlConfigKind,
) -> std::result::Result<String, (String, String)> {
    let captured = slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let Some(captured) = captured else {
        return Err((
            String::new(),
            "Raw HTTP response could not be captured for lossless verification.".to_string(),
        ));
    };
    let Some(body_bytes) = captured.body else {
        return Err((
            String::new(),
            format!(
                "Raw HTTP {} response body was not buffered in memory and cannot be verified losslessly.",
                captured.status
            ),
        ));
    };
    let raw_xml = match String::from_utf8(body_bytes) {
        Ok(text) => text,
        Err(_) => {
            return Err((
                "<binary or non-UTF-8 response body>".to_string(),
                "Response body is not valid UTF-8 XML and cannot be edited safely.".to_string(),
            ));
        }
    };
    if let Err(reason) = inspect_response_headers(&captured.headers, kind) {
        return Err((raw_xml, reason));
    }
    if let Err(reason) = inspect_raw_xml(&raw_xml, kind) {
        return Err((raw_xml, reason));
    }
    Ok(raw_xml)
}
