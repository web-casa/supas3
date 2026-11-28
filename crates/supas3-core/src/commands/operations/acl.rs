use crate::error::Result;
use aws_sdk_s3::types::{ObjectCannedAcl, Permission};

pub(super) fn parse_object_canned_acl(value: &str) -> Result<ObjectCannedAcl> {
    match value {
        "private" => Ok(ObjectCannedAcl::Private),
        "public-read" => Ok(ObjectCannedAcl::PublicRead),
        "public-read-write" => Ok(ObjectCannedAcl::PublicReadWrite),
        "authenticated-read" => Ok(ObjectCannedAcl::AuthenticatedRead),
        "aws-exec-read" => Ok(ObjectCannedAcl::AwsExecRead),
        "bucket-owner-read" => Ok(ObjectCannedAcl::BucketOwnerRead),
        "bucket-owner-full-control" => Ok(ObjectCannedAcl::BucketOwnerFullControl),
        _ => Err(crate::error::AppError::ConfigError(format!(
            "Unsupported object ACL '{}'",
            value
        ))),
    }
}

pub(crate) fn classify_acl_error(error: &str) -> Option<(&'static str, &'static str)> {
    let normalized = error.to_ascii_lowercase();

    if normalized.contains("accesscontrollistnotsupported")
        || normalized.contains("acl is not supported")
        || normalized.contains("acls are not supported")
        || normalized.contains("bucket does not allow acls")
        || normalized.contains("the bucket does not allow acls")
        || normalized.contains("notimplemented")
        || normalized.contains("not implemented")
        || normalized.contains("methodnotallowed")
        || normalized.contains("method not allowed")
        || normalized.contains("xnotimplemented")
    {
        return Some((
            "unsupported",
            "ACL permissions are not supported for this bucket or provider. The bucket may use Object Ownership with ACLs disabled.",
        ));
    }

    if normalized.contains("accessdenied")
        || normalized.contains("access denied")
        || normalized.contains("forbidden")
        || normalized.contains("status code: 403")
        || normalized.contains(" 403")
    {
        return Some((
            "access_denied",
            "Your credentials do not allow viewing or changing ACL permissions for this object.",
        ));
    }

    None
}

pub(crate) fn s3_error_message<E: aws_sdk_s3::error::ProvideErrorMetadata>(
    error: &aws_sdk_s3::error::SdkError<E>,
) -> String {
    match error.as_service_error() {
        Some(service) => format!(
            "{}: {}",
            service.code().unwrap_or("S3Error"),
            service.message().unwrap_or("Request failed"),
        ),
        None => error.to_string(),
    }
}

pub(super) fn map_acl_error<E: aws_sdk_s3::error::ProvideErrorMetadata>(
    error: aws_sdk_s3::error::SdkError<E>,
) -> crate::error::AppError {
    let error_string = s3_error_message(&error);
    match classify_acl_error(&error_string) {
        // A refusal is not always about the credentials: the service's own
        // words say why, for example that the bucket blocks public access.
        Some(("access_denied", _)) => crate::error::AppError::S3Error(format!(
            "The service refused the change: {error_string}"
        )),
        Some((_, message)) => {
            crate::error::AppError::S3Error(format!("{message} ({error_string})"))
        }
        None => crate::error::AppError::S3Error(error_string),
    }
}

#[derive(Debug, Default)]
pub(crate) struct CopyAclHeaders {
    pub(crate) full_control: Vec<String>,
    pub(crate) read: Vec<String>,
    pub(crate) read_acp: Vec<String>,
    pub(crate) write_acp: Vec<String>,
}

impl CopyAclHeaders {
    pub(crate) fn joined(values: &[String]) -> Option<String> {
        (!values.is_empty()).then(|| values.join(", "))
    }
}

pub(super) fn quoted_acl_value(kind: &str, value: &str) -> Result<String> {
    if value.chars().any(|character| character.is_control()) {
        return Err(crate::error::AppError::InvalidContent(
            "Object ACL contains an invalid control character".to_string(),
        ));
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("{kind}=\"{escaped}\""))
}

