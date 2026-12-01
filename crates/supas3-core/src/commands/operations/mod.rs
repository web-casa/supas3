mod acl;
mod batch_properties;
mod client;
mod copy_move;
mod crud;
mod permissions;
mod properties;
mod restore;
mod tags;

pub use batch_properties::{
    batch_update_object_properties, BatchItemFailure, BatchPropertyEdit, BatchPropertyOutcome,
    MetadataBatchEdit, TagBatchMode, MAX_BATCH_PROPERTY_OBJECTS,
};
pub use copy_move::{copy_object, copy_object_replacing, move_object};
pub use crud::{delete_object, delete_objects, delete_prefix, get_object, put_object};
pub use permissions::{
    get_object_permissions, set_object_permissions, ObjectAclGrant, ObjectPermissions,
    SetObjectPermissionsResult,
};
pub(crate) use properties::{
    classify_archive_read_error, ensure_head_object_readable_for_read,
    storage_class_may_be_archived,
};
pub use properties::{
    classify_archive_state, classify_archive_state_now, get_object_metadata,
    normalize_storage_class, set_object_content_type, set_object_metadata,
    set_object_storage_class, validate_storage_class, ArchiveState, ObjectMetadata, SeenProperties,
};
pub use restore::{
    restore_archived_object, restore_constraints, RestoreConstraints, RestoreObjectOutcome,
    RestoreOutcomeStatus, RestoreTier,
};
pub use tags::{
    delete_object_tags, get_object_tags, put_object_tags, validate_object_tags, ObjectTag,
    ObjectTags, MAX_OBJECT_TAGS, MAX_TAG_KEY_CHARS, MAX_TAG_VALUE_CHARS,
};

pub(crate) use acl::{
    acl_to_preserve, classify_acl_error, classify_s3_feature_error, copy_source,
    encode_object_tags, s3_error_message, CopyAclHeaders, S3FeatureErrorKind,
};
pub(crate) use copy_move::delete_copied_source;

pub(super) use client::validate_operation_profile;
pub(super) use properties::save_object_text;

#[cfg(test)]
use acl::quoted_acl_value;
#[cfg(test)]
use copy_move::{
    copy_object_from_head, copy_object_with_profile, move_object_with_profile,
    multipart_copy_content_type, validate_folder_target,
};
#[cfg(test)]
use crud::{delete_objects_with_profile, put_object_with_profile};

#[cfg(test)]
#[path = "tests/folder_creation_tests.rs"]
mod folder_creation_tests;
#[cfg(test)]
#[path = "tests/large_copy_tests.rs"]
mod large_copy_tests;
#[cfg(test)]
#[path = "tests/move_profile_tests.rs"]
mod move_profile_tests;
#[cfg(test)]
#[path = "tests/operation_profile_tests.rs"]
mod operation_profile_tests;
#[cfg(test)]
#[path = "tests/partial_delete_tests.rs"]
mod partial_delete_tests;
#[cfg(test)]
#[path = "tests/core_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "tests/text_save_tests.rs"]
mod text_save_tests;
