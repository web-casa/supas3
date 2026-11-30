# Changelog

## 0.8.0

- **Sanitized configuration export & two-phase import**: export connections and scheduled sync jobs from the sidebar menu into a portable JSON bundle (`version: 1`, bounded at 4 MiB) that strictly omits secret keys, session tokens, internal keychain references (`secret_ref`), and internal profile IDs, with an opt-in checkbox to also omit Access Key IDs. Importing parses and validates the bundle strictly (`deny_unknown_fields`, safe endpoint URL checks, regular-file bounded I/O rejecting FIFOs/devices) into a single-use 15-minute approval session with per-connection conflict resolution (`Skip` / `Keep both` / `Overwrite`, blocking overwrite when unsaved editors, active transfers, or running jobs exist), explicit per-job local folder review and approval (bound to the verified non-symlink `FolderIdentity`), and two-phase atomic commits that always import scheduled jobs paused (`enabled = false`).
- **Missing-credentials recovery & fail-closed guards**: connections whose secrets were omitted on import or removed from the system credential store are tracked authoritatively (`credentials_missing`) and surfaced across the sidebar (warning indicator and *"Enter credentials…"* menu entry), file panes (recovery screen with direct *"Enter credentials…"* CTA that clears stale rows/selection/paging instead of issuing network calls), and the Scheduled Jobs manager (warning badge and disabled run/enable actions). Every storage, transfer, sync, presigned-URL, bucket, and scheduled-job entrypoint fails closed with a structured `MissingCredentials` error and immediately evicts warm cached S3 clients before any network call.
- **Unified strict secret-reuse policy & lossless connection editing**: both ordinary connection editing and import overwrite refuse to silently reuse a previously stored secret key whenever the credential type, canonical endpoint URL, or Access Key ID changes, preventing accidental credential cross-leakage across endpoints or accounts. Editing a connection with missing credentials still allows metadata-only changes (such as renaming or adjusting region/default bucket) while keeping it in the missing state, and AWS S3 connections now edit `Environment`, `SharedConfig`, and explicit `region: None` losslessly.
- **Capability-based folder sync verification**: scheduled sync jobs and folder sync snapshots now bind approved local folders to their OS folder identity (`dev/ino` on Unix, volume/file-index on Windows), open verified non-symlink handles once, and walk files strictly relative to the opened handle so post-approval directory swaps or symlink injections fail closed.

> **Downgrade note:** `profiles.json` in `0.8.0` stores `credentials_missing` for imported or secret-less connections. Downgrading back to `0.7.0` or earlier while missing-credential connections exist is not supported; enter credentials or remove those connections before downgrading.

## 0.7.0

- **Object tags & custom-endpoint `Content-MD5` support**: view, edit, and clear S3 object tags (up to 10 key-value pairs) directly from the details panel with Unicode character-count and AWS-native `aws:` prefix/charset validation, version-ID pinning on versioned buckets, per-object in-process write serialization, stale-tag conflict checks, and explicit `AccessDenied` vs `Unsupported` reporting. Custom-endpoint XML write requests (`?delete`, `?tagging`, `?cors`, `?lifecycle`) now deterministically inject `Content-MD5` when absent so S3-compatible services accept tag and bucket-configuration writes without error.
- **Object storage class & unified archive state**: view and change an object's storage class in place (with provider-aware presets for AWS S3, Alibaba Cloud OSS, Tencent Cloud COS, Huawei Cloud OBS, and custom input), backed by a unified `ArchiveState` classifier covering archive classes, Intelligent-Tiering `ArchiveStatus`, ongoing restores, and expired restore copies; enforces destination `If-Match` on Amazon S3 and pre-write ETag verification on custom endpoints while preserving metadata, tags, ACLs, and encryption.
- **Bucket CORS & Lifecycle rules**: inspect and edit bucket CORS and Lifecycle configurations from the bucket details panel via structured read-only rule summaries, one-click templates, and a strict lossless JSON editor (`deny_unknown_fields`). Raw HTTP response XML and headers are inspected before allowing edits, automatically downgrading configurations containing unrecognized elements, duplicate singletons, CDATA/comments, unknown enum values, or unexpected S3 headers to read-only inspection (still selectable/copyable) and enforcing live conflict checks before every save or delete.
- **Batch presigned download links**: generate presigned URLs for up to 1,000 explicitly selected remote objects from the file context menu or details panel using a single credential snapshot, a single bucket-region resolution, and a unified signing timestamp; supports live cancellation on expiry change or dialog close, exact temporary-credential expiry notices, `URLs only` / `Key + URL` formatting, clipboard copy, raw `.txt` export, and formula-neutralized `.csv` export.
- **Batch object property & tag updates**: batch-edit tags (`Merge` / `Remove` / `Replace`, directly via the S3 Tagging API without copying object data) or `Content-Type`, storage class, and user metadata (`Merge` / `Remove` / `Replace`, with strict fail-closed preservation of headers, ACLs, tags, protected metadata keys, and encryption) across up to 1,000 selected files as a cancellable Task Center job with monotonic progress reporting, expandable per-item failure diagnostics, and automatic pane/details refresh on partial or full modification.

