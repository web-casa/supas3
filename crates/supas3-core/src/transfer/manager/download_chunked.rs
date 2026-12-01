// SPDX-License-Identifier: AGPL-3.0-or-later
//! Concurrent multi-range downloads for large objects with a single-writer
//! actor, barrier-ordered chunked resume checkpoints, and cooperative shutdown.

use super::{TransferManager, METADATA_REQUEST_TIMEOUT, MULTIPART_PART_CONCURRENCY};
use crate::credentials::Profile;
use crate::error::{AppError, Result};
use crate::fsutil::FileIdentity;
use crate::s3::S3ClientManager;
use crate::transfer::download::DownloadCommitter;
use crate::transfer::resume::{
    chunk_bounds, chunk_count, discard_chunked_download, is_strong_etag, matches_range, may_keep,
    next_chunk_cancellable, ChunkedDownloadResume, ResumeState,
};
use crate::transfer::speed::SharedRateLimiter;
use crate::transfer::{TransferJob, TransferStatus};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::operation::get_object::GetObjectOutput;
use aws_sdk_s3::Client;
use bytes::Bytes;
use sha2::Digest as _;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Notify, RwLock};

/// Number of newly completed chunks between periodic barrier checkpoints.
const CHECKPOINT_BATCH_CHUNKS: usize = 8;
/// Bounded command queue capacity for the writer actor (backpressure).
const WRITER_QUEUE_CAPACITY: usize = 32;
/// Maximum slice sent per `WriterCmd::Write` to keep memory bounded.
const WRITER_SLICE_BYTES: usize = 256 * 1024;
/// Fallback deadline when waiting for cancelled range workers to exit.
const WORKER_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) enum FreshDownloadAction {
    /// Completed via concurrent multi-range download (committed and marked Completed).
    Completed,
    /// Proceed with standard single-stream `GetObject` using the resolved client.
    SingleStream(Client),
    /// Server ignored `Range` on chunk 0 and returned the full `200 OK` body;
    /// reuse this response directly in single-stream download with zero wasted request.
    ReuseSingleStreamResponse(Box<GetObjectOutput>),
}

pub(super) enum ChunkedResumeAction {
    /// Completed via resumed multi-range download (committed and marked Completed).
    Completed,
    /// Kept chunked state was missing/stale/invalid and has been cleaned up;
    /// start a fresh download.
    RestartFresh,
}

enum WriterCmd {
    Write {
        offset: u64,
        data: Bytes,
    },
    FlushChunk {
        reply: oneshot::Sender<std::io::Result<()>>,
    },
    CheckpointBarrier {
        reply: oneshot::Sender<std::io::Result<FileIdentity>>,
    },
    SyncAndClose {
        parent: cap_std::fs::Dir,
        temporary_name: String,
        reply: oneshot::Sender<std::io::Result<FileIdentity>>,
    },
    FinishAndClose {
        compute_sha256: bool,
        expected_total: u64,
        reply: oneshot::Sender<std::io::Result<Option<String>>>,
    },
    AbortAndClose,
}

