// SPDX-License-Identifier: AGPL-3.0-or-later
//! Lock-free, non-blocking, secret-redacted rolling application logger,
//! panic log writer, and diagnostics summary generator.
//!
//! Safety guarantees:
//! - Every log record (to both stderr via `env_logger` and the rolling file),
//!   every panic report (`panic.log`), and every copied diagnostics summary
//!   passes through the single [`sanitize_for_log`] redactor.
//! - The `log::Log` frontend NEVER acquires a blocking file mutex and NEVER
//!   performs disk I/O on UI or transfer threads: it uses a `thread_local!`
//!   re-entrancy guard and a bounded `sync_channel::try_send` to a single
//!   dedicated background writer thread, counting drops atomically if full.
//! - [`install_panic_log`] sanitizes first, writes `panic.log` directly with
//!   restricted permissions (Unix `0o600`), and only then attempts
//!   `log::error!` inside `catch_unwind` — preventing self-deadlock or
//!   double-panic abort.

use log::{Log, Metadata, Record};
use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const LOG_CHANNEL_CAPACITY: usize = 4096;
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_ROTATED_FILES: usize = 3;
const LOG_FILE_NAME: &str = "supas3.log";
const PANIC_LOG_FILE_NAME: &str = "panic.log";

static DROPPED_LOG_COUNT: AtomicU64 = AtomicU64::new(0);
static LOG_WRITER_WARNING: OnceLock<Mutex<Option<String>>> = OnceLock::new();

thread_local! {
    static IN_LOG: Cell<bool> = const { Cell::new(false) };
}

struct ReentrancyGuard;

impl ReentrancyGuard {
    fn try_enter() -> Option<Self> {
        IN_LOG.with(|flag| {
            if flag.get() {
                None
            } else {
                flag.set(true);
                Some(Self)
            }
        })
    }
}

impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        IN_LOG.with(|flag| flag.set(false));
    }
}

/// Platform-appropriate directory for rolling application and panic logs.
///
/// On Windows, uses `%LOCALAPPDATA%\supas3\logs` (never `%APPDATA%\Roaming`)
/// so diagnostic logs never roam across domain profiles.
pub fn log_dir(config_dir: &Path) -> PathBuf {
    #[cfg(test)]
    {
        config_dir.join("logs")
    }
    #[cfg(all(not(test), windows))]
    {
        dirs::data_local_dir()
            .map(|dir| dir.join("supas3").join("logs"))
            .unwrap_or_else(|| config_dir.join("logs"))
    }
    #[cfg(all(not(test), not(windows)))]
    {
        config_dir.join("logs")
    }
}

pub fn log_file_path(config_dir: &Path) -> PathBuf {
    log_dir(config_dir).join(LOG_FILE_NAME)
}

pub fn dropped_log_count() -> u64 {
    DROPPED_LOG_COUNT.load(Ordering::Relaxed)
}

pub fn log_writer_warning() -> Option<String> {
    LOG_WRITER_WARNING
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|guard| guard.clone()))
}