## 0.6.1

- **Toolchain & UI framework upgrade**: upgraded the Rust toolchain from `1.96.0` to `1.100.1` and `gpui-kit` from `0.7.1` (`gpui-pre 0.3.8`) to `0.11.0` (`gpui-pre 0.3.14`), bringing faster large-document soft wrap, reduced accessibility text-run memory, IME composition and focus/context-menu fixes, and OS-aware primary shortcut binding registration with regression test coverage.
- **Storage, runtime, and security supply-chain refresh**: upgraded `tokio` (`1.53.2` → `1.54.1`), `rustix` (`1.1.5` → `1.1.6`), `aws-sdk-s3` (`1.152.0` → `1.162.0`), `aws-config` (`1.12.0` → `1.13.4`), `trash` (`5.2.9` → `5.4.0`), `async-executor` (`1.14.0` → `1.14.1`), and `heapless` (`0.9.3` → `0.9.4`), clearing all `unsound` and `yanked` warnings in `cargo audit` (zero vulnerabilities, zero unsound or yanked crates).
- **CI hygiene**: updated pinned CI build/compliance tools (`Swatinem/rust-cache` `v2.9.3`, `cargo-about` `0.9.3`, `cargo-audit` `0.23.0`) and ensured version-aware installation checks when binary caches are restored.

## 0.6.0

- **Standard desktop multi-selection & identity-based selection restore**: file tables now support standard desktop multi-selection (`Click`, `Cmd/Ctrl+Click` with clean focus relocation on deselect, `Shift+Click` range extend/shrink, `Shift+Up/Down`, `Cmd/Ctrl+A` scoped to visible rows without intercepting inputs or editors, right-click preserving multi-selection on selected rows and switching on unselected rows, clean double-click open, and isolated `MARK` column checkbox/cell clicking). Selections and focus are preserved by stable row identity (`EntryId`, preferring exact remote prefixes) across same-location reloads, sorts, filters, and incremental pagination while cancelling pending restoration immediately upon manual user selection.
- **Row-level drag-and-drop**: internal dragged rows (`DraggedEntries`) and OS dropped files (`ExternalPaths`) can now be dropped directly onto folder and bucket rows (including subfolders inside the same pane and buckets across connections) with focused row drop highlighting and single-dispatch consumption so the parent pane never double-handles a row drop; plain file rows remain transparent to parent-pane drops, and existing conflict/same-place/into-itself validations apply cleanly.
- **Resizable bottom transfer panel & breadcrumb ellipsis dropdown**: the expanded bottom transfer panel now includes a draggable top resize handle with smooth window-level tracking (handling outside-window release and window focus loss), safe height clamping across small windows, and release-only persistence in `interface.json`; long breadcrumb paths keep the root, parent, and current steps while collapsing hidden ancestors into an interactive `"…"` dropdown menu for one-click navigation.
- **Enhanced preview & system default app opening**:
  - **SVG dual mode**: `.svg` files now open in a tab with segmented `Preview / Source` switching, live source editing/saving, pre-raster dimension/complexity validation, a 2 MiB preview cap (larger SVGs up to 8 MiB open in Source mode with a note), and explicit GPU texture cleanup.
  - **GIF, BMP, and ICO preview**: added BMP and ICO image previews plus bounded GIF decoding (capped at 120 frames and 64M cumulative pixels, falling back cleanly to a static first-frame preview with a note when exceeded).
  - **Open with system app**: added "Open with system app" in file context menus, the details panel, and file viewers; local files refuse symlinks and open directly, while remote objects (up to 64 MiB) stream into an app-private `0700` read-only (`0444`) preview cache with unpredictable sanitized filenames, automatic 24-hour startup cleanup, and a "Clear preview cache" action in Preferences.
  - **Lightweight PDF / audio / video metadata cards**: opening `.pdf`, `.mp4`, `.mov`, `.m4v`, `.mkv`, `.webm`, `.mp3`, `.wav`, `.flac`, `.m4a`, `.ogg`, or `.opus` inspects at most 64 KiB head + 64 KiB tail via conditional bounded Range requests (failing closed without downloading the full object if `Range` is ignored or the object changes mid-read) to show format, size, duration, dimensions, page count, audio specs, and quick external-app launch.