struct WriterActor {
    tx: Option<mpsc::Sender<WriterCmd>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl WriterActor {
    fn spawn(file: std::fs::File) -> Self {
        let (tx, mut rx) = mpsc::channel::<WriterCmd>(WRITER_QUEUE_CAPACITY);
        let handle = tokio::task::spawn_blocking(move || {
            let mut file = Some(file);
            let mut sticky_err: Option<std::io::Error> = None;

            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    WriterCmd::Write { offset, data } => {
                        if sticky_err.is_some() {
                            continue;
                        }
                        if let Some(f) = file.as_mut() {
                            if let Err(err) = f
                                .seek(SeekFrom::Start(offset))
                                .and_then(|_| f.write_all(&data))
                            {
                                sticky_err = Some(err);
                            }
                        }
                    }
                    WriterCmd::FlushChunk { reply } => {
                        let result = if let Some(err) = sticky_err.as_ref() {
                            Err(std::io::Error::new(err.kind(), err.to_string()))
                        } else if let Some(f) = file.as_mut() {
                            f.flush()
                        } else {
                            Err(std::io::Error::other("Writer file already closed"))
                        };
                        let _ = reply.send(result);
                    }
                    WriterCmd::CheckpointBarrier { reply } => {
                        let result = if let Some(err) = sticky_err.as_ref() {
                            Err(std::io::Error::new(err.kind(), err.to_string()))
                        } else if let Some(f) = file.as_mut() {
                            f.flush()
                                .and_then(|()| f.sync_data())
                                .and_then(|()| FileIdentity::of_file(f))
                        } else {
                            Err(std::io::Error::other("Writer file already closed"))
                        };
                        let _ = reply.send(result);
                    }
                    WriterCmd::SyncAndClose {
                        parent,
                        temporary_name,
                        reply,
                    } => {
                        let result = if let Some(err) = sticky_err.take() {
                            drop(file.take());
                            Err(err)
                        } else if let Some(mut f) = file.take() {
                            let pre_close = f
                                .flush()
                                .and_then(|()| f.sync_data())
                                .and_then(|()| FileIdentity::of_file(&f));
                            // Close the writable handle BEFORE reading the kept
                            // identity so Windows NTFS completes `IRP_MJ_CLEANUP`
                            // and finalizes `ChangeTime`.
                            drop(f);
                            pre_close.and_then(|id| {
                                DownloadCommitter::verify_closed_identity(
                                    &parent,
                                    &temporary_name,
                                    id.volume,
                                    id.index,
                                )
                            })
                        } else {
                            Err(std::io::Error::other("Writer file already closed"))
                        };
                        let _ = reply.send(result);
                        break;
                    }
                    WriterCmd::FinishAndClose {
                        compute_sha256,
                        expected_total,
                        reply,
                    } => {
                        let result = if let Some(err) = sticky_err.take() {
                            drop(file.take());
                            Err(err)
                        } else if let Some(mut f) = file.take() {
                            let res = f.flush().and_then(|()| f.sync_all()).and_then(|()| {
                                if !compute_sha256 {
                                    return Ok(None);
                                }
                                f.seek(SeekFrom::Start(0))?;
                                let mut hasher = sha2::Sha256::new();
                                let mut buf = vec![0u8; 256 * 1024];
                                let mut seen = 0u64;
                                loop {
                                    let n = f.read(&mut buf)?;
                                    if n == 0 {
                                        break;
                                    }
                                    hasher.update(&buf[..n]);
                                    seen = seen.saturating_add(n as u64);
                                }
                                if seen != expected_total {
                                    return Err(std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        format!(
                                            "Downloaded temporary file length ({seen}) did not match expected size ({expected_total})."
                                        ),
                                    ));
                                }
                                Ok(Some(format!("{:x}", hasher.finalize())))
                            });
                            drop(f);
                            res
                        } else {
                            Err(std::io::Error::other("Writer file already closed"))
                        };
                        let _ = reply.send(result);
                        break;
                    }
                    WriterCmd::AbortAndClose => {
                        drop(file.take());
                        break;
                    }
                }
            }
            // Guarantee OS file handle is closed before the blocking task exits.
            drop(file.take());
        });
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    fn sender(&self) -> mpsc::Sender<WriterCmd> {
        self.tx
            .as_ref()
            .expect("writer actor must still be running")
            .clone()
    }

    async fn checkpoint_barrier(&self) -> Result<FileIdentity> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| AppError::IoError("Download writer is closed".into()))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(WriterCmd::CheckpointBarrier { reply: reply_tx })
            .await
            .map_err(|_| AppError::IoError("Download writer stopped unexpectedly".into()))?;
        reply_rx
            .await
            .map_err(|_| AppError::IoError("Download writer dropped barrier reply".into()))?
            .map_err(Into::into)
    }

    async fn sync_and_close(
        mut self,
        parent: cap_std::fs::Dir,
        temporary_name: String,
    ) -> Result<FileIdentity> {
        let result = if let Some(tx) = self.tx.take() {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(WriterCmd::SyncAndClose {
                parent,
                temporary_name,
                reply: reply_tx,
            })
            .await
            .map_err(|_| AppError::IoError("Download writer stopped unexpectedly".into()))?;
            reply_rx
                .await
                .map_err(|_| AppError::IoError("Download writer dropped sync reply".into()))?
                .map_err(AppError::from)
        } else {
            Err(AppError::IoError("Download writer already closed".into()))
        };
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
        result
    }

    async fn finish_and_close(
        mut self,
        compute_sha256: bool,
        expected_total: u64,
    ) -> Result<Option<String>> {
        let result = if let Some(tx) = self.tx.take() {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(WriterCmd::FinishAndClose {
                compute_sha256,
                expected_total,
                reply: reply_tx,
            })
            .await
            .map_err(|_| AppError::IoError("Download writer stopped unexpectedly".into()))?;
            reply_rx
                .await
                .map_err(|_| AppError::IoError("Download writer dropped finish reply".into()))?
                .map_err(AppError::from)
        } else {
            Err(AppError::IoError("Download writer already closed".into()))
        };
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
        result
    }

    async fn abort_and_close(mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WriterCmd::AbortAndClose).await;
            drop(tx);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