fn set_log_writer_warning(warning: Option<String>) {
    let slot = LOG_WRITER_WARNING.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = warning;
    }
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn open_private_append(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

fn write_private_overwrite(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("log.tmp");
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    file.write_all(content)?;
    file.flush()?;
    drop(file);
    fs::rename(&tmp, path)
}

fn tighten_existing_log_permissions(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        let mut candidates = vec![dir.join(LOG_FILE_NAME), dir.join(PANIC_LOG_FILE_NAME)];
        for idx in 1..=MAX_ROTATED_FILES {
            candidates.push(dir.join(format!("{LOG_FILE_NAME}.{idx}")));
        }
        for path in candidates {
            if path.exists() {
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

struct RollingFileWriter {
    dir: PathBuf,
    file: Option<File>,
    current_size: u64,
    max_file_bytes: u64,
    max_rotated_files: usize,
}

impl RollingFileWriter {
    fn new(dir: PathBuf, max_file_bytes: u64, max_rotated_files: usize) -> Self {
        let mut writer = Self {
            dir,
            file: None,
            current_size: 0,
            max_file_bytes: max_file_bytes.max(1024),
            max_rotated_files: max_rotated_files.max(1),
        };
        writer.open_initial();
        writer
    }

    fn main_path(&self) -> PathBuf {
        self.dir.join(LOG_FILE_NAME)
    }

    fn rotated_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{LOG_FILE_NAME}.{index}"))
    }

    fn open_initial(&mut self) {
        if let Err(err) = ensure_private_dir(&self.dir) {
            set_log_writer_warning(Some(format!("Could not create log directory: {err}")));
            return;
        }
        tighten_existing_log_permissions(&self.dir);
        match open_private_append(&self.main_path()) {
            Ok(file) => {
                self.current_size = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(file);
                set_log_writer_warning(None);
            }
            Err(err) => {
                set_log_writer_warning(Some(format!("Could not open log file: {err}")));
            }
        }
    }

    fn rotate(&mut self) {
        // Close active file handle before renaming (essential on Windows).
        if let Some(mut file) = self.file.take() {
            let _ = file.flush();
        }

        let oldest = self.rotated_path(self.max_rotated_files);
        if oldest.exists() {
            let _ = fs::remove_file(&oldest);
        }

        let mut rotation_err: Option<std::io::Error> = None;
        for idx in (1..self.max_rotated_files).rev() {
            let src = self.rotated_path(idx);
            let dst = self.rotated_path(idx + 1);
            if src.exists() {
                if let Err(err) = fs::rename(&src, &dst) {
                    rotation_err = Some(err);
                    break;
                }
            }
        }

        if rotation_err.is_none() {
            let main = self.main_path();
            if main.exists() {
                if let Err(err) = fs::rename(&main, self.rotated_path(1)) {
                    rotation_err = Some(err);
                }
            }
        }

        if let Some(err) = rotation_err {
            set_log_writer_warning(Some(format!(
                "Log rotation deferred (continuing append): {err}"
            )));
        } else {
            set_log_writer_warning(None);
        }

        match open_private_append(&self.main_path()) {
            Ok(file) => {
                self.current_size = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(file);
            }
            Err(err) => {
                set_log_writer_warning(Some(format!("Could not reopen log file: {err}")));
            }
        }
    }

    fn write_line(&mut self, line: &str) {
        if self.file.is_none() {
            self.open_initial();
        }
        let bytes = line.as_bytes();
        let incoming = bytes.len() as u64 + 1;
        if self.current_size > 0 && self.current_size.saturating_add(incoming) > self.max_file_bytes
        {
            self.rotate();
        }
        if let Some(file) = self.file.as_mut() {
            if file.write_all(bytes).is_ok() && file.write_all(b"\n").is_ok() {
                self.current_size = self.current_size.saturating_add(incoming);
            }
        }
    }

    fn flush(&mut self) {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
    }
}

struct LogPacket {
    file_line: String,
    stderr_line: String,
}

struct RollingAppLogger {
    filter: env_logger::Logger,
    sender: SyncSender<LogPacket>,
}

impl Log for RollingAppLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.filter.enabled(metadata)
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let Some(_guard) = ReentrancyGuard::try_enter() else {
            return;
        };

        let raw = format!("{}", record.args());
        let sanitized = sanitize_for_log(&raw);
        let timestamp = format_utc_timestamp(SystemTime::now());
        let line = format!(
            "{timestamp} [{level}] [{target}] {sanitized}",
            level = record.level(),
            target = record.target()
        );
        let packet = LogPacket {
            stderr_line: line.clone(),
            file_line: line,
        };
        // Non-blocking try_send ensures neither stderr pipes nor rolling file
        // I/O can ever block UI or transfer threads.
        match self.sender.try_send(packet) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                DROPPED_LOG_COUNT.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn flush(&self) {}
}

static LOGGING_INIT: std::sync::Once = std::sync::Once::new();
static PANIC_HOOK_INSTALLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Initializes the global lock-free rolling sanitized logger (idempotent).
pub fn init_logging(config_dir: Option<&Path>) {
    LOGGING_INIT.call_once(|| {
        let filter = env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or("warn,supas3=info,supas3_core=info"),
        )
        .build();
        let max_level = filter.filter();

        let (sender, receiver) = mpsc::sync_channel::<LogPacket>(LOG_CHANNEL_CAPACITY);
        let logs_dir = config_dir.map(log_dir);

        let spawned = std::thread::Builder::new()
            .name("supas3-log-writer".into())
            .spawn(move || {
                let mut writer = logs_dir
                    .map(|dir| RollingFileWriter::new(dir, MAX_LOG_FILE_BYTES, MAX_ROTATED_FILES));
                let mut since_flush = 0usize;
                let emit_stderr = |line: &str| {
                    let mut err = std::io::stderr().lock();
                    let _ = writeln!(err, "{line}");
                };
                while let Ok(packet) = receiver.recv() {
                    emit_stderr(&packet.stderr_line);
                    if let Some(writer) = writer.as_mut() {
                        writer.write_line(&packet.file_line);
                        since_flush += 1;
                    }
                    // Drain any immediately queued packets before flushing.
                    while let Ok(next) = receiver.try_recv() {
                        emit_stderr(&next.stderr_line);
                        if let Some(writer) = writer.as_mut() {
                            writer.write_line(&next.file_line);
                            since_flush += 1;
                            if since_flush >= 64 {
                                writer.flush();
                                since_flush = 0;
                            }
                        }
                    }
                    if since_flush > 0 {
                        if let Some(writer) = writer.as_mut() {
                            writer.flush();
                        }
                        since_flush = 0;
                    }
                }
                if let Some(writer) = writer.as_mut() {
                    writer.flush();
                }
            });
        if let Err(err) = spawned {
            set_log_writer_warning(Some(format!("Could not start log writer thread: {err}")));
        }

        let logger = Box::new(RollingAppLogger { filter, sender });
        if log::set_boxed_logger(logger).is_ok() {
            log::set_max_level(max_level);
        }
    });
}

/// Writes sanitized panic reports atomically to `<logs_dir>/panic.log` (Unix `0o600`)
/// inside a `catch_unwind` guard before attempting `log::error!` (idempotent).
pub fn install_panic_log(config_dir: Option<PathBuf>) {
    if PANIC_HOOK_INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let raw = format!(
                "{info}\nBacktrace:\n{}",
                std::backtrace::Backtrace::force_capture()
            );
            let sanitized = sanitize_for_log(&raw);

            if let Some(dir) = config_dir.as_deref() {
                let logs = log_dir(dir);
                if ensure_private_dir(&logs).is_ok() {
                    let _ = write_private_overwrite(
                        &logs.join(PANIC_LOG_FILE_NAME),
                        sanitized.as_bytes(),
                    );
                }
            }

            log::error!("{sanitized}");
        }));
        previous(info);
    }));
}