## 0.5.5

- **Concurrent multi-range downloads**: eligible large downloads (`>= 32 MiB`) now fetch up to 4 byte ranges concurrently (8 MiB chunks, scaling to 16 MiB for objects `>= 512 MiB`) through a single dedicated writer actor with bounded backpressure, shared per-transfer speed pacing, cooperative cancellation, and deterministic OS handle release before commit or cleanup.
- **Chunked download resume & crash recovery**: multi-range downloads record independent `ChunkedDownload` checkpoints at synchronous barrier points and on clean pause/stop, guarding every range with `If-Match` strong ETags (plus optional `version_id` pinning), falling back cleanly to single-stream download on services without conditional ranged GET guarantees (such as unversioned IDrive e2) or servers that ignore `Range`, and verifying per-chunk SHA-256 digests when recovering from an interrupted in-flight checkpoint.
- **Streaming cross-connection copy**: copying objects between two connections now forwards files `<= 8 MiB` directly in memory via `PutObject` and streams larger objects in concurrent multipart parts under a shared global 64 MiB memory budget (zero local staging disk usage for objects up to ~312 GiB), falling back safely to the staging directory (after explicitly aborting any destination multipart upload) only when part size exceeds 32 MiB, the source ignores `Range`, or conditional ranged reads are unsupported.
- **Configurable staging directory**: added a custom temporary staging directory setting in Transfer Preferences (with native folder picker, reset-to-default, and live free-space display) shared by fallback cross-connection copies, URL imports, and folder sync snapshots, backed by no-follow directory-handle creation, free-space preflight checks, and verified-handle uploads.
- **Transfer lifecycle hardening**: serialized final download commits against concurrent cancel/pause/remove, serialized kept-resume cleanup against concurrent resume continuation, preserved `upload_id` on failed multipart aborts, and added a bounded cancellation cleanup window for in-flight `CreateMultipartUpload` requests.

## 0.5.3

- Dedicated **MinIO** service preset (`Provider::Minio` / `Service::Minio`) with path-style addressing, optional region (defaulting to `us-east-1`), dotted bucket name support, and write-guard behavior calibrated against MinIO `RELEASE.2025-04-22T22-12-26Z`.
- **AWS SSO / IAM Identity Center** support in the connection workflow: local `~/.aws/config` SSO profiles (including role profiles chaining through `source_profile`) are now selectable with `(SSO)` badges, can sign in via AWS CLI v2 directly from the connection form, sidebar connection menu, or expired-session pane error banner with live verification URL / device code display and immediate cancellation, and invalidate all matching cached S3 clients (including chained `source_profile` and shared `sso_session` profiles) on completion.
- Fixed AWS `SharedConfig` region precedence (`override_region > profile.region > AWS_REGION/AWS_DEFAULT_REGION > ~/.aws/config profile region > us-east-1`), connection test region reporting, and bucket-region fallback so shared-config profiles without an explicit region honor the configured AWS region consistently.
- **Alibaba Cloud OSS bucket-bound custom domains (experimental)**: new `Addressing::BucketDomain` mode strips the exact leading `/{bucket}` segment idempotently before SigV4 signing (preserving retries, bucket-root queries, Unicode/special keys, and presigned URLs), enforces single bound-bucket access across all storage, transfer, copy, restore, and URL commands, opens directly into the bound bucket, and disables bucket creation/deletion in the UI.
- **Fail-closed macOS Developer ID signing & notarization CI**: added support for organization certificate/notarization secret names, a manual `verify_macos_signing` workflow dispatch gate, mandatory Developer ID signing matching `APPLE_TEAM_ID` plus notarization on official `web-casa/supas3` release tags, and post-staple verification of the mounted `.dmg`'s `supaS3.app` bundle via `codesign --verify --deep --strict` and `spctl --assess --type exec`.

