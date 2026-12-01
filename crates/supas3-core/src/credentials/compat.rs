// SPDX-License-Identifier: AGPL-3.0-or-later
//! How a connection talks to a storage service that is S3-compatible but not
//! S3. Each setting exists because a provider was measured or documented to
//! differ; see `docs/COMPATIBILITY.md` in the development repository.

use serde::{Deserialize, Serialize};

/// The storage service behind a connection. It only selects defaults and the
/// hints the interface shows; behaviour comes from the other settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    /// Any other S3-compatible service.
    #[default]
    Generic,
    /// Alibaba Cloud OSS.
    Oss,
    /// Tencent Cloud COS.
    Cos,
    /// Huawei Cloud OBS.
    Obs,
    /// IDrive e2.
    IdriveE2,
    /// MinIO (self-hosted S3-compatible storage).
    Minio,
    /// Cloudflare R2.
    R2,
}

/// Where the bucket name goes in a request URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Addressing {
    /// `https://endpoint/bucket/key`. The default, as most self-hosted
    /// services need it.
    #[default]
    Path,
    /// `https://bucket.endpoint/key`. Required by OSS, COS and OBS.
    Virtual,
    /// `https://custom-domain/key`, bound to a single bucket
    /// (`compat.default_bucket`). Experimental: intended for Alibaba Cloud OSS
    /// bucket-bound custom domains.
    BucketDomain,
}

/// Which listing call to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListVersion {
    /// ListObjectsV2, paged with continuation tokens.
    #[default]
    V2,
    /// ListObjects, paged with markers, for services without V2.
    V1,
}

/// How the service is asked not to overwrite an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteGuard {
    /// Standard `If-None-Match` and `If-Match` headers.
    #[default]
    Conditional,
    /// OSS rejects the standard headers on uploads; it has
    /// `x-oss-forbid-overwrite` instead.
    OssForbidOverwrite,
    /// COS accepts the standard headers on uploads but ignores them; it has
    /// `x-cos-forbid-overwrite` instead.
    CosForbidOverwrite,
    /// The service has no usable header, so the client checks first and then
    /// writes. This is not atomic.
    CheckFirst,
    /// IDrive e2, measured: `If-None-Match` refuses an existing object on
    /// PutObject but is ignored on CopyObject and when completing a
    /// multipart upload; `If-Match` is refused even with the current ETag on
    /// encrypted buckets. New objects keep the header; everything else is
    /// checked first.
    IdriveE2,
}

impl WriteGuard {
    /// The provider header that atomically refuses to overwrite, if any.
    pub fn forbid_overwrite_header(self) -> Option<&'static str> {
        match self {
            Self::OssForbidOverwrite => Some("x-oss-forbid-overwrite"),
            Self::CosForbidOverwrite => Some("x-cos-forbid-overwrite"),
            Self::Conditional | Self::CheckFirst | Self::IdriveE2 => None,
        }
    }

    /// Whether `If-Match` on a write is honoured. Where it is not, the caller
    /// compares the current ETag itself before writing.
    pub fn honours_if_match_on_write(self) -> bool {
        matches!(self, Self::Conditional)
    }
}

/// Compatibility settings of a custom-endpoint connection. Connections saved
/// before these settings existed load with the defaults, which reproduce the
/// previous behaviour.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Compatibility {
    pub provider: Provider,
    pub addressing: Addressing,
    pub list_version: ListVersion,
    pub write_guard: WriteGuard,
    /// Bucket to open when the credentials may not list buckets.
    pub default_bucket: Option<String>,
    /// Prefix to open inside `default_bucket`.
    pub default_prefix: Option<String>,
}

