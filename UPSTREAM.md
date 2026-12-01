# Upstream

The storage and transfer backend in `crates/supas3-core` is derived from Brows3.

| | |
|---|---|
| Repository | https://github.com/rgcsekaraa/brows3 |
| Baseline commit | `24b02bd0aea2bf2bbfb6ecb0b02cc35586700cd8` (v0.2.46, 2026-09-25) |
| License | MIT, see [LICENSES/Brows3-MIT.txt](LICENSES/Brows3-MIT.txt) |
| Imported | `src-tauri/src/` → `crates/supas3-core/src/` |
| Not imported | The Next.js frontend, Tauri configuration, icons, build script and release tooling |

The import is a one-time copy. Upstream fixes are ported by hand when needed.

## Changes from upstream

- Tauri is removed. `src/host.rs` supplies small stand-ins for the Tauri types the backend used (`State`, `AppHandle`, `async_runtime`) so the function bodies stay as close to upstream as possible.
- `src/lib.rs` is rewritten: the Tauri builder, window, menu and plugin setup are replaced by `Core::init`.
- Product identity (configuration directory, keychain service, environment variables) is renamed from Brows3 to supaS3.
- `Core::shutdown` stops the scheduler, cancels transfers and releases shared state; `start_scheduler` returns its task handle for this purpose.
- `TransferManager::try_add_jobs` reports a journal failure to the caller. The command functions use it, so queueing a transfer that could not be saved returns an error instead of success.
- Custom endpoints carry compatibility settings (`credentials/compat.rs`): addressing style, listing version and write guard, with presets for Alibaba Cloud OSS, Tencent Cloud COS and Huawei Cloud OBS.
- `s3/guard.rs` adapts overwrite protection to services whose conditional writes differ from S3, and adds `Content-MD5` to batch deletes on custom endpoints. `s3/listing.rs` can page with ListObjects markers where ListObjectsV2 is unavailable.
- Region detection is skipped for custom endpoints.
- `credentials::with_profile` runs an operation against a named connection instead of the globally selected one, so two panes can use different connections at once. Queued transfers are tied to the connection revision they were queued with.
- Secrets are never written to a plaintext file: without a system keychain they are kept in memory for the session. Temporary credentials (session tokens) are supported.
- A lock file keeps a second instance out of the same data directory.
- `TransferManager` and `SyncStateStore` coalesce routine state writes via linearized 500 ms background debouncers with synchronous safety checkpoints and ordered `Core::shutdown` draining; multipart uploads use a 32 MiB threshold, adaptive 8/16/32 MiB part sizing, 4-way concurrent part uploads with shared pacing, and retain-until-confirmed `ListParts` resume.
- `S3ClientManager` uses interior mutability with separated locks, per-profile generation checks, and single-flight client construction; same-bucket version restores execute server-side `CopyObject`/`UploadPartCopy` with strict `NotImplemented`-only fallback; download commits and local no-clobber renames enforce strict atomic `hard_link` fallback and `O_NOFOLLOW`+`fstat` resume checks.
- Scheduled sync jobs support atomic in-place updates (`update_saved_job`) with destination approval bound to the reviewed profile identity, emit `saved-job-changed` events after store mutations, and enqueue transfers through `try_add_jobs`; object search supports cooperative cancellation across listing pages (`search_objects_cancellable`).
- `transfer/manager.rs` and `commands/operations.rs` are split into focused submodule directories (`transfer/manager/` and `commands/operations/`) while preserving all public and internal paths; `aws-sdk-s3` disables default legacy `rustls` (hyper 0.14 / rustls 0.21) and unused `sigv4a` features so all S3 traffic runs on the single `hyper 1.x` + `rustls 0.23` stack.
- Added `Provider::Minio`, experimental `Addressing::BucketDomain` (`BucketDomainInterceptor` with per-request idempotent path stripping and centralized bound-bucket enforcement across commands and transfers), and hardened AWS SSO support (shared-config region precedence, cancellable AWS CLI v2 probing, streaming `login_sso_with_progress` resolving `source_profile` chains, and profile-ID cache invalidation across related profiles).
- Added concurrent multi-range downloads (`download_chunked.rs`) with a single dedicated blocking writer actor, barrier-ordered `ChunkedDownload` checkpoints, per-chunk SHA-256 crash-recovery verification, cooperative cancellation, and commit serialization; streaming cross-connection copies (`stream_copy.rs`) under a global 64 MiB memory budget with deadlock-free resource ordering and explicit MPU cleanup; and a configurable no-follow handle-based staging directory (`staging.rs`) shared across fallback remote copies, URL imports, and sync snapshots.
- Extended `commands/preview.rs` with strictly bounded 64 KiB head/tail conditional Range inspection (`get_object_head_tail`, failing closed on ignored `Range` or ETag drift) and streaming remote-to-cache downloads (`download_object_to_preview_cache`, capped at 64 MiB into an app-private `0700` directory with `O_NOFOLLOW`, unpredictable sanitized filenames, `0444` read-only permissions, 24-hour startup cleanup, and manual cache clearing).
- Added S3 object tags (`commands/tags.rs`), unified archive/storage-class management (`commands/storage_class.rs`), lossless XML-verified bucket CORS and Lifecycle configuration inspection/editing (`commands/bucket_config.rs`), batch presigned download URL generation (`commands/urls.rs`), deterministic `Content-MD5` injection on custom-endpoint XML writes (`s3/guard.rs`), and batch object property/tag updates.
- Added sanitized configuration export and two-phase single-use approved import (`commands/config_bundle.rs`), authoritative `credentials_missing` tracking with structured `AppError::MissingCredentials` fail-closed guards and warm S3 client cache eviction (`credentials/manager.rs`, `credentials/keychain.rs`, `s3/client.rs`), unified strict secret-reuse enforcement across credential type / canonical endpoint / Access Key ID changes, bounded FIFO-safe regular-file reads and verified non-symlink `FolderIdentity` binding (`fsutil.rs`, `transfer/sync.rs`, `commands/jobs.rs`).
- Added provider-aware archive object restoration (`commands/operations/restore.rs`) with structured `AppError::ArchiveBlocked` non-retryable guards across reads, downloads, copies, and moves; incomplete multipart upload inspection and protected batch/retry cleanup (`commands/multipart.rs`, `commands/retry_cleanup.rs`, `s3/multipart.rs` `ActiveUploadRegistry`); cancellable O(1)-memory prefix storage analytics (`commands/storage_stats.rs`); enterprise HTTP/HTTPS proxy and custom root CA PEM runtime configuration (`s3/network.rs`, `commands/network.rs`) isolated from `transfer/web.rs`; and `Provider::R2` / connection `default_prefix`.
- Split `commands/bucket_config.rs` into `commands/bucket_config/` with per-target `KeyedWriteLocks` and extended lossless XML-verified bucket/object security commands with Bucket Default Encryption (`encryption.rs`), Public Access Block (`public_access_block.rs`), Bucket & Object-level Object Lock WORM retention (`Set` vs `Clear`) and Legal Hold (`object_lock.rs`), Object Lock bucket creation (`commands/bucket_management.rs`), subsecond RFC 3339 retention preservation, and custom-endpoint `Content-MD5` injection across all 8 `PUT` XML subresources (`s3/guard.rs`).
- Added Cloud-to-Local Download Sync (`transfer/sync_download.rs`, `commands/sync.rs`), scheduled Download Sync job execution and config-bundle round-tripping (`commands/jobs.rs`, `commands/config_bundle.rs`), `DownloadRecord` integrity tracking in `0600`-permissioned `sync-state.json` (`transfer/sync_state.rs`), anti-starvation directional `FolderSyncGate` (`transfer/manager/`), symlink-safe `rename_no_clobber` and read-only filesystem case-sensitivity / `O_NOFOLLOW` file & directory helpers (`fsutil.rs`), and bounded pinned-version UTF-8 text retrieval for version diffing (`commands/versions.rs`).

To see every change to the imported files, compare `crates/supas3-core/src` with `src-tauri/src` at the baseline commit.