## 0.5.2

- Fixed Windows test suite portability in the scheduled-job form approval test (using a platform-native temporary path instead of a Unix-only path) and increased the background-job panic-completion test wait budget for slower Windows ARM64 CI runners, ensuring all five release targets build, verify, and package cleanly.

## 0.5.1

- Linux release packages (`.deb`, `.rpm`, `.AppImage`, and `.tar.gz`) now target the `glibc 2.35+` ABI baseline (built inside an isolated Ubuntu 22.04 container with automated `.gnu.version_r` ABI ceiling checks and multi-distro container verification), extending support to Ubuntu 22.04 LTS, Debian 12, and other glibc 2.35+ distributions.
- Removed the legacy duplicate TLS/HTTP stack (`hyper 0.14`, `h2 0.3`, `rustls 0.21`, `rustls-webpki 0.101`) along with unused `sigv4a`, `anyhow`, and excess `tokio` features in the storage backend, and applied targeted security patch updates (`rustls 0.23.46`, `rustls-webpki 0.103.17`, `webpki-roots 1.0.12`, `url 2.5.9`, `ctutils 0.4.8`), resolving all known `cargo audit` vulnerabilities.
- Strengthened CI and packaging hygiene: added `cargo clippy --workspace --all-targets --locked -- -D warnings` and a release-blocking `cargo-audit` security check, ensured macOS temporary signing keychains and certificates are always cleaned up on exit, and removed the redundant loose `supas3.ico` from Windows portable `.zip` archives.
- Refactored the four largest source modules (`transfer/manager`, `commands/operations`, `backend`, and `workspace`) into cohesive submodule directories with zero behavioral regressions and added region-discovery client-reuse regression coverage.

## 0.5.0

- Scheduled one-way sync jobs: create, edit, pause/resume, run on demand, cancel, and delete saved local-to-storage sync jobs from the new "Scheduled jobs…" manager in the sidebar or directly via "Save as scheduled job…" in folder sync preview. Destinations and replacement policies require explicit user approval bound to the reviewed connection identity, active runs cannot be edited or deleted, cancelling an active run pauses its schedule, and missed schedules while the app was closed stay paused until resumed.
- Faster bucket workflows: standalone "Upload…" button (files or folder) in bucket panes and empty-bucket views; in-place re-search and real backend cancellation in the object search dialog; one-click copy buttons for object keys, ETags, endpoints, bucket names, local paths, and user metadata in the details panel.
- Clearer transfer errors and bulk recovery: failed items in Transfers now use expandable, copyable error details and support "Retry all failed" in one click.
- Monospace typography across text editors, bucket policy JSON, file sizes, timestamps, version IDs, and technical metadata fields, with adjusted table column widths so timestamps never clip.
- Desktop polish and keyboard consistency: `Cmd/Ctrl+W` now closes the active editor or extra tab before asking to close the window (still guarding unsaved editors across both panes); added `Cmd/Ctrl+R` refresh and macOS `Cmd+Backspace` / `Cmd+[` / `Cmd+]` / `Cmd+Up` navigation shortcuts; scoped pane shortcuts so typing in inputs is never intercepted; remember and restore window size and maximized state across restarts (clamped safely to the active display, with a `900×540` minimum size).
- Connection form & dialog fixes: editing any field clears stale validation errors immediately; active connection tests keep all form controls and dialog dismissal locked cleanly until completion; destructive confirmations use alert-dialog semantics (`Enter` no longer dismisses silently), and status-bar error tinting only triggers when displaying load-more errors.
- Terminology, localization, and units: localized remaining Content-Type validation and move-error messages, unified Simplified Chinese terminology (`区域`, `复制`, `传输`), and standardized binary size and speed displays to IEC units (`KiB`, `MiB`, `GiB`, `TiB`, `PiB`).