impl Compatibility {
    /// The settings a provider needs. OSS and COS values were measured against
    /// real buckets; OBS follows Huawei's documentation and is untested.
    pub fn preset(provider: Provider) -> Self {
        let (addressing, list_version, write_guard) = match provider {
            Provider::Generic => (Addressing::Path, ListVersion::V2, WriteGuard::Conditional),
            Provider::Oss => (
                Addressing::Virtual,
                ListVersion::V2,
                WriteGuard::OssForbidOverwrite,
            ),
            Provider::Cos => (
                Addressing::Virtual,
                ListVersion::V2,
                WriteGuard::CosForbidOverwrite,
            ),
            Provider::Obs => (Addressing::Virtual, ListVersion::V1, WriteGuard::CheckFirst),
            Provider::IdriveE2 => (Addressing::Path, ListVersion::V2, WriteGuard::IdriveE2),
            // Measured on MinIO RELEASE.2025-04-22T22-12-26Z: PutObject enforces
            // If-None-Match and If-Match, CompleteMultipartUpload enforces
            // If-None-Match, GetObject enforces If-Match, while CopyObject and
            // DeleteObject ignore conditional headers. WriteGuard::Conditional
            // keeps standard headers on the wire and runs before_write checks on
            // Copy/CompleteMultipart/Delete/If-Match writes, remaining safe across
            // both recent and older MinIO releases.
            Provider::Minio => (Addressing::Path, ListVersion::V2, WriteGuard::Conditional),
            // Measured on Cloudflare R2: PutObject enforces If-None-Match and
            // If-Match, CompleteMultipartUpload enforces If-None-Match, GetObject
            // enforces If-Match, while CopyObject and DeleteObject ignore
            // conditional headers. Matches WriteGuard::Conditional semantics.
            Provider::R2 => (Addressing::Path, ListVersion::V2, WriteGuard::Conditional),
        };
        Self {
            provider,
            addressing,
            list_version,
            write_guard,
            default_bucket: None,
            default_prefix: None,
        }
    }

    /// Whether a provider has been verified against a real bucket.
    pub fn is_verified(provider: Provider) -> bool {
        !matches!(provider, Provider::Obs)
    }

    /// Returns the single bound bucket when using [`Addressing::BucketDomain`].
    pub fn bound_bucket(&self) -> Option<&str> {
        (self.addressing == Addressing::BucketDomain)
            .then_some(self.default_bucket.as_deref())
            .flatten()
            .map(str::trim)
            .filter(|bucket| !bucket.is_empty())
    }

