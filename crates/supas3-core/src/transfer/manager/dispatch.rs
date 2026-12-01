use super::{TransferManager, WorkerCleanupGuard};
use crate::credentials::ProfileManager;
use crate::s3::S3ClientManager;
use crate::transfer::TransferStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

impl TransferManager {
    // Process the queue using a single dispatcher and a worker pool that respects max concurrency
    pub async fn process_queue(
        self: Arc<Self>,
        s3_manager: Arc<RwLock<S3ClientManager>>,
        profile_manager: Arc<RwLock<ProfileManager>>,
    ) {
        if self
            .dispatcher_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let manager = self.clone();

        tokio::spawn(async move {
            struct DispatcherGuard(Arc<AtomicBool>);
            impl Drop for DispatcherGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _dispatcher_guard = DispatcherGuard(manager.dispatcher_active.clone());

            loop {
                if manager.dispatcher_shutdown.load(Ordering::Acquire) {
                    break;
                }
                // Check before waiting for a concurrency slot so idle queues release immediately.
                if manager.queue.lock().await.is_empty() {
                    manager.dispatcher_active.store(false, Ordering::Release);
                    if manager.dispatcher_shutdown.load(Ordering::Acquire)
                        || manager.queue.lock().await.is_empty()
                        || manager
                            .dispatcher_active
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                    {
                        break;
                    }
                    continue;
                }

                // 1. Wait for a slot in the concurrency limit before popping,
                //    so queued jobs are never held outside the queue while paused/resumed.
                let slot_guard = manager.acquire_slot().await;
                if manager.dispatcher_shutdown.load(Ordering::Acquire) {
                    drop(slot_guard);
                    break;
                }

                // 2. Select and atomically claim the first runnable Pending job in `queue`,
                //    skipping sync jobs whose target folder is currently busy in the opposite
                //    direction so `slot_guard` is never held idle waiting on `FolderSyncGate`.
                let gate_notified = manager.folder_sync_gate.notified();
                tokio::pin!(gate_notified);
                gate_notified.as_mut().enable();

                let claimed = {
                    let mut queue = manager.queue.lock().await;
                    let mut jobs = manager.jobs.write().await;
                    let mut idx = 0;
                    let mut found = None;
                    while idx < queue.len() {
                        let candidate_id = &queue[idx];
                        let Some(job) = jobs.get(candidate_id) else {
                            queue.remove(idx);
                            continue;
                        };
                        if job.status != TransferStatus::Pending {
                            queue.remove(idx);
                            continue;
                        }
                        let sync_target = job
                            .download_sync
                            .as_ref()
                            .map(|ds| {
                                (
                                    ds.folder_identity,
                                    crate::transfer::controls::SyncDirection::Download,
                                )
                            })
                            .or_else(|| {
                                job.sync_source
                                    .as_ref()
                                    .and_then(|ss| ss.folder_identity)
                                    .map(|fid| {
                                        (fid, crate::transfer::controls::SyncDirection::Upload)
                                    })
                            });
                        if let Some((fid, dir)) = sync_target {
                            if !manager
                                .folder_sync_gate
                                .can_dispatch_or_mark_waiting(fid, dir)
                            {
                                idx += 1;
                                continue;
                            }
                        }
                        let next_id = queue.remove(idx).unwrap();
                        let job_mut = jobs.get_mut(&next_id).unwrap();
                        job_mut.status = TransferStatus::InProgress;
                        job_mut.bytes_per_second = 0.0;
                        manager.mark_journal_dirty();
                        found = Some((next_id, job_mut.clone()));
                        break;
                    }
                    (found, queue.is_empty())
                };

                let (Some((next_id, job)), _) = claimed else {
                    drop(slot_guard);
                    if !claimed.1 {
                        tokio::select! {
                            _ = &mut gate_notified => {}
                            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                        }
                    }
                    continue;
                };

                // 4. Spawn the worker behind a readiness gate so its abort handle
                //    is always registered before execution or cleanup runs.
                let manager_inner = manager.clone();
                let s3_inner = s3_manager.clone();
                let profiles_inner = profile_manager.clone();
                let id_inner = next_id.clone();
                let attempt_id = manager.next_attempt_id.fetch_add(1, Ordering::Relaxed);
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

                let handle = tokio::spawn(async move {
                    let _slot_guard = slot_guard;
                    let mut cleanup = WorkerCleanupGuard {
                        manager: manager_inner.clone(),
                        job_id: id_inner.clone(),
                        attempt_id,
                        finished: false,
                    };
                    let _ = ready_rx.await;

                    manager_inner.schedule_persist();
                    manager_inner.emit_update(&job).await;

                    let still_active = manager_inner
                        .get_job(&id_inner)
                        .await
                        .is_some_and(|current| current.status == TransferStatus::InProgress);
                    if still_active {
                        let profile_result = {
                            let profiles = profiles_inner.read().await;
                            profiles.get_profile(&job.profile_id).await
                        };

                        let result = match profile_result {
                            Ok(profile) => {
                                let execution = manager_inner.execute_queued_job(
                                    &job,
                                    s3_inner,
                                    &profile,
                                    profiles_inner.clone(),
                                );
                                tokio::pin!(execution);
                                let mut timer = tokio::time::interval(Duration::from_millis(250));
                                timer.set_missed_tick_behavior(
                                    tokio::time::MissedTickBehavior::Skip,
                                );
                                let mut speed = crate::transfer::speed::SpeedWindow::new(
                                    std::time::Instant::now(),
                                );
                                loop {
                                    tokio::select! {
                                        result = &mut execution => break result,
                                        _ = timer.tick() => {
                                            let (position, sample_bytes, sample_attempt) = {
                                                let progress = job.progress.lock().unwrap();
                                                if progress.concurrent_mode {
                                                    (progress.position, progress.wire_bytes, 0)
                                                } else {
                                                    (progress.position, progress.position, progress.attempt)
                                                }
                                            };
                                            let rate = speed.sample(
                                                std::time::Instant::now(),
                                                sample_bytes,
                                                sample_attempt,
                                            );
                                            let snapshot = {
                                                let mut jobs = manager_inner.jobs.write().await;
                                                jobs.get_mut(&job.id).and_then(|current| {
                                                    if current.status == TransferStatus::InProgress {
                                                        current.processed_bytes = if current.total_bytes > 0 {
                                                            position.min(current.total_bytes)
                                                        } else {
                                                            position
                                                        };
                                                        current.bytes_per_second = rate;
                                                        Some(current.clone())
                                                    } else {
                                                        None
                                                    }
                                                })
                                            };
                                            if let Some(current) = snapshot {
                                                manager_inner.emit_update(&current).await;
                                            }
                                        }
                                    }
                                }
                            }
                            Err(err) => Err(err),
                        };

                        match result {
                            Ok(_) => {
                                // Double check if it was cancelled or already completed while we were working
                                if let Some(current_job) = manager_inner.get_job(&id_inner).await {
                                    if !matches!(
                                        current_job.status,
                                        TransferStatus::Cancelled | TransferStatus::Completed
                                    ) {
                                        manager_inner
                                            .update_job_status(&id_inner, TransferStatus::Completed)
                                            .await;
                                    }
                                }
                            }
                            Err(e) => {
                                let was_cancelled = matches!(
                                    manager_inner.get_job(&id_inner).await.map(|job| job.status),
                                    Some(TransferStatus::Cancelled) | None
                                );
                                if !was_cancelled {
                                    log::error!("Transfer job {} failed: {}", id_inner, e);
                                    manager_inner
                                        .update_job_status(
                                            &id_inner,
                                            TransferStatus::Failed(e.to_string()),
                                        )
                                        .await;
                                }
                            }
                        }
                    }

                    // Remove our abort handle cleanly before disarming the panic guard.
                    manager_inner
                        .remove_abort_handle(&id_inner, attempt_id)
                        .await;
                    cleanup.finished = true;
                });

                {
                    let mut handles = manager.abort_handles.write().await;
                    handles.insert(next_id, (attempt_id, handle.abort_handle()));
                }
                let _ = ready_tx.send(());
            }
        });
    }
}
