# supaS3

A native desktop application for browsing object storage and moving files between this computer and storage, or from one storage service to another. Built with Rust and [GPUI Kit](https://github.com/longbridge/gpui-kit).

[简体中文](README.zh-CN.md)

> **Status:** version 0.10.0. It has been tested against real buckets on the services listed below, but it is new software: keep a copy of anything you cannot afford to lose.

## What it does

- Two panes side by side, each with its own tabs, breadcrumb navigation with an expandable ellipsis menu for deep paths, and standard desktop multi-selection (`Cmd/Ctrl+Click`, `Shift+Click`, `Shift+Up/Down`, `Cmd/Ctrl+A`) that preserves selection across refreshes, sorts, filters, and pagination.
- Upload (via drag-and-drop onto panes or directly onto folder/bucket rows, pane copy, or the bucket Upload button), download (with concurrent multi-range fetching for large objects of 32 MiB or more), copy within a connection, and copy between two connections. Cross-connection copies stream directly through memory under a bounded 64 MiB budget whenever supported, and fall back to a configurable staging directory only when needed.
- Move items to the other pane or directly into a folder or bucket row, from the menu or by dragging with Command held on macOS or Shift on Windows and Linux. Each original is removed only after its copy has been checked; anything that cannot be checked keeps its original.
- New folder and rename, in storage and on this computer. A folder in storage is renamed object by object, in the background.
- A resizable bottom transfer panel with progress, cancel and retry. Uploads, downloads and copies cut off by the network are retried on their own, up to three times; an upload only while its target is still as it was.
- Pause and continue downloads and large uploads. One cut off by the network, paused, or stopped by quitting goes on from where it stopped, while the local file and the object are unchanged.
- Delete files and folders, after a confirmation. On this computer they go to the recycle bin.
- Sort by name, size or date, filter the rows shown, and search names below a location in a bucket with instant client-side filtering (file type, custom extension, size threshold, storage class), timezone-accurate sorting, and direct row actions.
- Restore archived objects (`RestoreObject`) or extend temporary restore retention from the details panel, context menu, or version history, with provider-aware day/tier rules and structured archive guards before downloading, previewing, editing, copying, or moving.
- Inspect and clean up orphaned incomplete multipart uploads (protecting active and paused resumable transfers) and run cancellable O(1)-memory storage usage analytics (total size, storage-class breakdown, and top 20 largest objects) for any bucket or prefix.
- Configure global S3 HTTP/HTTPS proxy settings (`Direct`, `System environment`, or `Manual` with `NO_PROXY` and keychain-stored proxy credentials) and enterprise custom root CA PEM bundles (keeping system roots enabled), while keeping URL imports strictly isolated for SSRF safety.
- Command Palette (`Cmd/Ctrl+K`), keyboard shortcuts (`Cmd/Ctrl+T`, `Cmd/Ctrl+L`, `Cmd/Ctrl+Shift+F`, `Cmd/Ctrl+,`), a unified Settings dialog, and lock-free sanitized rolling diagnostic logs.
- Open text and code files of up to 8 MiB in a tab to read or edit them with pure-Rust `syntect` syntax highlighting, line numbers, code folding, and in-editor search (`Cmd/Ctrl+F`, automatically disabling highlighting on files over 512 KiB or lines over 4 KiB so minified files stay fast); inspect `.svg` files in dual `Preview / Source` mode; view PNG, JPEG, WebP, GIF (with frame/pixel caps), BMP, and ICO images with zoom; view lightweight PDF, audio, and video metadata cards via bounded 64 KiB head/tail range reads; or open local and remote files (up to 64 MiB via a private read-only preview cache) with the system's default application. Quitting or closing the window asks about unsaved edits.
- Change an object's Content-Type, storage class (with archive/restore state detection), S3 tags, and user metadata, and see or change whether it is private or public, from the details panel; batch-edit tags or properties across up to 1,000 selected files with per-item failure reporting; or make everything in a folder private or public at once.
- Import files into a bucket from web addresses.
- Copy the address of files, folders and buckets, or the public web address of files.
- Set how many transfers run at once, a speed limit for each transfer, and an optional custom staging directory (with live free-space display) for temporary files used by fallback cross-connection copies, URL imports, and sync snapshots.
- Make signed download links for one object or up to 1,000 selected objects at once (expiring after an hour, a day, or a week), with clipboard copy, raw `.txt` export, and spreadsheet-safe `.csv` export.
- Create and delete buckets (including optional S3 Object Lock at creation time), turn versioning on or pause it, and inspect or edit bucket policies, CORS rules, Lifecycle rules, default encryption (`SSE-S3`, `SSE-KMS`, `DSSE-KMS`), Public Access Block, and bucket Object Lock default retention (with strict lossless XML verification, conflict recovery, and read-only fallback for unrecognized provider extensions), where the service and keys allow it.
- Show an object's version history, compare any two text versions (`<= 2 MiB`) side by side or in unified diff mode, inspect or update pinned-version WORM retention and Legal Hold, download a chosen version, and restore an older version or delete a version for good on buckets with versioning turned on.
- Sync in either direction (`Local → Cloud` upload sync or `Cloud → Local` download sync): compare first, see what would be transferred, then start, or save the setup as a scheduled one-way sync job managed from the sidebar. Neither direction ever deletes files that exist only on the destination side, and scheduled download jobs skip unverified local files and archived objects automatically.
- Export connections and scheduled sync jobs to a sanitized JSON file (secret keys, session tokens, and keychain references are never exported, with an option to also omit Access Key IDs) and import them on another machine through an interactive review dialog with per-connection conflict handling, per-job folder approval, paused-by-default schedules, and guided credential recovery.
- A details panel for the selected item, a sidebar that collapses to icons, and keyboard movement between the sidebar and the panes.
- English and 简体中文, light and dark appearance.

When a copy finds a name already taken, it asks whether to skip the item, keep both under a new name, or replace the existing file or object. A replacement, like saving an edited file or syncing a changed file, goes ahead only if what it replaces has not changed since it was seen. A move offers only skip and keep both. On some services and operations these checks are a separate request made just before the write, so a change made by someone else in between is not noticed; the editor says so when that applies to the connection.

## Storage services

| Service | State |
|---|---|
| Alibaba Cloud OSS | Tested against a real bucket. Bucket-bound custom domains are available as an experimental option (not yet tested against a live mainland China OSS custom domain) |
| Tencent Cloud COS | Tested against a real bucket |
| Cloudflare R2 | Tested against a real bucket, with its own preset (auto region and `<account-id>.r2.cloudflarestorage.com` endpoint template) |
| IDrive e2 | Tested against a real bucket, with its own preset. Copying, saving and replacing check first and then write, which is not atomic. Sync recognises unchanged files only after supaS3 itself uploaded them |
| MinIO | Tested against a real MinIO server (`RELEASE.2025-04-22T22-12-26Z`), with its own preset. `PutObject` and `CompleteMultipartUpload` overwrite checks use standard conditional headers; `CopyObject` and `DeleteObject` check first before writing |
| Huawei Cloud OBS | Implemented from Huawei's documentation, not tested |
| Amazon S3 | Not tested against a real bucket in this version. Connects with typed keys or with a profile of this computer's AWS configuration, including AWS SSO / IAM Identity Center profiles via AWS CLI v2 |

The domestic cloud services are used through their S3-compatible interface. Alibaba Cloud requires accounts that started using OSS after 20 March 2025 to reach buckets in mainland China through a custom domain bound to the bucket; supaS3 now offers an experimental bucket-bound custom domain toggle under Alibaba Cloud OSS connections (verified via HTTP and local reverse-proxy simulation, not yet validated against a live mainland China OSS custom domain). Version history, restoring, downloading and deleting a version have been tested on Tencent Cloud COS and MinIO buckets with versioning on.

## Install

Download the file for your computer from the [releases page](https://github.com/web-casa/supas3/releases). `SHA256SUMS.txt` lists the checksum of each file.

| Computer | File |
|---|---|
| macOS, Apple Silicon | `supas3-<version>-macos-arm64.dmg` |
| macOS, Intel (x64) | `supas3-<version>-macos-x64.dmg` |
| Windows, x64 | `supas3-<version>-windows-x64-setup.exe`, or the `.zip` to run without installing |
| Windows, ARM64 | `supas3-<version>-windows-arm64-setup.exe`, or the `.zip` |
| Linux, x64 | `supas3_<version>_amd64.deb`, `supas3-<version>-1.x86_64.rpm`, `supas3-<version>-linux-x64.AppImage`, or the `.tar.gz` |
| Linux, ARM64 | `supas3_<version>_arm64.deb`, `supas3-<version>-1.aarch64.rpm`, `supas3-<version>-linux-arm64.AppImage`, or the `.tar.gz` |

- **macOS:** release disk images are signed with an Apple Developer ID certificate and notarized by Apple. Open the disk image and drag supaS3 to Applications.
- **Windows:** the Windows packages are not code-signed, so SmartScreen may warn about an unrecognized app; choose *More info → Run anyway*. The installer installs for the current user and needs no administrator rights.
- **Linux:** on Debian and Ubuntu, `sudo apt install ./supas3_<version>_<arch>.deb`; on Fedora and similar, `sudo dnf install ./supas3-<version>-1.<arch>.rpm`; an AppImage runs once made executable (`chmod +x supas3-*.AppImage`). Every package needs glibc 2.35 or later (for example Ubuntu 22.04, Debian 12, Fedora 40 and later). The application needs a working Vulkan driver; on machines without a GPU, `mesa-vulkan-drivers` provides one.

Access keys are kept in the system's credential store (Keychain, Credential Manager, or the Secret Service on Linux). Where none is available, a key is kept only until the application closes.

## Build from source

Requires the Rust toolchain named in `rust-toolchain.toml`; `rustup` installs it automatically.

```sh
cargo run -p supas3-app        # start the application
cargo test --workspace        # run the tests
```

On Debian or Ubuntu, install the system libraries first:

```sh
sudo apt-get install gcc g++ clang pkg-config libfontconfig-dev libwayland-dev \
  libxkbcommon-x11-dev libx11-xcb-dev libdbus-1-dev libvulkan1
```

The scripts under `packaging/` turn a release binary into the packages above; `.github/workflows/ci.yml` shows how they are called.

## Layout

| Path | Contents |
|---|---|
| `crates/supas3-app` | The desktop application. The binary is named `supas3`. |
| `crates/supas3-core` | Storage and transfer backend, with no UI dependency. |
| `crates/supas3-probe` | A command-line tool that checks how an S3-compatible service answers the calls supaS3 relies on. |
| `packaging/` | Icons and the scripts that build the packages for each platform. |

## Acknowledgements

The storage and transfer backend is derived from [Brows3](https://github.com/rgcsekaraa/brows3), which is MIT licensed. Its license notice is kept in [LICENSES/Brows3-MIT.txt](LICENSES/Brows3-MIT.txt), and [UPSTREAM.md](UPSTREAM.md) records what was taken and changed. The interface icons are [Lucide](https://lucide.dev) icons. Other libraries are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md); every package carries the full text of their licenses in `THIRD_PARTY_LICENSES.txt`.

## License

supaS3 is free software, licensed under [AGPL-3.0-or-later](LICENSE).