    /// Validates compatibility invariants for the given custom endpoint URL.
    pub fn validate_for_endpoint(&self, endpoint_url: Option<&str>) -> Result<(), String> {
        normalize_default_prefix(self.default_prefix.as_deref())?;
        if self.addressing != Addressing::BucketDomain {
            return Ok(());
        }
        let endpoint = endpoint_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "Bucket-bound custom domain requires an explicit endpoint URL.".to_string()
            })?;
        validate_bucket_domain_endpoint(endpoint)?;
        let bucket = self
            .bound_bucket()
            .ok_or_else(|| "Bucket-bound custom domain requires a bucket name.".to_string())?;
        if bucket.contains('/')
            || bucket.contains('?')
            || bucket.contains('#')
            || bucket.chars().any(char::is_whitespace)
        {
            return Err(
                "Bound bucket name cannot contain slashes, query characters, or whitespace."
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Normalizes and validates [`Self::default_prefix`] in place.
    pub fn normalize_default_prefix_in_place(&mut self) -> Result<(), String> {
        self.default_prefix = normalize_default_prefix(self.default_prefix.as_deref())?;
        Ok(())
    }
}

/// Maximum UTF-8 byte length permitted for [`Compatibility::default_prefix`].
pub const MAX_DEFAULT_PREFIX_BYTES: usize = 1024;

/// Normalizes and validates an optional default bucket prefix:
/// - trims whitespace and leading `/` separators;
/// - rejects control characters, `..` path segments, and values longer than 1024 bytes;
/// - ensures a trailing `/` when non-empty.
pub fn normalize_default_prefix(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().any(char::is_control) {
        return Err("Default prefix cannot contain control characters.".to_string());
    }
    let stripped = trimmed.trim_start_matches('/');
    if stripped.is_empty() {
        return Ok(None);
    }
    if stripped.split('/').any(|segment| segment == "..") {
        return Err("Default prefix cannot contain '..' path segments.".to_string());
    }
    let normalized = if stripped.ends_with('/') {
        stripped.to_string()
    } else {
        format!("{stripped}/")
    };
    if normalized.len() > MAX_DEFAULT_PREFIX_BYTES {
        return Err(format!(
            "Default prefix must be at most {MAX_DEFAULT_PREFIX_BYTES} bytes."
        ));
    }
    Ok(Some(normalized))
}

/// Validates and normalizes an [`Addressing::BucketDomain`] endpoint URL.
///
/// Only `http`/`https` origins (`scheme://host[:port]`, optional single trailing `/`)
/// are accepted; custom base paths, credentials, queries, and fragments are rejected
/// to avoid leading-segment stripping ambiguity.
pub fn validate_bucket_domain_endpoint(endpoint_url: &str) -> Result<String, String> {
    let trimmed = endpoint_url.trim();
    if trimmed.is_empty() {
        return Err("Enter the bucket-bound custom domain endpoint.".to_string());
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme)
        .map_err(|_| "Custom domain endpoint is not a valid URL.".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Custom domain endpoint must use http or https.".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Custom domain endpoint cannot contain credentials.".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Custom domain endpoint cannot contain a query or fragment.".to_string());
    }
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return Err("Custom domain endpoint must include a host name.".to_string());
    };
    if !matches!(parsed.path(), "" | "/") {
        return Err(
            "Bucket-bound custom domain endpoint cannot include a base path (use only scheme://host[:port])."
                .to_string(),
        );
    }
    let mut origin = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        origin.push_str(&format!(":{port}"));
    }
    Ok(origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_missing_from_older_profiles_keep_the_previous_behaviour() {
        let loaded: Compatibility = serde_json::from_str("{}").unwrap();
        assert_eq!(loaded, Compatibility::default());
        assert_eq!(loaded.addressing, Addressing::Path);
        assert_eq!(loaded.list_version, ListVersion::V2);
        assert_eq!(loaded.write_guard, WriteGuard::Conditional);
    }

    #[test]
    fn presets_match_what_each_provider_needs() {
        let oss = Compatibility::preset(Provider::Oss);
        assert_eq!(oss.addressing, Addressing::Virtual);
        assert_eq!(
            oss.write_guard.forbid_overwrite_header(),
            Some("x-oss-forbid-overwrite")
        );

        let cos = Compatibility::preset(Provider::Cos);
        assert_eq!(cos.addressing, Addressing::Virtual);
        assert_eq!(
            cos.write_guard.forbid_overwrite_header(),
            Some("x-cos-forbid-overwrite")
        );

        let obs = Compatibility::preset(Provider::Obs);
        assert_eq!(obs.list_version, ListVersion::V1);
        assert_eq!(obs.write_guard.forbid_overwrite_header(), None);
        assert!(!obs.write_guard.honours_if_match_on_write());
        assert!(!Compatibility::is_verified(Provider::Obs));

        let e2 = Compatibility::preset(Provider::IdriveE2);
        assert_eq!(e2.write_guard, WriteGuard::IdriveE2);
        assert!(!e2.write_guard.honours_if_match_on_write());
        assert!(Compatibility::is_verified(Provider::IdriveE2));

        let minio = Compatibility::preset(Provider::Minio);
        assert_eq!(minio.addressing, Addressing::Path);
        assert_eq!(minio.list_version, ListVersion::V2);
        assert_eq!(minio.write_guard, WriteGuard::Conditional);
        assert!(Compatibility::is_verified(Provider::Minio));

        let r2 = Compatibility::preset(Provider::R2);
        assert_eq!(r2.addressing, Addressing::Path);
        assert_eq!(r2.list_version, ListVersion::V2);
        assert_eq!(r2.write_guard, WriteGuard::Conditional);
        assert!(Compatibility::is_verified(Provider::R2));

        assert_eq!(
            Compatibility::preset(Provider::Generic),
            Compatibility::default()
        );
    }

    #[test]
    fn default_prefix_normalizes_and_rejects_unsafe_values() {
        assert_eq!(normalize_default_prefix(None).unwrap(), None);
        assert_eq!(normalize_default_prefix(Some("   ")).unwrap(), None);
        assert_eq!(normalize_default_prefix(Some("///")).unwrap(), None);
        assert_eq!(
            normalize_default_prefix(Some("/team/reports")).unwrap(),
            Some("team/reports/".into())
        );
        assert_eq!(
            normalize_default_prefix(Some("2026/")).unwrap(),
            Some("2026/".into())
        );
        assert!(normalize_default_prefix(Some("a/../b")).is_err());
        assert!(normalize_default_prefix(Some("bad\0prefix")).is_err());
        let too_long = "a".repeat(MAX_DEFAULT_PREFIX_BYTES + 1);
        assert!(normalize_default_prefix(Some(&too_long)).is_err());
    }

    #[test]
    fn settings_round_trip_through_json_with_stable_names() {
        let json = serde_json::to_value(Compatibility::preset(Provider::Oss)).unwrap();
        assert_eq!(json["provider"], "oss");
        assert_eq!(json["addressing"], "virtual");
        assert_eq!(json["write_guard"], "oss_forbid_overwrite");
        let back: Compatibility = serde_json::from_value(json).unwrap();
        assert_eq!(back, Compatibility::preset(Provider::Oss));

        let minio_json = serde_json::to_value(Compatibility::preset(Provider::Minio)).unwrap();
        assert_eq!(minio_json["provider"], "minio");
        assert_eq!(minio_json["addressing"], "path");
        assert_eq!(minio_json["write_guard"], "conditional");
        let minio_back: Compatibility = serde_json::from_value(minio_json).unwrap();
        assert_eq!(minio_back, Compatibility::preset(Provider::Minio));

        let r2_json = serde_json::to_value(Compatibility::preset(Provider::R2)).unwrap();
        assert_eq!(r2_json["provider"], "r2");
        assert_eq!(r2_json["addressing"], "path");
        assert_eq!(r2_json["write_guard"], "conditional");
        let r2_back: Compatibility = serde_json::from_value(r2_json).unwrap();
        assert_eq!(r2_back, Compatibility::preset(Provider::R2));

        let mut bound = Compatibility::preset(Provider::Oss);
        bound.addressing = Addressing::BucketDomain;
        bound.default_bucket = Some("photos.example".into());
        let bound_json = serde_json::to_value(&bound).unwrap();
        assert_eq!(bound_json["addressing"], "bucket_domain");
        assert_eq!(
            serde_json::from_value::<Compatibility>(bound_json).unwrap(),
            bound
        );
    }

    #[test]
    fn bucket_domain_validation_rejects_paths_schemes_and_missing_bucket() {
        assert_eq!(
            validate_bucket_domain_endpoint("cdn.example.com/").unwrap(),
            "https://cdn.example.com"
        );
        assert_eq!(
            validate_bucket_domain_endpoint("http://127.0.0.1:9000/").unwrap(),
            "http://127.0.0.1:9000"
        );
        assert!(validate_bucket_domain_endpoint("https://cdn.example.com/oss").is_err());
        assert!(validate_bucket_domain_endpoint("ftp://cdn.example.com").is_err());
        assert!(validate_bucket_domain_endpoint("https://user:pass@cdn.example.com").is_err());
        assert!(validate_bucket_domain_endpoint("https://cdn.example.com?a=1").is_err());

        let mut compat = Compatibility::preset(Provider::Oss);
        compat.addressing = Addressing::BucketDomain;
        assert!(compat
            .validate_for_endpoint(Some("https://cdn.example.com"))
            .is_err());
        compat.default_bucket = Some("my-bucket".into());
        assert!(compat
            .validate_for_endpoint(Some("https://cdn.example.com/"))
            .is_ok());
        assert!(compat
            .validate_for_endpoint(Some("https://cdn.example.com/subpath"))
            .is_err());
        compat.default_bucket = Some("bad/bucket".into());
        assert!(compat
            .validate_for_endpoint(Some("https://cdn.example.com"))
            .is_err());
    }
}