## 0.4.0

- Large uploads of 32 MiB or more now use adaptive part sizes (8 / 16 / 32 MiB, scaling up for objects over 64 GiB) and upload up to 4 parts concurrently per file with a shared per-transfer speed limit, monotonic speed reporting, and per-part checkpoints. Uploads of 32 MiB or more can now be paused and resumed.
- Resuming a multipart upload keeps saved part checkpoints when `ListParts` is temporarily unreachable, and discards them only when the upload is confirmed gone, refused, or the local file changed.
- Restoring an older version of an object within the same bucket now uses server-side `CopyObject` (up to 5 GiB) or `UploadPartCopy` (over 5 GiB) without downloading and re-uploading the file, preserving the current object's ACL, tags, storage class and encryption while restoring the historical version's content and metadata; falls back to staged copy only when the service explicitly reports `NotImplemented`.
- Multipart uploads, URL imports, and cross-connection copies run an advisory preflight check before transferring data to catch existing or changed targets early, check available temporary disk space before staging, and respond to cancellation within 1 second. Cross-origin redirects during URL import strip user-supplied custom headers and forward only range-resume headers.
- Transfer journal and sync-state persistence now coalesce routine updates with a 500 ms background debouncer and flush synchronously on safety checkpoints and shutdown, reducing disk writes during large batches.
- S3 clients and bucket regions now use separated internal locks and single-flight client creation, eliminating global write-lock contention across concurrent transfers, listings, and bucket operations.
- Atomic no-overwrite file moves and download commits fall back strictly to atomic `hard_link` on filesystems without `RENAME_NOREPLACE` (failing closed instead of falling back to non-atomic renames), and Unix download resume opens `.part` files with `O_NOFOLLOW` + `fstat` verification.
- Pausing a transfer that belongs to a move no longer leaves the move spinning indefinitely; multi-item moves report continuous progress across the whole batch; folder-access tasks no longer skew byte progress totals; and stale listing errors no longer cancel an active "load all" request.
- Faster browsing and batch operations: zero-allocation case-insensitive sorting, index-based table filtering with 150 ms keystroke debouncing, cached task-center counts and sorting, virtualized search results, O(N) version history rendering, reused 1 MiB local-copy buffers, and bounded concurrency for conflict checks, folder access updates, and folder renames.

## 0.3.1

- Transfers no longer run past the configured concurrency limit or stall if a worker stops unexpectedly; clearing finished transfers keeps paused and resumable items.
- Copying or moving a folder to a destination path without a trailing slash no longer creates misnamed keys, and overwrite checks match ETags consistently regardless of quoting.
- Image previews follow EXIF orientation and release GPU texture memory when closed or replaced; unsaved-change checks in the text editor no longer copy the entire document on every edit.
- Quitting the app, saving preferences and bookmarks, dropping files, and checking version downloads no longer block the interface thread.
- Large batches of transfers coalesce folder refreshes instead of triggering repeated listings.
- Empty filler rows in the file table can no longer start a drag, and non-ASCII timestamps from custom S3 services no longer crash formatting.
- `F6` / `Shift+F6` (and `Ctrl+Tab` / `Ctrl+Shift+Tab` on macOS) switch between the sidebar, panes, details panel and transfer list, leaving `Tab` free to move across controls inside the details panel and transfer list.
- Access keys and session tokens are omitted from debug output and profile listings, session-only secrets are cleared from memory on exit, and the background job scheduler stays idle without polling when no scheduled jobs are enabled.

## 0.3.0