/// Reads up to `max_bytes` from the tail of `supas3.log` and passes it through
/// [`sanitize_for_log`] defensively.
pub fn read_sanitized_log_tail(config_dir: &Path, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let path = log_file_path(config_dir);
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let max_u64 = max_bytes as u64;
    if len > max_u64 {
        let _ = file.seek(SeekFrom::Start(len - max_u64));
    }
    let mut buf = Vec::with_capacity(max_bytes.min(len as usize));
    if file.take(max_u64).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    // If we sought into the middle of a line, drop the leading partial line
    // (returning empty rather than a half-truncated line if no newline exists).
    let trimmed = if len > max_u64 {
        match text.split_once('\n') {
            Some((_, rest)) => rest,
            None => return String::new(),
        }
    } else {
        text.as_ref()
    };
    sanitize_for_log(trimmed)
}

/// Builds a sanitized plain-text diagnostics summary safe to copy or attach to
/// bug reports (zero credentials, zero presigned URLs, zero proxy passwords).
pub fn build_diagnostics_summary(
    config_dir: &Path,
    proxy_mode: &str,
    ca_cert_count: usize,
    network_warning: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("supaS3 version: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!(
        "Platform: {} / {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!("Proxy mode: {proxy_mode}\n"));
    out.push_str(&format!("Custom CA certificates loaded: {ca_cert_count}\n"));
    out.push_str(&format!("Dropped log lines: {}\n", dropped_log_count()));
    if let Some(warn) = network_warning {
        out.push_str(&format!("Network warning: {}\n", sanitize_for_log(warn)));
    }
    if let Some(warn) = log_writer_warning() {
        out.push_str(&format!(
            "Log writer warning: {}\n",
            sanitize_for_log(&warn)
        ));
    }
    let tail = read_sanitized_log_tail(config_dir, 8 * 1024);
    if !tail.is_empty() {
        out.push_str("\n--- Recent sanitized logs ---\n");
        out.push_str(&tail);
        if !tail.ends_with('\n') {
            out.push('\n');
        }
    }
    sanitize_for_log(&out)
}

/// Opens a local directory in the operating system's native file manager.
pub fn open_directory_in_file_manager(path: &Path) -> Result<(), String> {
    if !path.exists() {
        ensure_private_dir(path).map_err(|err| err.to_string())?;
    }
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(path);
        c
    };
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path);
        c
    };
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Could not open folder: {err}"))?;
    // Reap the launcher process on a detached helper thread to avoid zombies on Unix.
    let _ = std::thread::Builder::new()
        .name("supas3-open-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

// ---------------------------------------------------------------------------
// Timestamp formatting (UTC ISO-8601 without external date crates)
// ---------------------------------------------------------------------------

fn format_utc_timestamp(now: SystemTime) -> String {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let rem = total_secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

// ---------------------------------------------------------------------------
// Unified secret redactor (`sanitize_for_log`)
// ---------------------------------------------------------------------------

const REDACTED: &str = "[redacted]";

/// Redacts all 7 secret classes from log lines, panic backtraces, and
/// diagnostic snapshots while keeping `X-Amz-Date` and `X-Amz-Expires` intact.
pub fn sanitize_for_log(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let s = redact_url_userinfo(input);
    let s = redact_xml_secret_tags(&s);
    let s = redact_sensitive_headers_and_fields(&s);
    let s = redact_query_params(&s);
    redact_bare_auth_tokens(&s)
}

fn starts_with_ascii_ci(haystack: &str, needle: &str) -> bool {
    haystack.len() >= needle.len()
        && haystack.is_char_boundary(needle.len())
        && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_url_delim(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'"' | b'\'' | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';'
        )
}

/// Class 6: Redacts embedded URL userinfo including percent-encoded
/// `user:p%40ss@host` and token-only `https://tok@host`.
fn redact_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"://") {
            out.push_str("://");
            i += 3;
            let auth_start = i;
            let mut j = i;
            while j < bytes.len()
                && !matches!(bytes[j], b'/' | b'?' | b'#')
                && !is_url_delim(bytes[j])
            {
                j += 1;
            }
            let authority = &input[auth_start..j];
            if let Some(at_pos) = authority.rfind('@') {
                out.push_str(REDACTED);
                out.push('@');
                out.push_str(&authority[at_pos + 1..]);
            } else {
                out.push_str(authority);
            }
            i = j;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Class 4 (XML): Redacts `<SecretAccessKey>`, `<SessionToken>`,
/// `<AccessKeyId>`, and `<SecurityToken>` XML elements.
fn redact_xml_secret_tags(input: &str) -> String {
    const XML_TAGS: [&str; 4] = [
        "SecretAccessKey",
        "SessionToken",
        "AccessKeyId",
        "SecurityToken",
    ];
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut matched = None;
            for tag in XML_TAGS {
                if i + 1 + tag.len() < bytes.len() && starts_with_ascii_ci(&input[i + 1..], tag) {
                    let after_name = i + 1 + tag.len();
                    if let Some(gt_rel) = input[after_name..].find('>') {
                        let attrs = &input[after_name..after_name + gt_rel];
                        if attrs.is_empty() || attrs.as_bytes()[0].is_ascii_whitespace() {
                            let open_end = after_name + gt_rel + 1;
                            let close_needle = format!("</{tag}>");
                            if let Some(close_rel) =
                                find_ascii_ci(&input[open_end..], &close_needle)
                            {
                                matched =
                                    Some((open_end, open_end + close_rel, close_needle.len()));
                                break;
                            }
                        }
                    }
                }
            }
            if let Some((open_end, close_start, close_len)) = matched {
                out.push_str(&input[i..open_end]);
                out.push_str(REDACTED);
                out.push_str(&input[close_start..close_start + close_len]);
                i = close_start + close_len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle.as_bytes()[0].to_ascii_lowercase();
    let h = haystack.as_bytes();
    for idx in 0..=h.len() - needle.len() {
        if h[idx].to_ascii_lowercase() == first && starts_with_ascii_ci(&haystack[idx..], needle) {
            return Some(idx);
        }
    }
    None
}

/// Classes 1, 2, 3, 4 (JSON/kv), and 5: Redacts sensitive HTTP headers and
/// JSON/key-value secret fields.
fn redact_sensitive_headers_and_fields(input: &str) -> String {
    // Names whose entire header value (to end of line when unquoted) must be redacted.
    const LINE_HEADERS: [&str; 13] = [
        "proxy-authorization",
        "authorization",
        "set-cookie",
        "cookie",
        "x-amz-security-token",
        "x-amz-signature",
        "x-amz-credential",
        "x-amz-copy-source",
        "x-amz-server-side-encryption-aws-kms-key-id",
        "x-amz-server-side-encryption-context",
        "x-oss-security-token",
        "x-cos-security-token",
        "x-obs-security-token",
    ];
    // JSON or key=value secret fields (value stops at delimiter or closing quote).
    const SECRET_FIELDS: [&str; 21] = [
        "aws_secret_access_key",
        "secret_access_key",
        "secretaccesskey",
        "aws_session_token",
        "session_token",
        "sessiontoken",
        "refresh_token",
        "refreshtoken",
        "access_token",
        "accesstoken",
        "client_secret",
        "clientsecret",
        "api_key",
        "apikey",
        "private_key",
        "privatekey",
        "proxy_password",
        "password",
        "passwd",
        "awsaccesskeyid",
        "x-amz-security-token",
    ];

    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Allow `_` or `-` immediately before a secret suffix (e.g. `foo_secret_access_key`)
        // while still preventing mid-word matches like `mysecret` or `compassword`.
        let prev_is_alnum = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
        if !prev_is_alnum {
            // Check quoted or unquoted header names followed by `:`.
            let quote = if bytes[i] == b'"' || bytes[i] == b'\'' {
                Some(bytes[i])
            } else {
                None
            };
            let name_start = if quote.is_some() { i + 1 } else { i };

            if let Some((name_len, is_line_header)) =
                match_secret_key(&input[name_start..], &LINE_HEADERS, &SECRET_FIELDS)
            {
                let mut pos = name_start + name_len;
                let quote_closed = match quote {
                    Some(q) if pos < bytes.len() && bytes[pos] == q => {
                        pos += 1;
                        true
                    }
                    Some(_) => false,
                    None => true,
                };
                if quote_closed {
                    let after_key = pos;
                    while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                        pos += 1;
                    }
                    if pos < bytes.len() && (bytes[pos] == b':' || bytes[pos] == b'=') {
                        let sep = bytes[pos];
                        // For `=` do not treat query params inside URLs here (handled by
                        // `redact_query_params`), unless it's clearly a secret field.
                        pos += 1;
                        while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                            pos += 1;
                        }
                        if pos < bytes.len() {
                            out.push_str(&input[i..pos]);
                            if bytes[pos] == b'"' || bytes[pos] == b'\'' {
                                let vq = bytes[pos];
                                let end = scan_quoted_value(bytes, pos + 1, vq);
                                out.push(vq as char);
                                out.push_str(REDACTED);
                                if end <= bytes.len() && end > pos + 1 && bytes[end - 1] == vq {
                                    out.push(vq as char);
                                }
                                i = end;
                                continue;
                            } else if is_line_header && sep == b':' {
                                let end = scan_until_newline(bytes, pos);
                                out.push_str(REDACTED);
                                i = end;
                                continue;
                            } else if sep == b':' {
                                // Unquoted `key: value` (may contain spaces, e.g. passphrases)
                                // redacts up to newline or structural delimiter.
                                let end = scan_unquoted_colon_value(bytes, pos);
                                if end > pos {
                                    out.push_str(REDACTED);
                                    i = end;
                                    continue;
                                } else {
                                    i = pos;
                                    continue;
                                }
                            } else {
                                let end = scan_unquoted_token(bytes, pos);
                                // Avoid swallowing empty punctuation like `{` or `[`.
                                if end > pos {
                                    out.push_str(REDACTED);
                                    i = end;
                                    continue;
                                } else {
                                    i = pos;
                                    continue;
                                }
                            }
                        }
                    }
                    let _ = after_key;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn match_secret_key(
    slice: &str,
    line_headers: &[&str],
    secret_fields: &[&str],
) -> Option<(usize, bool)> {
    for &h in line_headers {
        if starts_with_ascii_ci(slice, h) {
            let after = slice.as_bytes().get(h.len()).copied();
            if after.is_none_or(|b| !is_word_byte(b)) {
                return Some((h.len(), true));
            }
        }
    }
    for &f in secret_fields {
        if starts_with_ascii_ci(slice, f) {
            let after = slice.as_bytes().get(f.len()).copied();
            if after.is_none_or(|b| !is_word_byte(b)) {
                return Some((f.len(), false));
            }
        }
    }
    None
}

fn scan_quoted_value(bytes: &[u8], mut pos: usize, quote: u8) -> usize {
    while pos < bytes.len() {
        if bytes[pos] == b'\\' && pos + 1 < bytes.len() {
            pos += 2;
            continue;
        }
        if bytes[pos] == quote {
            return pos + 1;
        }
        if bytes[pos] == b'\n' || bytes[pos] == b'\r' {
            return pos;
        }
        pos += 1;
    }
    pos
}

fn scan_until_newline(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
        pos += 1;
    }
    pos
}

fn scan_unquoted_colon_value(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len()
        && !matches!(
            bytes[pos],
            b'\n' | b'\r' | b',' | b';' | b'&' | b'}' | b']' | b')' | b'{' | b'['
        )
    {
        pos += 1;
    }
    pos
}

fn scan_unquoted_token(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len()
        && !bytes[pos].is_ascii_whitespace()
        && !matches!(
            bytes[pos],
            b',' | b';' | b'&' | b'#' | b'"' | b'\'' | b')' | b']' | b'}' | b'>' | b'{' | b'['
        )
    {
        pos += 1;
    }
    pos
}

/// Class 7: Redacts sensitive query parameters in presigned URLs while
/// preserving `X-Amz-Date` and `X-Amz-Expires` for troubleshooting.
fn redact_query_params(input: &str) -> String {
    const REDACT_KEYS: [&str; 22] = [
        "x-amz-signature",
        "x-amz-credential",
        "x-amz-security-token",
        "awsaccesskeyid",
        "aws_secret_access_key",
        "aws_session_token",
        "signature",
        "x-oss-signature",
        "x-oss-access-key-id",
        "security-token",
        "q-signature",
        "q-ak",
        "q-key-time",
        "access_token",
        "refresh_token",
        "session_token",
        "secret_access_key",
        "client_secret",
        "api_key",
        "private_key",
        "password",
        "passwd",
    ];

    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'?' || bytes[i] == b'&' {
            out.push(bytes[i] as char);
            i += 1;
            let key_start = i;
            let mut eq_pos = None;
            let mut j = i;
            while j < bytes.len() && !matches!(bytes[j], b'&' | b'#') && !is_url_delim(bytes[j]) {
                if bytes[j] == b'=' && eq_pos.is_none() {
                    eq_pos = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(eq) = eq_pos {
                let key = &input[key_start..eq];
                let should_redact = REDACT_KEYS
                    .iter()
                    .any(|candidate| key.eq_ignore_ascii_case(candidate));
                if should_redact {
                    out.push_str(key);
                    out.push('=');
                    out.push_str(REDACTED);
                    let mut val_end = eq + 1;
                    while val_end < bytes.len()
                        && !matches!(bytes[val_end], b'&' | b'#')
                        && !is_url_delim(bytes[val_end])
                    {
                        val_end += 1;
                    }
                    i = val_end;
                    continue;
                }
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Class 1 (bare values): Redacts bare `AWS4-HMAC-SHA256 ...`, `Bearer <tok>`,
/// and `Basic <base64>` credentials even outside an explicit `Authorization:` header.
fn redact_bare_auth_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let prev_is_word = i > 0 && is_word_byte(bytes[i - 1]);
        if !prev_is_word {
            // Bare SigV4 signature string: `AWS4-HMAC-SHA256 Credential=...`
            if starts_with_ascii_ci(&input[i..], "AWS4-HMAC-SHA256 ") {
                out.push_str("AWS4-HMAC-SHA256 ");
                out.push_str(REDACTED);
                let mut end = i + "AWS4-HMAC-SHA256 ".len();
                while end < bytes.len() && !matches!(bytes[end], b'\n' | b'\r' | b'"' | b'\'') {
                    end += 1;
                }
                i = end;
                continue;
            }
            // Bare `Bearer <token>`
            if starts_with_ascii_ci(&input[i..], "Bearer ") {
                let tok_start = i + "Bearer ".len();
                let tok_end = scan_unquoted_token(bytes, tok_start);
                let tok = &input[tok_start..tok_end];
                if tok.len() >= 6 && tok != REDACTED {
                    out.push_str(&input[i..tok_start]);
                    out.push_str(REDACTED);
                    i = tok_end;
                    continue;
                }
            }
            // Bare `Basic <base64>` (require base64 shape to avoid redacting normal prose)
            if starts_with_ascii_ci(&input[i..], "Basic ") {
                let tok_start = i + "Basic ".len();
                let tok_end = scan_unquoted_token(bytes, tok_start);
                let tok = &input[tok_start..tok_end];
                if looks_like_basic_b64(tok) {
                    out.push_str(&input[i..tok_start]);
                    out.push_str(REDACTED);
                    i = tok_end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn looks_like_basic_b64(tok: &str) -> bool {
    if tok.len() < 8 || tok == REDACTED {
        return false;
    }
    if !tok
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    {
        return false;
    }
    let has_upper = tok.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = tok.bytes().any(|b| b.is_ascii_lowercase());
    let has_digit_or_pad = tok
        .bytes()
        .any(|b| b.is_ascii_digit() || matches!(b, b'=' | b'+' | b'/'));
    (has_upper && has_lower && has_digit_or_pad) || tok.ends_with('=')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_redacts_all_seven_secret_classes_and_preserves_amz_date_expires() {
        // 1. Authorization / Proxy-Authorization / bare SigV4 / Basic / Bearer
        let auth = "Authorization: AWS4-HMAC-SHA256 Credential=AKIA123/20260101/us-east-1/s3/aws4_request, SignedHeaders=host, Signature=deadbeef\n\
                    Proxy-Authorization: Basic dXNlcjpwYXNzMTIz\n\
                    header Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig and bare Basic YWxpY2U6c2VjcmV0==";
        let clean = sanitize_for_log(auth);
        assert!(!clean.contains("AKIA123"), "{clean}");
        assert!(!clean.contains("deadbeef"), "{clean}");
        assert!(!clean.contains("dXNlcjpwYXNzMTIz"), "{clean}");
        assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"), "{clean}");
        assert!(!clean.contains("YWxpY2U6c2VjcmV0"), "{clean}");
        assert!(clean.contains("[redacted]"), "{clean}");

        // Normal English prose starting with "Basic" stays readable.
        assert_eq!(
            sanitize_for_log("Basic configuration completed"),
            "Basic configuration completed"
        );

        // 2. Cookie / Set-Cookie
        let cookies = "Cookie: sid=supersecret; pref=1\nSet-Cookie: session=xyz999; HttpOnly";
        let clean_cookies = sanitize_for_log(cookies);
        assert!(!clean_cookies.contains("supersecret"), "{clean_cookies}");
        assert!(!clean_cookies.contains("xyz999"), "{clean_cookies}");

        // 3. X-Amz-* headers & query params
        let amz = "X-Amz-Security-Token: FwoGZXIvYXdzEBYa\n\
                   \"x-amz-signature\": \"abcdef0123456789\"";
        let clean_amz = sanitize_for_log(amz);
        assert!(!clean_amz.contains("FwoGZXIvYXdzEBYa"), "{clean_amz}");
        assert!(!clean_amz.contains("abcdef0123456789"), "{clean_amz}");

        // 4. STS XML & JSON fields
        let sts = "<Credentials><SecretAccessKey>wJalrXUtnFEMI/K7MDENG</SecretAccessKey>\
                   <SessionToken>IQoJb3JpZ2luX2Vj</SessionToken></Credentials>\n\
                   {\"secret_access_key\": \"mysecret\", \"password\": \"p@ss123\", \"access_token\": \"tok_abc\"}";
        let clean_sts = sanitize_for_log(sts);
        assert!(!clean_sts.contains("wJalrXUtnFEMI"), "{clean_sts}");
        assert!(!clean_sts.contains("IQoJb3JpZ2luX2Vj"), "{clean_sts}");
        assert!(!clean_sts.contains("mysecret"), "{clean_sts}");
        assert!(!clean_sts.contains("p@ss123"), "{clean_sts}");
        assert!(!clean_sts.contains("tok_abc"), "{clean_sts}");

        // 5. x-amz-copy-source & KMS key id
        let copy_kms = "x-amz-copy-source: /private-bucket/top-secret.pdf\n\
                        x-amz-server-side-encryption-aws-kms-key-id: arn:aws:kms:us-east-1:111122223333:key/secret-uuid";
        let clean_copy = sanitize_for_log(copy_kms);
        assert!(!clean_copy.contains("top-secret.pdf"), "{clean_copy}");
        assert!(!clean_copy.contains("secret-uuid"), "{clean_copy}");

        // 6. URL userinfo (percent-encoded & token-only)
        let urls = "connecting via http://alice:p%40ss%3A1@proxy.corp:8080 and https://ghp_secrettoken@api.example.com/v1";
        let clean_urls = sanitize_for_log(urls);
        assert!(!clean_urls.contains("alice"), "{clean_urls}");
        assert!(!clean_urls.contains("p%40ss"), "{clean_urls}");
        assert!(!clean_urls.contains("ghp_secrettoken"), "{clean_urls}");
        assert!(
            clean_urls.contains("http://[redacted]@proxy.corp:8080"),
            "{clean_urls}"
        );
        assert!(
            clean_urls.contains("https://[redacted]@api.example.com/v1"),
            "{clean_urls}"
        );

        // 7. Presigned URL query parameters (preserving X-Amz-Date and X-Amz-Expires)
        let presigned = "https://bucket.s3.amazonaws.com/report.pdf?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7%2F20260101%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20260101T000000Z&X-Amz-Expires=3600&X-Amz-Security-Token=IQoJb3JpZ2lu&X-Amz-Signature=deadbeef1234";
        let clean_pre = sanitize_for_log(presigned);
        assert!(!clean_pre.contains("AKIAIOSFODNN7"), "{clean_pre}");
        assert!(!clean_pre.contains("IQoJb3JpZ2lu"), "{clean_pre}");
        assert!(!clean_pre.contains("deadbeef1234"), "{clean_pre}");
        assert!(
            clean_pre.contains("X-Amz-Date=20260101T000000Z"),
            "{clean_pre}"
        );
        assert!(clean_pre.contains("X-Amz-Expires=3600"), "{clean_pre}");

        // 8. Prefixed/variant credential fields and unquoted passphrases with spaces
        let extra = "aws_secret_access_key=TopSecretAwsKey client_secret=CS123 api_key=AK999\npassword: my secret pass phrase\nhttps://x.test/f?aws_secret_access_key=QuerySecret&X-Amz-Expires=900";
        let clean_extra = sanitize_for_log(extra);
        assert!(!clean_extra.contains("TopSecretAwsKey"), "{clean_extra}");
        assert!(!clean_extra.contains("CS123"), "{clean_extra}");
        assert!(!clean_extra.contains("AK999"), "{clean_extra}");
        assert!(
            !clean_extra.contains("my secret pass phrase"),
            "{clean_extra}"
        );
        assert!(!clean_extra.contains("QuerySecret"), "{clean_extra}");
        assert!(clean_extra.contains("X-Amz-Expires=900"), "{clean_extra}");
    }

    #[test]
    fn rolling_writer_rotates_and_enforces_unix_0600_permissions() {
        let dir = std::env::temp_dir().join(format!(
            "supas3-log-rotate-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let mut writer = RollingFileWriter::new(dir.clone(), 1024, 3);
        let payload = "x".repeat(400);
        for idx in 0..10 {
            writer.write_line(&format!("line-{idx}-{payload}"));
        }
        writer.flush();

        assert!(dir.join(LOG_FILE_NAME).exists());
        assert!(dir.join(format!("{LOG_FILE_NAME}.1")).exists());
        assert!(dir.join(format!("{LOG_FILE_NAME}.2")).exists());
        assert!(dir.join(format!("{LOG_FILE_NAME}.3")).exists());
        assert!(!dir.join(format!("{LOG_FILE_NAME}.4")).exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(dir.join(LOG_FILE_NAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reentrancy_guard_blocks_recursive_logging_without_deadlock() {
        let g1 = ReentrancyGuard::try_enter();
        assert!(g1.is_some());
        assert!(
            ReentrancyGuard::try_enter().is_none(),
            "recursive log entry on the same thread must be ignored without blocking"
        );
        drop(g1);
        assert!(ReentrancyGuard::try_enter().is_some());
    }

    #[test]
    fn panic_log_writes_sanitized_report_with_private_permissions() {
        let dir = std::env::temp_dir().join(format!(
            "supas3-panic-log-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let logs = log_dir(&dir);
        ensure_private_dir(&logs).unwrap();
        let raw = "panicked at https://alice:s3cr3t@proxy.corp:8080?X-Amz-Signature=deadbeef&X-Amz-Expires=600";
        let sanitized = sanitize_for_log(raw);
        let panic_path = logs.join(PANIC_LOG_FILE_NAME);
        write_private_overwrite(&panic_path, sanitized.as_bytes()).unwrap();

        let written = fs::read_to_string(&panic_path).unwrap();
        assert!(!written.contains("s3cr3t"));
        assert!(!written.contains("deadbeef"));
        assert!(written.contains("X-Amz-Expires=600"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&panic_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
