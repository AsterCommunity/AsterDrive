//! Stable step keys stored in a task's `steps_json`. Forge owns the step state
//! transitions (`set_task_step_*`) and the JSON snapshot.

pub(super) const TASK_STEP_WAITING: &str = "waiting";
pub(super) const TASK_STEP_PREPARE_SOURCES: &str = "prepare_sources";
pub(super) const TASK_STEP_BUILD_ARCHIVE: &str = "build_archive";
pub(super) const TASK_STEP_STORE_RESULT: &str = "store_result";
pub(super) const TASK_STEP_VALIDATE_SOURCE: &str = "validate_source";
pub(super) const TASK_STEP_DOWNLOAD_SOURCE: &str = "download_source";
pub(super) const TASK_STEP_VERIFY_SOURCE: &str = "verify_source";
pub(super) const TASK_STEP_EXTRACT_ARCHIVE: &str = "extract_archive";
pub(super) const TASK_STEP_IMPORT_RESULT: &str = "import_result";
pub(super) const TASK_STEP_SCAN_ARCHIVE: &str = "scan_archive";
pub(super) const TASK_STEP_PERSIST_MANIFEST: &str = "persist_manifest";
pub(super) const TASK_STEP_INSPECT_SOURCE: &str = "inspect_source";
pub(super) const TASK_STEP_RENDER_THUMBNAIL: &str = "render_thumbnail";
pub(super) const TASK_STEP_PERSIST_THUMBNAIL: &str = "persist_thumbnail";
pub(super) const TASK_STEP_EXTRACT_METADATA: &str = "extract_metadata";
pub(super) const TASK_STEP_PERSIST_METADATA: &str = "persist_metadata";
pub(super) const TASK_STEP_CLEANUP_OBJECTS: &str = "cleanup_objects";
pub(super) const TASK_STEP_PURGE_TRASH: &str = "purge_trash";
pub(super) const TASK_STEP_FOLDER_TREE: &str = "folder_tree";
pub(super) const TASK_STEP_SCAN_BLOBS: &str = "scan_blobs";
pub(super) const TASK_STEP_MIGRATE_BLOBS: &str = "migrate_blobs";
pub(super) const TASK_STEP_PURGE_FILES: &str = "purge_files";
pub(super) const TASK_STEP_CHECK_BLOBS: &str = "check_blobs";
pub(super) const TASK_STEP_RECONCILE_REFS: &str = "reconcile_refs";
pub(super) const TASK_STEP_FINISH: &str = "finish";