- Copy the address of files, folders and buckets, or the public web address of files, to the clipboard.
- Edit an object's user metadata; entries left as they are stay as they are.
- Make every object in a folder private or public at once, as a task that can be cancelled.
- Import files into a bucket from web addresses.
- A download cut off by closing supaS3 can be retried to the same file.
- AppImage and RPM packages for Linux, x64 and ARM64.
- Create and delete buckets. Deleting asks for the bucket's name and refuses while editors or transfers in it are open.
- Turn versioning on or pause it, and edit the bucket policy as JSON, from the details panel of a bucket. Services that refuse these show why.
- Version history, restore, download and delete of versions are now tested on Tencent Cloud COS and MinIO.
- Uploads, downloads and copies that fail on a network error are retried up to three times. An upload is retried only while the target is still as it was before.
- Pause and continue downloads and uploads of 100 MiB or more. A large upload or a download cut off by the network, paused, or stopped by quitting goes on from where it stopped: parts already sent and data already downloaded are kept, as long as the local file and the object are unchanged. Cancelling or removing the transfer lets go of what it kept.
- Copy and move to the other pane with Cmd/Ctrl+Shift+C and Cmd/Ctrl+Shift+M.
- Files under 100 MiB upload many times faster to distant services: they are read in 1 MiB pieces instead of 4 KiB.
- Uploads of large files no longer fail when the network pauses for a few seconds.
- The sidebar folds to icons when the details panel leaves little room; dialogs have consistent widths; field errors show beside their field.
- Shift+F10 or the Menu key opens the selected row's menu; Tab also reaches the details panel and the transfer list; notices can be closed; in a narrow pane, less used commands move into a More menu.

## 0.2.0

- New folder, and rename of files and folders, in storage and on this computer.
- Move to the other pane, from the menu or by dragging with Command (macOS) or Shift (Windows and Linux) held. Each original is removed only after its copy has been checked.
- When a copy's target name is taken: skip, keep both under a new name, or replace only while the existing item is unchanged.
- Copy between folders on this computer; deleting there moves items to the recycle bin.
- Sort by name, size or date; filter the rows shown; search names below a location in a bucket.
- A details panel (Cmd/Ctrl+I), a sidebar that collapses to icons (Cmd/Ctrl+B), keyboard movement between the sidebar and the panes, and menu entries for new folder, rename and filter.
- Text files open in a tab of the pane, up to 8 MiB; quitting or closing asks about unsaved edits.
- Download a chosen version of an object, or delete a version for good.
- A preset for IDrive e2: copying, saving and syncing now work there.
- A message that explains Alibaba Cloud's refusal of mainland-China buckets through the public endpoint for newer accounts.
- Transfer settings: how many transfers run at once, and a speed limit for each transfer.
- Change an object's Content-Type from the details panel, only while the object still has the content shown, and for objects up to 5 GiB.
- See whether an object is private or public, and change it, from the details panel. IDrive e2 refuses changes to object permissions, so there they are only shown.
- Zoom in image previews: fit, actual size, and steps between 25% and 400%.
- Connect to Amazon S3 with a profile of this computer's AWS configuration (~/.aws), whose keys stay there.
- The Windows installer follows the system language: English or Simplified Chinese.

## 0.1.0

The first public version.

- Two panes with tabs, showing folders on this computer and locations in storage connections.
- Connections to Alibaba Cloud OSS, Tencent Cloud COS, Huawei Cloud OBS, Amazon S3 and other S3-compatible services, with access keys kept in the system's credential store.
- Upload, download, copy within a connection, copy between connections, and delete, with a transfer list that shows progress and allows cancelling and retrying.
- Viewing and editing of text files; viewing of PNG, JPEG and simple WebP images.
- Signed links that expire, version history with restore, and one-way sync of a local folder to storage.
- English and Simplified Chinese; light and dark appearance.
- Packages for macOS (Apple Silicon), Windows (x64 and ARM64) and Linux (x64 and ARM64).

Known limitations:

- The packages are not signed with a developer certificate; see the README for the first launch on macOS and Windows.
- Huawei Cloud OBS and Amazon S3 have not been tested against real buckets. Restoring a version has not been tested on any service.
- On IDrive e2 buckets that report object owners without an ID, copying, saving an edited file and replacing a file during sync fail without writing anything.
- Uploads and copies refuse to replace an object that already exists, and there is no option to replace it. On some services the check is a separate request before the write, so it cannot rule out a change made in between.
