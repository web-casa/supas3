pub mod client;
pub mod content_type;
pub(crate) mod guard;
pub use guard::{same_etag, WriteTraits};
pub mod listing;
pub mod multipart;
pub mod network;
pub mod versions;

pub use client::{
    format_size, get_bucket_region, list_buckets, BucketInfo, FolderContent, S3ClientManager,
    S3Object,
};
pub use content_type::{
    check_content_type, infer_content_type, validate_content_type, ContentTypeError,
};
pub use multipart::{
    plan_multipart_upload, MultipartPart, MultipartPlan, MultipartUploadGuard,
    MULTIPART_UPLOAD_THRESHOLD,
};
pub use network::{
    NetworkRuntime, NetworkSettings, NetworkSettingsSnapshot, ProxyMode, ValidatedCaBundle,
};
use std::sync::Arc;
use tokio::sync::RwLock;

pub type S3State = Arc<RwLock<S3ClientManager>>;