pub(super) fn multi_range_chunk_size(total: u64, threshold: u64) -> u64 {
    if threshold < 8 * 1024 * 1024 {
        // Test-configured low threshold: split cleanly into >= 4 chunks.
        return (threshold / 4).max(1);
    }
    if total >= 512 * 1024 * 1024 {
        16 * 1024 * 1024
    } else {
        8 * 1024 * 1024
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkErrorKind {
    Definitive,
    ObjectChanged,
    TransientOrStopped,
}

enum ChunkOutcome {
    Done {
        index: u32,
        length: u64,
        sha256: String,
    },
    Failed {
        index: u32,
        kind: ChunkErrorKind,
        error: AppError,
    },
}

fn is_definitive_http_status(status: Option<u16>) -> bool {
    status.is_some_and(|code| code < 500 && code != 408 && code != 429)
}

async fn await_or_cancel<T>(
    job: &TransferJob,
    future: impl std::future::Future<Output = T>,
) -> Result<T> {
    await_or_stop(job, None, future).await
}

async fn await_or_stop<T>(
    job: &TransferJob,
    local_stop: Option<(&AtomicBool, &Notify)>,
    future: impl std::future::Future<Output = T>,
) -> Result<T> {
    let notified = job.cancel_notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if job.progress.lock().unwrap().cancelled {
        return Err(AppError::ConfigError("The download was stopped".into()));
    }
    if let Some((flag, notify)) = local_stop {
        let local_notified = notify.notified();
        tokio::pin!(local_notified);
        local_notified.as_mut().enable();
        if flag.load(Ordering::Acquire) {
            return Err(AppError::ConfigError("The download was stopped".into()));
        }
        tokio::select! {
            biased;
            _ = notified => Err(AppError::ConfigError("The download was stopped".into())),
            _ = local_notified => Err(AppError::ConfigError("The download was stopped".into())),
            output = future => Ok(output),
        }
    } else {
        tokio::select! {
            biased;
            _ = notified => Err(AppError::ConfigError("The download was stopped".into())),
            output = future => Ok(output),
        }
    }
}

async fn pace_chunk(
    limiter: Option<&SharedRateLimiter>,
    job: &TransferJob,
    local_stop: Option<(&AtomicBool, &Notify)>,
    bytes: u64,
) -> Result<()> {
    let Some(limiter) = limiter else {
        return Ok(());
    };
    let Some(deadline) = limiter.reserve(bytes) else {
        return Ok(());
    };
    await_or_stop(job, local_stop, tokio::time::sleep_until(deadline)).await
}

#[allow(clippy::too_many_arguments)]
async fn send_chunk_stream_to_writer(
    mut body: aws_sdk_s3::primitives::ByteStream,
    writer_tx: &mpsc::Sender<WriterCmd>,
    job: &TransferJob,
    local_stop: (&AtomicBool, &Notify),
    limiter: Option<&SharedRateLimiter>,
    chunk_index: u32,
    start_offset: u64,
    expected_length: u64,
) -> std::result::Result<String, (ChunkErrorKind, AppError)> {
    let mut written = 0u64;
    let mut hasher = sha2::Sha256::new();
    let part_key = chunk_index as i32;
    loop {
        let (flag, notify) = local_stop;
        let local_notified = notify.notified();
        tokio::pin!(local_notified);
        local_notified.as_mut().enable();
        if flag.load(Ordering::Acquire) {
            return Err((
                ChunkErrorKind::TransientOrStopped,
                AppError::ConfigError("The download was stopped".into()),
            ));
        }
        let maybe_chunk = tokio::select! {
            biased;
            _ = local_notified => {
                return Err((
                    ChunkErrorKind::TransientOrStopped,
                    AppError::ConfigError("The download was stopped".into()),
                ));
            }
            step = next_chunk_cancellable(
                &mut body,
                &job.progress,
                &job.cancel_notify,
                METADATA_REQUEST_TIMEOUT,
            ) => step.map_err(|err| (ChunkErrorKind::TransientOrStopped, err))?,
        };
        let Some(bytes) = maybe_chunk else {
            break;
        };
        if bytes.is_empty() {
            continue;
        }
        let next = written.checked_add(bytes.len() as u64).ok_or_else(|| {
            (
                ChunkErrorKind::Definitive,
                AppError::S3Error("Download chunk length overflow".into()),
            )
        })?;
        if next > expected_length {
            return Err((
                ChunkErrorKind::Definitive,
                AppError::S3Error(format!(
                    "Range chunk {chunk_index} exceeded its declared length ({next} > {expected_length})"
                )),
            ));
        }
        hasher.update(&bytes);

        // Pace in small slices when rate-limited and write in bounded slices.
        if limiter.is_some() {
            let mut slice_offset = 0usize;
            while slice_offset < bytes.len() {
                let end = (slice_offset + 16 * 1024).min(bytes.len());
                let slice = bytes.slice(slice_offset..end);
                let len = slice.len() as u64;
                pace_chunk(limiter, job, Some(local_stop), len)
                    .await
                    .map_err(|err| (ChunkErrorKind::TransientOrStopped, err))?;
                writer_tx
                    .send(WriterCmd::Write {
                        offset: start_offset + written,
                        data: slice,
                    })
                    .await
                    .map_err(|_| {
                        (
                            ChunkErrorKind::Definitive,
                            AppError::IoError("Download writer stopped unexpectedly".into()),
                        )
                    })?;
                written += len;
                job.progress
                    .lock()
                    .unwrap()
                    .update_part(part_key, written, len);
                slice_offset = end;
            }
        } else {
            let mut slice_offset = 0usize;
            while slice_offset < bytes.len() {
                let end = (slice_offset + WRITER_SLICE_BYTES).min(bytes.len());
                let slice = bytes.slice(slice_offset..end);
                let len = slice.len() as u64;
                writer_tx
                    .send(WriterCmd::Write {
                        offset: start_offset + written,
                        data: slice,
                    })
                    .await
                    .map_err(|_| {
                        (
                            ChunkErrorKind::Definitive,
                            AppError::IoError("Download writer stopped unexpectedly".into()),
                        )
                    })?;
                written += len;
                job.progress
                    .lock()
                    .unwrap()
                    .update_part(part_key, written, len);
                slice_offset = end;
            }
        }
    }

    if written != expected_length {
        return Err((
            ChunkErrorKind::TransientOrStopped,
            AppError::S3Error(format!(
                "Range chunk {chunk_index} ended early ({written} of {expected_length} bytes)"
            )),
        ));
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    writer_tx
        .send(WriterCmd::FlushChunk { reply: reply_tx })
        .await
        .map_err(|_| {
            (
                ChunkErrorKind::Definitive,
                AppError::IoError("Download writer stopped unexpectedly".into()),
            )
        })?;
    reply_rx
        .await
        .map_err(|_| {
            (
                ChunkErrorKind::Definitive,
                AppError::IoError("Download writer dropped chunk flush reply".into()),
            )
        })?
        .map_err(|err| (ChunkErrorKind::Definitive, AppError::from(err)))?;
    let sha256: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(sha256)
}

impl TransferManager {
    /// Attempts to resume a download from a persisted `ChunkedDownloadResume`.
    pub(super) async fn resume_chunked_download(
        &self,
        client: &Client,
        job: &TransferJob,
    ) -> Result<ChunkedResumeAction> {
        let Some(ResumeState::ChunkedDownload(kept)) = self.take_resume(&job.id).await else {
            return Ok(ChunkedResumeAction::RestartFresh);
        };
        let Some(destination) = job.download_destination.as_ref() else {
            let _ = discard_chunked_download(&kept);
            return Ok(ChunkedResumeAction::RestartFresh);
        };
        let still_resumable = self
            .get_job(&job.id)
            .await
            .is_some_and(|current| may_keep(&current));
        let consistency_ok =
            job.version_id.is_some() || crate::s3::guard::enforces_conditional_get(client);
        if !still_resumable
            || !kept.is_valid()
            || kept.version_id != job.version_id
            || !consistency_ok
        {
            if kept.clean_shutdown {
                destination.discard(&kept.temporary_name, kept.file);
            } else {
                destination.discard_stale_inode(&kept.temporary_name, kept.file);
            }
            return Ok(ChunkedResumeAction::RestartFresh);
        }

        let reopen_destination = destination.clone();
        let reopen_kept = kept.clone();
        let reopened = tokio::task::spawn_blocking(move || {
            let (mut std_file, mut committer) = reopen_destination.reopen_chunked(
                &reopen_kept.temporary_name,
                reopen_kept.total,
                reopen_kept.file,
                reopen_kept.clean_shutdown,
            )?;
            if !reopen_kept.clean_shutdown {
                if let Err(err) = crate::transfer::download::verify_completed_chunk_hashes(
                    &mut std_file,
                    reopen_kept.total,
                    reopen_kept.chunk_size,
                    &reopen_kept.completed_chunks,
                    &reopen_kept.chunk_hashes,
                ) {
                    // Close the file before letting the caller safely clean up
                    // the stale inode-matched `.part` file.
                    committer.mark_kept();
                    drop(std_file);
                    drop(committer);
                    return Err(err);
                }
            }
            Ok((std_file, committer))
        })
        .await
        .map_err(|err| AppError::IoError(err.to_string()))?;

        let (std_file, committer) = match reopened {
            Ok(pair) => pair,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
                ) =>
            {
                log::warn!("Could not reopen kept chunked download: {error}");
                if error.kind() == std::io::ErrorKind::InvalidData {
                    destination.discard_stale_inode(&kept.temporary_name, kept.file);
                }
                return Ok(ChunkedResumeAction::RestartFresh);
            }
            Err(error) => {
                self.keep_resume(&job.id, ResumeState::ChunkedDownload(kept))
                    .await;
                return Err(error.into());
            }
        };

        let completed: BTreeSet<u32> = kept.completed_chunks.iter().copied().collect();
        let done_bytes = kept.done_bytes();
        if job.total_bytes != kept.total {
            self.update_job_total_size(&job.id, kept.total).await;
        }
        job.progress.lock().unwrap().reset_concurrent(0, done_bytes);
        self.update_job_progress(&job.id, done_bytes).await;

        match self
            .run_chunked_download_loop(
                client,
                job,
                std_file,
                committer,
                kept.total,
                kept.chunk_size,
                kept.etag,
                completed,
                kept.chunk_hashes,
                None,
                true,
            )
            .await
        {
            Ok(()) => Ok(ChunkedResumeAction::Completed),
            Err(ChunkedLoopExit::RestartFresh) => Ok(ChunkedResumeAction::RestartFresh),
            Err(ChunkedLoopExit::Error(err)) => Err(err),
        }
    }

    /// Probes a fresh large download for multi-range eligibility and executes
    /// it concurrently when safe, or falls back seamlessly to single-stream.
    pub(super) async fn try_fresh_chunked_download(
        &self,
        client: &Client,
        job: &TransferJob,
        s3_manager: &Arc<RwLock<S3ClientManager>>,
        profile: &Profile,
        resolved_region: Option<&str>,
    ) -> Result<FreshDownloadAction> {
        let threshold = self.multi_range_threshold();
        if job.total_bytes > 0 && job.total_bytes < threshold {
            return Ok(FreshDownloadAction::SingleStream(client.clone()));
        }
        if job.version_id.is_none() && !crate::s3::guard::enforces_conditional_get(client) {
            return Ok(FreshDownloadAction::SingleStream(client.clone()));
        }

        let head_res = await_or_cancel(
            job,
            tokio::time::timeout(
                METADATA_REQUEST_TIMEOUT,
                client
                    .head_object()
                    .bucket(&job.bucket)
                    .key(&job.key)
                    .set_version_id(job.version_id.clone())
                    .send(),
            ),
        )
        .await?;

        let (effective_client, head) = match head_res {
            Ok(Ok(head)) => (client.clone(), head),
            Err(_) => {
                return Err(AppError::S3Error(format!(
                    "Download timed out after {}s for s3://{}/{} with no response from S3 \
                     (check the endpoint, region, network/proxy, and TLS configuration)",
                    METADATA_REQUEST_TIMEOUT.as_secs(),
                    job.bucket,
                    job.key
                )));
            }
            Ok(Err(err)) => {
                log::warn!(
                    "download HEAD probe failed, attempting region discovery: {}",
                    DisplayErrorContext(&err)
                );
                let retry_client = {
                    let s3 = s3_manager.read().await;
                    s3.get_client(profile).await?.clone()
                };
                let new_region = crate::s3::get_bucket_region(&retry_client, &job.bucket)
                    .await
                    .ok();
                if let Some(new_region) = new_region.filter(|r| resolved_region != Some(r.as_str()))
                {
                    let discovered_client = {
                        let s3 = s3_manager.read().await;
                        s3.set_bucket_region(profile, &job.bucket, new_region.clone());
                        s3.get_client_for_region(profile, &new_region)
                            .await?
                            .clone()
                    };
                    let retry_head = await_or_cancel(
                        job,
                        tokio::time::timeout(
                            METADATA_REQUEST_TIMEOUT,
                            discovered_client
                                .head_object()
                                .bucket(&job.bucket)
                                .key(&job.key)
                                .set_version_id(job.version_id.clone())
                                .send(),
                        ),
                    )
                    .await?;
                    match retry_head {
                        Ok(Ok(head)) => (discovered_client, head),
                        // If HEAD is forbidden (e.g. GetObject-only policy), let
                        // standard single-stream GetObject handle it cleanly.
                        Ok(Err(_)) => {
                            return Ok(FreshDownloadAction::SingleStream(discovered_client));
                        }
                        Err(_) => {
                            return Err(AppError::S3Error(format!(
                                "Retry download timed out after {}s for s3://{}/{} with no response from S3",
                                METADATA_REQUEST_TIMEOUT.as_secs(),
                                job.bucket,
                                job.key
                            )));
                        }
                    }
                } else {
                    // Fall back to single-stream GetObject so GetObject-only
                    // permissions or provider-specific HEAD errors still work.
                    return Ok(FreshDownloadAction::SingleStream(client.clone()));
                }
            }
        };

        if let Some(expected) = &job.version_id {
            let answered = head.version_id().unwrap_or("null");
            if answered != expected {
                return Err(AppError::S3Error(format!(
                    "The service returned a different version of s3://{}/{} than the one asked for; nothing was saved.",
                    job.bucket, job.key
                )));
            }
        }

        crate::commands::operations::ensure_head_object_readable_for_read(
            head.storage_class().map(|s| s.as_str()),
            head.archive_status().map(|s| s.as_str()),
            head.restore(),
            "download this object",
        )?;

        if let Some(ds) = &job.download_sync {
            if !head
                .e_tag()
                .is_some_and(|actual| crate::s3::same_etag(actual, &ds.expected_etag))
                || head.content_length() != Some(ds.expected_size as i64)
            {
                return Err(AppError::S3Error(format!(
                    "Remote object s3://{}/{} changed since preview; preview again before syncing.",
                    job.bucket, job.key
                )));
            }
        }

        let size = head.content_length().filter(|n| *n >= 0).map(|n| n as u64);
        let etag = head.e_tag().filter(|e| is_strong_etag(e));
        let ranges_refused = head
            .accept_ranges()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("none"));
        let consistency_ok = job.version_id.is_some()
            || crate::s3::guard::enforces_conditional_get(&effective_client);

        let (Some(total), Some(etag)) = (size, etag) else {
            return Ok(FreshDownloadAction::SingleStream(effective_client));
        };
        if total < threshold || ranges_refused || !consistency_ok {
            return Ok(FreshDownloadAction::SingleStream(effective_client));
        }
        let chunk_size = multi_range_chunk_size(total, threshold);
        let Some(total_chunks) = chunk_count(total, chunk_size) else {
            return Ok(FreshDownloadAction::SingleStream(effective_client));
        };
        if total_chunks < 2 {
            return Ok(FreshDownloadAction::SingleStream(effective_client));
        }

        // Probe chunk 0 first before preallocating the sparse file so a server
        // that ignores `Range` (returning 200 OK) seamlessly reuses the stream.
        let (start0, len0) = chunk_bounds(0, total, chunk_size)
            .ok_or_else(|| AppError::ConfigError("Invalid chunk 0 bounds".into()))?;
        let end0 = start0 + len0 - 1;
        let first_res = await_or_cancel(
            job,
            tokio::time::timeout(
                METADATA_REQUEST_TIMEOUT,
                effective_client
                    .get_object()
                    .bucket(&job.bucket)
                    .key(&job.key)
                    .set_version_id(job.version_id.clone())
                    .range(format!("bytes={start0}-{end0}"))
                    .if_match(etag)
                    .send(),
            ),
        )
        .await?;

        let first_output = match first_res {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return Err(AppError::S3Error(format!(
                    "{}",
                    DisplayErrorContext(&error)
                )));
            }
            Err(_) => {
                return Err(AppError::S3Error(format!(
                    "Download timed out after {}s for s3://{}/{} with no response from S3",
                    METADATA_REQUEST_TIMEOUT.as_secs(),
                    job.bucket,
                    job.key
                )));
            }
        };

        if let Some(expected) = &job.version_id {
            let answered = first_output.version_id().unwrap_or("null");
            if answered != expected {
                return Err(AppError::S3Error(format!(
                    "The service returned a different version of s3://{}/{} than the one asked for; nothing was saved.",
                    job.bucket, job.key
                )));
            }
        }

        if !matches_range(
            first_output.content_range(),
            first_output.e_tag(),
            etag,
            start0,
            end0,
            total,
        ) {
            // If the server ignored Range and returned the full object body,
            // reuse this response directly in single-stream download.
            let full_ok = first_output.content_range().is_none()
                && first_output.content_length() == Some(total as i64)
                && first_output
                    .e_tag()
                    .is_some_and(|e| crate::s3::same_etag(e, etag));
            if full_ok {
                log::info!(
                    "Service ignored Range header for s3://{}/{}; falling back to single-stream download",
                    job.bucket,
                    job.key
                );
                return Ok(FreshDownloadAction::ReuseSingleStreamResponse(Box::new(
                    first_output,
                )));
            }
            return Err(AppError::S3Error(format!(
                "Unexpected ranged download response for s3://{}/{}; the object may have changed.",
                job.bucket, job.key
            )));
        }

        let destination = job.download_destination.as_ref().ok_or_else(|| {
            AppError::IoError("Missing download destination. Queue the download again.".into())
        })?;
        let (std_file, committer) = destination.begin_chunked(total)?;
        if job.total_bytes != total {
            self.update_job_total_size(&job.id, total).await;
        }
        job.progress.lock().unwrap().reset_concurrent(0, 0);

        match self
            .run_chunked_download_loop(
                &effective_client,
                job,
                std_file,
                committer,
                total,
                chunk_size,
                etag.to_string(),
                BTreeSet::new(),
                BTreeMap::new(),
                Some(first_output),
                false,
            )
            .await
        {
            Ok(()) => Ok(FreshDownloadAction::Completed),
            Err(ChunkedLoopExit::RestartFresh) => {
                Ok(FreshDownloadAction::SingleStream(effective_client))
            }
            Err(ChunkedLoopExit::Error(err)) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_chunked_download_loop(
        &self,
        client: &Client,
        job: &TransferJob,
        std_file: std::fs::File,
        mut committer: DownloadCommitter,
        total: u64,
        chunk_size: u64,
        etag: String,
        mut completed: BTreeSet<u32>,
        mut chunk_hashes: BTreeMap<u32, String>,
        mut prefetched_chunk0: Option<GetObjectOutput>,
        resuming: bool,
    ) -> std::result::Result<(), ChunkedLoopExit> {
        let total_chunks = chunk_count(total, chunk_size).ok_or_else(|| {
            ChunkedLoopExit::Error(AppError::ConfigError(
                "Invalid chunked download plan".into(),
            ))
        })?;
        let writer = WriterActor::spawn(std_file);
        let rate = job.bandwidth_limit.unwrap_or(0);
        let limiter = (rate > 0).then(|| Arc::new(SharedRateLimiter::new(rate)));
        let local_stop_flag = Arc::new(AtomicBool::new(false));
        let local_stop_notify = Arc::new(Notify::new());

        let mut remaining: VecDeque<u32> = (0..total_chunks)
            .filter(|idx| !completed.contains(idx))
            .collect();
        let mut in_flight: tokio::task::JoinSet<ChunkOutcome> = tokio::task::JoinSet::new();
        let mut stop_spawning = false;
        let mut draining_for_barrier = false;
        let mut chunks_since_checkpoint = 0usize;
        let mut new_chunks_completed = 0usize;
        let mut had_definitive_error = false;
        let mut had_transient_error = false;
        let mut object_changed_before_progress = false;
        let mut first_error: Option<AppError> = None;

        while (!stop_spawning && !remaining.is_empty()) || !in_flight.is_empty() {
            while !stop_spawning
                && !draining_for_barrier
                && in_flight.len() < MULTIPART_PART_CONCURRENCY
                && !remaining.is_empty()
            {
                if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
                    stop_spawning = true;
                    first_error.get_or_insert(err);
                    break;
                }
                let slot = match await_or_cancel(job, self.acquire_part_slot()).await {
                    Ok(slot) => slot,
                    Err(err) => {
                        stop_spawning = true;
                        first_error.get_or_insert(err);
                        break;
                    }
                };
                if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
                    drop(slot);
                    stop_spawning = true;
                    first_error.get_or_insert(err);
                    break;
                }

                let index = remaining.pop_front().unwrap();
                let (offset, length) = chunk_bounds(index, total, chunk_size).unwrap();
                let end = offset + length - 1;
                let client = client.clone();
                let job_clone = job.clone();
                let etag_clone = etag.clone();
                let writer_tx = writer.sender();
                let limiter_clone = limiter.clone();
                let stop_flag = local_stop_flag.clone();
                let stop_notify = local_stop_notify.clone();
                let prefetched = if index == 0 {
                    prefetched_chunk0.take()
                } else {
                    None
                };

                in_flight.spawn(async move {
                    let _slot = slot;
                    let output = match prefetched {
                        Some(output) => output,
                        None => {
                            let send_res = await_or_stop(
                                &job_clone,
                                Some((&stop_flag, &stop_notify)),
                                tokio::time::timeout(
                                    METADATA_REQUEST_TIMEOUT,
                                    client
                                        .get_object()
                                        .bucket(&job_clone.bucket)
                                        .key(&job_clone.key)
                                        .set_version_id(job_clone.version_id.clone())
                                        .range(format!("bytes={offset}-{end}"))
                                        .if_match(&etag_clone)
                                        .send(),
                                ),
                            )
                            .await;
                            match send_res {
                                Ok(Ok(Ok(output))) => output,
                                Ok(Ok(Err(error))) => {
                                    let status =
                                        error.raw_response().map(|raw| raw.status().as_u16());
                                    let cancelled = job_clone.progress.lock().unwrap().cancelled;
                                    let kind = if cancelled {
                                        ChunkErrorKind::TransientOrStopped
                                    } else if matches!(status, Some(404 | 412 | 416)) {
                                        ChunkErrorKind::ObjectChanged
                                    } else if is_definitive_http_status(status) {
                                        ChunkErrorKind::Definitive
                                    } else {
                                        ChunkErrorKind::TransientOrStopped
                                    };
                                    return ChunkOutcome::Failed {
                                        index,
                                        kind,
                                        error: AppError::S3Error(format!(
                                            "Range download failed at chunk {} for s3://{}/{}: {}",
                                            index,
                                            job_clone.bucket,
                                            job_clone.key,
                                            DisplayErrorContext(&error)
                                        )),
                                    };
                                }
                                Ok(Err(_)) => {
                                    return ChunkOutcome::Failed {
                                        index,
                                        kind: ChunkErrorKind::TransientOrStopped,
                                        error: AppError::S3Error(format!(
                                            "Range download timed out after {}s at chunk {} for s3://{}/{}",
                                            METADATA_REQUEST_TIMEOUT.as_secs(),
                                            index,
                                            job_clone.bucket,
                                            job_clone.key
                                        )),
                                    };
                                }
                                Err(stopped) => {
                                    return ChunkOutcome::Failed {
                                        index,
                                        kind: ChunkErrorKind::TransientOrStopped,
                                        error: stopped,
                                    };
                                }
                            }
                        }
                    };

                    if let Some(expected) = &job_clone.version_id {
                        let answered = output.version_id().unwrap_or("null");
                        if answered != expected {
                            return ChunkOutcome::Failed {
                                index,
                                kind: ChunkErrorKind::ObjectChanged,
                                error: AppError::S3Error(format!(
                                    "The service returned a different version of s3://{}/{} while downloading.",
                                    job_clone.bucket, job_clone.key
                                )),
                            };
                        }
                    }

                    if !matches_range(
                        output.content_range(),
                        output.e_tag(),
                        &etag_clone,
                        offset,
                        end,
                        total,
                    ) {
                        return ChunkOutcome::Failed {
                            index,
                            kind: ChunkErrorKind::ObjectChanged,
                            error: AppError::S3Error(format!(
                                "Object changed or returned an invalid byte range at chunk {} for s3://{}/{}",
                                index, job_clone.bucket, job_clone.key
                            )),
                        };
                    }

                    match send_chunk_stream_to_writer(
                        output.body,
                        &writer_tx,
                        &job_clone,
                        (&stop_flag, &stop_notify),
                        limiter_clone.as_deref(),
                        index,
                        offset,
                        length,
                    )
                    .await
                    {
                        Ok(sha256) => ChunkOutcome::Done {
                            index,
                            length,
                            sha256,
                        },
                        Err((kind, error)) => ChunkOutcome::Failed { index, kind, error },
                    }
                });
            }

            // Wait for the next worker to complete, with bounded fallback if
            // we are draining after cancellation/error.
            let joined = if stop_spawning {
                match tokio::time::timeout(WORKER_DRAIN_TIMEOUT, in_flight.join_next()).await {
                    Ok(Some(res)) => Some(res),
                    Ok(None) => None,
                    Err(_) => {
                        in_flight.abort_all();
                        while in_flight.join_next().await.is_some() {}
                        None
                    }
                }
            } else {
                in_flight.join_next().await
            };

            let Some(joined) = joined else {
                break;
            };

            match joined {
                Ok(ChunkOutcome::Done {
                    index,
                    length,
                    sha256,
                }) => {
                    completed.insert(index);
                    chunk_hashes.insert(index, sha256);
                    new_chunks_completed += 1;
                    chunks_since_checkpoint += 1;
                    {
                        let mut progress = job.progress.lock().unwrap();
                        progress.confirm_part(index as i32, length);
                    }
                    if !stop_spawning {
                        let current_pos = job.progress.lock().unwrap().position;
                        self.update_job_progress(&job.id, current_pos).await;
                        if chunks_since_checkpoint >= CHECKPOINT_BATCH_CHUNKS
                            && !remaining.is_empty()
                        {
                            draining_for_barrier = true;
                        }
                    }
                }
                Ok(ChunkOutcome::Failed { index, kind, error }) => {
                    job.progress.lock().unwrap().clear_part(index as i32);
                    match kind {
                        ChunkErrorKind::Definitive => had_definitive_error = true,
                        ChunkErrorKind::ObjectChanged => {
                            had_definitive_error = true;
                            if resuming && new_chunks_completed == 0 {
                                object_changed_before_progress = true;
                            }
                        }
                        ChunkErrorKind::TransientOrStopped => had_transient_error = true,
                    }
                    if !stop_spawning {
                        stop_spawning = true;
                        local_stop_flag.store(true, Ordering::Release);
                        local_stop_notify.notify_waiters();
                    }
                    first_error.get_or_insert(error);
                }
                Err(join_error) => {
                    had_transient_error = true;
                    if !stop_spawning {
                        stop_spawning = true;
                        local_stop_flag.store(true, Ordering::Release);
                        local_stop_notify.notify_waiters();
                    }
                    first_error.get_or_insert(AppError::S3Error(format!(
                        "Download range worker failed unexpectedly: {join_error}"
                    )));
                }
            }

            // Synchronous checkpoint barrier: only runs when zero range workers
            // are in flight so no write can mutate `FileIdentity` after sync.
            if draining_for_barrier && in_flight.is_empty() && !stop_spawning {
                draining_for_barrier = false;
                chunks_since_checkpoint = 0;
                if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
                    stop_spawning = true;
                    first_error.get_or_insert(err);
                    continue;
                }
                match writer.checkpoint_barrier().await {
                    Ok(identity) => {
                        if let Some(folder) = Path::new(&job.local_path).parent() {
                            let state = ChunkedDownloadResume {
                                folder: folder.to_path_buf(),
                                temporary_name: committer.temporary_name().to_string(),
                                total,
                                chunk_size,
                                etag: etag.clone(),
                                version_id: job.version_id.clone(),
                                completed_chunks: completed.iter().copied().collect(),
                                file: identity,
                                clean_shutdown: false,
                                chunk_hashes: chunk_hashes.clone(),
                            };
                            self.checkpoint_chunked_download(&job.id, state, true).await;
                        }
                    }
                    Err(err) => {
                        had_definitive_error = true;
                        stop_spawning = true;
                        first_error.get_or_insert(err);
                    }
                }
            }
        }

        // All range workers have exited; only the single writer actor holds the file handle.
        if let Some(error) = first_error {
            if object_changed_before_progress {
                writer.abort_and_close().await;
                self.clear_resume(&job.id).await;
                drop(committer);
                return Err(ChunkedLoopExit::RestartFresh);
            }

            let current = self.get_job(&job.id).await;
            let paused = current
                .as_ref()
                .is_some_and(|c| c.status == TransferStatus::Paused);
            let recoverable = paused
                || (had_transient_error
                    && current
                        .as_ref()
                        .is_some_and(|c| c.status == TransferStatus::InProgress));
            let may_keep_now = current.as_ref().is_some_and(may_keep)
                && !had_definitive_error
                && !completed.is_empty()
                && recoverable;

            if may_keep_now {
                if let Some(folder) = Path::new(&job.local_path).parent() {
                    let close_res = match committer.try_clone_parent() {
                        Ok(parent) => {
                            writer
                                .sync_and_close(parent, committer.temporary_name().to_string())
                                .await
                        }
                        Err(err) => {
                            writer.abort_and_close().await;
                            Err(AppError::from(err))
                        }
                    };
                    match close_res {
                        Ok(identity) => {
                            let kept = ChunkedDownloadResume {
                                folder: folder.to_path_buf(),
                                temporary_name: committer.temporary_name().to_string(),
                                total,
                                chunk_size,
                                etag,
                                version_id: job.version_id.clone(),
                                completed_chunks: completed.iter().copied().collect(),
                                file: identity,
                                clean_shutdown: true,
                                chunk_hashes,
                            };
                            if self
                                .keep_resume(&job.id, ResumeState::ChunkedDownload(kept))
                                .await
                            {
                                committer.mark_kept();
                            }
                            drop(committer);
                            return Err(ChunkedLoopExit::Error(error));
                        }
                        Err(sync_err) => {
                            log::warn!(
                                "Could not sync chunked download temporary file for resume: {sync_err}"
                            );
                            self.clear_resume(&job.id).await;
                            drop(committer);
                            return Err(ChunkedLoopExit::Error(error));
                        }
                    }
                }
            }

            writer.abort_and_close().await;
            self.clear_resume(&job.id).await;
            drop(committer);
            return Err(ChunkedLoopExit::Error(error));
        }

        if completed.len() != total_chunks as usize {
            writer.abort_and_close().await;
            self.clear_resume(&job.id).await;
            drop(committer);
            return Err(ChunkedLoopExit::Error(AppError::S3Error(
                "The chunked download did not complete every range; try again.".into(),
            )));
        }

        let compute_sha256 = job.download_sync.is_some();
        let whole_sha256 = match writer.finish_and_close(compute_sha256, total).await {
            Ok(sha) => sha,
            Err(err) => {
                self.clear_resume(&job.id).await;
                drop(committer);
                return Err(ChunkedLoopExit::Error(err));
            }
        };

        {
            let mut jobs = self.jobs.write().await;
            let current = jobs.get_mut(&job.id).ok_or_else(|| {
                ChunkedLoopExit::Error(AppError::IoError("Download was removed".into()))
            })?;
            // Paused after the last byte arrived: still complete cleanly.
            if !matches!(
                current.status,
                TransferStatus::InProgress | TransferStatus::Paused
            ) {
                drop(jobs);
                self.clear_resume(&job.id).await;
                drop(committer);
                return Err(ChunkedLoopExit::Error(AppError::IoError(
                    "Download was cancelled".into(),
                )));
            }
            // Serialize cancellation, pause, and removal against the final atomic rename.
            current.committing = true;
        }

        let commit_result = tokio::task::spawn_blocking(move || committer.commit())
            .await
            .map_err(|err| AppError::IoError(err.to_string()))
            .and_then(|res| res.map_err(AppError::from));

        let completed_job = {
            let mut jobs = self.jobs.write().await;
            match commit_result {
                Ok(()) => {
                    let current = jobs.get_mut(&job.id).ok_or_else(|| {
                        ChunkedLoopExit::Error(AppError::IoError("Download was removed".into()))
                    })?;
                    current.committing = false;
                    current.status = TransferStatus::Completed;
                    current.resume = None;
                    current.processed_bytes = total;
                    current.total_bytes = total;
                    current.bytes_per_second = 0.0;
                    current.finished_at = Some(chrono::Utc::now().timestamp_millis());
                    self.mark_journal_dirty();
                    current.clone()
                }
                Err(err) => {
                    if let Some(current) = jobs.get_mut(&job.id) {
                        current.committing = false;
                    }
                    return Err(ChunkedLoopExit::Error(err));
                }
            }
        };
        if let (Some(ds), Some(local_sha256)) = (&job.download_sync, whole_sha256) {
            self.record_download_sync(ds, &job.bucket, &job.key, &etag, total, local_sha256)
                .await;
        }
        self.schedule_persist();
        self.emit_update(&completed_job).await;
        Ok(())
    }
}

enum ChunkedLoopExit {
    RestartFresh,
    Error(AppError),
}