fn acl_grantee_header(grantee: &aws_sdk_s3::types::Grantee) -> Result<String> {
    match grantee.r#type() {
        aws_sdk_s3::types::Type::CanonicalUser => grantee
            .id()
            .ok_or_else(|| {
                crate::error::AppError::InvalidContent(
                    "Object ACL canonical user is missing its ID".to_string(),
                )
            })
            .and_then(|value| quoted_acl_value("id", value)),
        aws_sdk_s3::types::Type::AmazonCustomerByEmail => grantee
            .email_address()
            .ok_or_else(|| {
                crate::error::AppError::InvalidContent(
                    "Object ACL email grantee is missing its address".to_string(),
                )
            })
            .and_then(|value| quoted_acl_value("emailAddress", value)),
        aws_sdk_s3::types::Type::Group => grantee
            .uri()
            .ok_or_else(|| {
                crate::error::AppError::InvalidContent(
                    "Object ACL group grantee is missing its URI".to_string(),
                )
            })
            .and_then(|value| quoted_acl_value("uri", value)),
        other => Err(crate::error::AppError::InvalidContent(format!(
            "Cannot safely preserve unsupported ACL grantee type '{}'",
            other.as_str()
        ))),
    }
}

pub(crate) fn copy_acl_headers(
    output: &aws_sdk_s3::operation::get_object_acl::GetObjectAclOutput,
) -> Result<CopyAclHeaders> {
    let mut headers = CopyAclHeaders::default();
    for grant in output.grants() {
        // A grant that cannot be read whole cannot be kept whole.
        let (Some(grantee), Some(permission)) = (grant.grantee(), grant.permission()) else {
            return Err(crate::error::AppError::InvalidContent(
                "Object ACL has a grant without a grantee or permission".to_string(),
            ));
        };
        let header = acl_grantee_header(grantee)?;

        match permission {
            Permission::FullControl => headers.full_control.push(header),
            Permission::Read => headers.read.push(header),
            Permission::ReadAcp => headers.read_acp.push(header),
            Permission::WriteAcp => headers.write_acp.push(header),
            other => {
                return Err(crate::error::AppError::InvalidContent(format!(
                    "Cannot safely preserve unsupported object ACL permission '{}'",
                    other.as_str()
                )))
            }
        }
    }
    Ok(headers)
}

/// The ACL a copy or a rewrite has to carry over. With `owner_without_id`
/// (IDrive e2), a single FULL_CONTROL grant to a canonical user without an
/// ID is that service's default ACL for new objects (measured: the owner's
/// ID is reported empty) and is not carried over: it names no one
/// who could be written back. Anything else is carried over grant by grant,
/// and an ACL that cannot be read whole is refused.
pub(crate) fn acl_to_preserve(
    output: &aws_sdk_s3::operation::get_object_acl::GetObjectAclOutput,
    owner_without_id: bool,
) -> Result<Option<CopyAclHeaders>> {
    if let ([grant], true) = (output.grants(), owner_without_id) {
        let default = grant.permission() == Some(&Permission::FullControl)
            && grant.grantee().is_some_and(|grantee| {
                grantee.r#type() == &aws_sdk_s3::types::Type::CanonicalUser
                    && grantee.id().is_none_or(str::is_empty)
                    && grantee.uri().is_none()
                    && grantee.email_address().is_none()
            });
        if default {
            return Ok(None);
        }
    }
    copy_acl_headers(output).map(Some)
}

pub(super) fn copy_source(bucket_name: &str, key: &str, version_id: Option<&str>) -> String {
    let base = format!("{}/{}", bucket_name, urlencoding::encode(key));
    match version_id {
        Some(version_id) => format!("{base}?versionId={}", urlencoding::encode(version_id)),
        None => base,
    }
}

pub(crate) fn encode_object_tags(tags: &[aws_sdk_s3::types::Tag]) -> Option<String> {
    (!tags.is_empty()).then(|| {
        tags.iter()
            .map(|tag| {
                format!(
                    "{}={}",
                    urlencoding::encode(tag.key()),
                    urlencoding::encode(tag.value())
                )
            })
            .collect::<Vec<_>>()
            .join("&")
    })
}
