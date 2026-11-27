use aws_smithy_types::{body::SdkBody, byte_stream::ByteStream};
use http_body::Body;
use std::future::Future;
use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

/// Cancel-check poll slice when a paced stream sleeps for a long duration.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
pub struct Progress {
    pub position: u64,
    pub attempt: u64,
    pub cancelled: bool,
    pub download_started: Option<tokio::time::Instant>,
    pub download_bytes: u64,
    /// Monotonically increasing wire bytes transmitted across concurrent parts
    /// (including retries), used to compute throughput without collapsing to 0
    /// when an individual part retries.
    pub wire_bytes: u64,
    /// Whether this transfer is currently driven by concurrent multipart parts.
    pub concurrent_mode: bool,
    /// Offset before upload starts (e.g. staged bytes of a remote copy).
    pub base_offset: u64,
    /// Bytes from parts confirmed completed by the service (also the resume
    /// baseline when continuing an interrupted upload).
    pub confirmed_bytes: u64,
    /// Live bytes sent by each active in-flight part number.
    pub in_flight: HashMap<i32, u64>,
}

impl Progress {
    pub fn reset_concurrent(&mut self, base_offset: u64, confirmed_bytes: u64) {
        self.concurrent_mode = true;
        self.base_offset = base_offset;
        self.confirmed_bytes = confirmed_bytes;
        self.in_flight.clear();
        self.position = base_offset.saturating_add(confirmed_bytes);
    }

    pub fn update_part(&mut self, part_number: i32, sent: u64, delta: u64) {
        self.in_flight.insert(part_number, sent);
        self.wire_bytes = self.wire_bytes.saturating_add(delta);
        self.recompute_concurrent_position();
    }

    pub fn confirm_part(&mut self, part_number: i32, length: u64) {
        self.in_flight.remove(&part_number);
        self.confirmed_bytes = self.confirmed_bytes.saturating_add(length);
        self.recompute_concurrent_position();
    }

    pub fn clear_part(&mut self, part_number: i32) {
        self.in_flight.remove(&part_number);
        self.recompute_concurrent_position();
    }

    fn recompute_concurrent_position(&mut self) {
        let active: u64 = self.in_flight.values().copied().sum();
        self.position = self
            .base_offset
            .saturating_add(self.confirmed_bytes)
            .saturating_add(active);
    }
}

/// Job-wide pacing clock shared across concurrent multipart upload streams.
/// Each chunk (16 KiB when paced) reserves the next serial time slot so the
/// combined throughput of all concurrent parts respects `rate` bytes/sec with
/// bounded burst (≤ 1 chunk).
#[derive(Debug)]
pub struct SharedRateLimiter {
    rate: u64,
    next_allowed: Mutex<Option<tokio::time::Instant>>,
}

impl SharedRateLimiter {
    pub fn new(rate: u64) -> Self {
        Self {
            rate,
            next_allowed: Mutex::new(None),
        }
    }

    /// Reserves a transmission deadline for `bytes`. Returns `None` when
    /// unlimited (`rate == 0`) or `bytes == 0`.
    pub fn reserve(&self, bytes: u64) -> Option<tokio::time::Instant> {
        if self.rate == 0 || bytes == 0 {
            return None;
        }
        let delta = super::controls::delay(bytes, self.rate);
        let now = tokio::time::Instant::now();
        let mut next = self
            .next_allowed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let base = next.map_or(now, |slot| slot.max(now));
        let deadline = base + delta;
        *next = Some(deadline);
        Some(deadline)
    }
}

struct TrackedBody {
    inner: SdkBody,
    progress: Arc<Mutex<Progress>>,
    position: u64,
    started: bool,
    rate: u64,
    held: Option<http_body::Frame<<SdkBody as Body>::Data>>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    sleep_target: Option<tokio::time::Instant>,
    pacing_started: Option<tokio::time::Instant>,
    pacing_bytes: u64,
    /// When `Some`, tracks one concurrent part independently and uses `limiter`.
    part_number: Option<i32>,
    part_sent: u64,
    limiter: Option<Arc<SharedRateLimiter>>,
}

impl Body for TrackedBody {
    type Data = <SdkBody as Body>::Data;
    type Error = <SdkBody as Body>::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if self.progress.lock().unwrap().cancelled {
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Transfer cancelled",
            )
            .into())));
        }
        if !self.started {
            self.started = true;
            self.pacing_started = Some(tokio::time::Instant::now());
            if let Some(part_number) = self.part_number {
                // SDK retry of this part resets only this part's in-flight offset.
                self.part_sent = 0;
                self.progress.lock().unwrap().update_part(part_number, 0, 0);
            } else {
                let mut progress = self.progress.lock().unwrap();
                if progress.position > self.position {
                    progress.attempt += 1;
                }
                progress.position = self.position;
            }
        }
        if let Some(sleep) = &mut self.sleep {
            if sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.sleep = None;
            if let Some(target) = self.sleep_target {
                let now = tokio::time::Instant::now();
                if now < target {
                    let wake = target.min(now + CANCEL_POLL_INTERVAL);
                    self.sleep = Some(Box::pin(tokio::time::sleep_until(wake)));
                    return self.poll_frame(cx);
                }
                self.sleep_target = None;
            }
            let frame = self.held.take().expect("delayed frame");
            if let Some(data) = frame.data_ref() {
                let len = data.len() as u64;
                if let Some(part_number) = self.part_number {
                    self.part_sent += len;
                    self.progress
                        .lock()
                        .unwrap()
                        .update_part(part_number, self.part_sent, len);
                } else {
                    self.position += len;
                    let mut progress = self.progress.lock().unwrap();
                    progress.position = self.position;
                    progress.wire_bytes = progress.wire_bytes.saturating_add(len);
                }
            }
            return Poll::Ready(Some(Ok(frame)));
        }
        let result = Pin::new(&mut self.inner).poll_frame(cx);
        if self.limiter.is_some() || self.rate > 0 {
            if let Poll::Ready(Some(Ok(frame))) = result {
                if let Some(data) = frame.data_ref() {
                    if !data.is_empty() {
                        let deadline = if let Some(limiter) = &self.limiter {
                            limiter.reserve(data.len() as u64)
                        } else {
                            self.pacing_bytes += data.len() as u64;
                            Some(
                                self.pacing_started.expect("body started")
                                    + super::controls::delay(self.pacing_bytes, self.rate),
                            )
                        };
                        if let Some(deadline) = deadline {
                            let now = tokio::time::Instant::now();
                            let wake = deadline.min(now + CANCEL_POLL_INTERVAL);
                            self.sleep_target = Some(deadline);
                            self.sleep = Some(Box::pin(tokio::time::sleep_until(wake)));
                            self.held = Some(frame);
                            return self.poll_frame(cx);
                        }
                    }
                }
                return Poll::Ready(Some(Ok(frame)));
            }
            return result;
        }
        if let Poll::Ready(Some(Ok(frame))) = &result {
            if let Some(data) = frame.data_ref() {
                let len = data.len() as u64;
                if let Some(part_number) = self.part_number {
                    self.part_sent += len;
                    self.progress
                        .lock()
                        .unwrap()
                        .update_part(part_number, self.part_sent, len);
                } else {
                    self.position += len;
                    let mut progress = self.progress.lock().unwrap();
                    progress.position = self.position;
                    progress.wire_bytes = progress.wire_bytes.saturating_add(len);
                }
            }
        }
        result
    }

    fn size_hint(&self) -> http_body::SizeHint {
        let mut hint = self.inner.size_hint();
        let held = self
            .held
            .as_ref()
            .and_then(|f| f.data_ref())
            .map_or(0, |d| d.len() as u64);
        if let Some(exact) = hint.exact() {
            hint.set_exact(exact + held);
        }
        hint
    }
    fn is_end_stream(&self) -> bool {
        self.held.is_none() && self.inner.is_end_stream()
    }
}

// Mapping preserves retryability, content length, checksums and the original bytes.
#[cfg(test)]
pub fn track(body: ByteStream, progress: Arc<Mutex<Progress>>, offset: u64) -> ByteStream {
    track_limited(body, progress, offset, 0)
}

pub fn track_limited(
    body: ByteStream,
    progress: Arc<Mutex<Progress>>,
    offset: u64,
    rate: u64,
) -> ByteStream {
    ByteStream::new(body.into_inner().map_preserve_contents(move |inner| {
        SdkBody::from_body_1_x(TrackedBody {
            inner,
            progress: progress.clone(),
            position: offset,
            started: false,
            rate,
            held: None,
            sleep: None,
            sleep_target: None,
            pacing_started: None,
            pacing_bytes: 0,
            part_number: None,
            part_sent: 0,
            limiter: None,
        })
    }))
}

/// Tracks one concurrent multipart part independently and shares a job-wide
/// [`SharedRateLimiter`] across all active parts of that transfer.
pub fn track_part_limited(
    body: ByteStream,
    progress: Arc<Mutex<Progress>>,
    part_number: i32,
    limiter: Option<Arc<SharedRateLimiter>>,
) -> ByteStream {
    ByteStream::new(body.into_inner().map_preserve_contents(move |inner| {
        SdkBody::from_body_1_x(TrackedBody {
            inner,
            progress: progress.clone(),
            position: 0,
            started: false,
            rate: 0,
            held: None,
            sleep: None,
            sleep_target: None,
            pacing_started: None,
            pacing_bytes: 0,
            part_number: Some(part_number),
            part_sent: 0,
            limiter: limiter.clone(),
        })
    }))
}

pub struct SpeedWindow {
    samples: VecDeque<(Instant, u64)>,
    attempt: u64,
}

impl SpeedWindow {
    pub fn new(now: Instant) -> Self {
        Self {
            samples: VecDeque::from([(now, 0)]),
            attempt: 0,
        }
    }

    pub fn sample(&mut self, now: Instant, position: u64, attempt: u64) -> f64 {
        if attempt != self.attempt
            || self
                .samples
                .back()
                .is_some_and(|(_, previous)| position < *previous)
        {
            self.samples.clear();
            self.attempt = attempt;
        }
        self.samples.push_back((now, position));
        while self.samples.len() > 1
            && now.duration_since(self.samples[0].0) > Duration::from_secs(2)
        {
            self.samples.pop_front();
        }
        let (start, bytes) = self.samples[0];
        let elapsed = now.duration_since(start).as_secs_f64();
        if elapsed > 0.0 {
            position.saturating_sub(bytes) as f64 / elapsed
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn limited_body_preserves_length_contents_and_retry_pacing() {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let body = track_limited(
            ByteStream::from(vec![7; 65536]),
            progress.clone(),
            10,
            65536,
        )
        .into_inner();
        assert_eq!(Body::size_hint(&body).exact(), Some(65536));
        let retry = body.try_clone().unwrap();
        for body in [body, retry] {
            let start = tokio::time::Instant::now();
            let bytes = ByteStream::new(body).collect().await.unwrap().into_bytes();
            assert_eq!(bytes.as_ref(), vec![7; 65536]);
            assert!(start.elapsed() >= Duration::from_secs(1));
            assert_eq!(progress.lock().unwrap().position, 65546);
        }
        assert_eq!(progress.lock().unwrap().attempt, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn limited_body_can_be_cancelled_during_wait_without_reporting_sent_bytes() {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let body = track_limited(ByteStream::from(vec![0; 65536]), progress.clone(), 0, 65536);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), body.collect())
                .await
                .is_err()
        );
        assert_eq!(progress.lock().unwrap().position, 0);
    }

    #[test]
    fn rolling_rate_stalls_and_retries_reset() {
        let start = Instant::now();
        let mut speed = SpeedWindow::new(start);
        assert_eq!(
            speed.sample(start + Duration::from_secs(1), 1024, 0),
            1024.0
        );
        assert_eq!(speed.sample(start + Duration::from_secs(4), 1024, 0), 0.0);
        assert_eq!(speed.sample(start + Duration::from_secs(5), 0, 1), 0.0);
        assert_eq!(speed.sample(start + Duration::from_secs(6), 512, 1), 512.0);
    }

    #[tokio::test]
    async fn body_preserves_bytes_length_and_retry_offsets() {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let body = track(ByteStream::from_static(b"hello"), progress.clone(), 10).into_inner();
        assert_eq!(Body::size_hint(&body).exact(), Some(5));
        let retry = body.try_clone().expect("retryable body");
        assert_eq!(
            ByteStream::new(body)
                .collect()
                .await
                .unwrap()
                .into_bytes()
                .as_ref(),
            b"hello"
        );
        assert_eq!(progress.lock().unwrap().position, 15);
        ByteStream::new(retry).collect().await.unwrap();
        assert_eq!(progress.lock().unwrap().position, 15);
        assert_eq!(progress.lock().unwrap().attempt, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shared_rate_limiter_paces_concurrent_parts_to_aggregate_rate() {
        let progress = Arc::new(Mutex::new(Progress::default()));
        progress.lock().unwrap().reset_concurrent(0, 0);
        let limiter = Arc::new(SharedRateLimiter::new(65536));
        let start = tokio::time::Instant::now();
        let tasks: Vec<_> = (1..=4)
            .map(|part_no| {
                let body = track_part_limited(
                    ByteStream::from(vec![part_no as u8; 32768]),
                    progress.clone(),
                    part_no,
                    Some(limiter.clone()),
                );
                tokio::spawn(async move { body.collect().await.unwrap().into_bytes() })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap().len(), 32768);
        }
        // 4 * 32 KiB = 128 KiB at 64 KiB/s must take ~2 seconds aggregate.
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(1900),
            "expected >= 1.9s aggregate pacing, got {elapsed:?}"
        );
        let state = progress.lock().unwrap();
        assert_eq!(state.position, 4 * 32768);
        assert_eq!(state.wire_bytes, 4 * 32768);
    }

    #[tokio::test]
    async fn concurrent_part_retry_resets_only_that_part_and_keeps_wire_bytes_monotonic() {
        let progress = Arc::new(Mutex::new(Progress::default()));
        progress.lock().unwrap().reset_concurrent(100, 1000);
        let body1 = track_part_limited(ByteStream::from_static(b"abcd"), progress.clone(), 1, None)
            .into_inner();
        let body1_retry = body1.try_clone().expect("retryable part body");
        let body2 = track_part_limited(
            ByteStream::from_static(b"123456"),
            progress.clone(),
            2,
            None,
        );

        ByteStream::new(body1).collect().await.unwrap();
        body2.collect().await.unwrap();
        assert_eq!(progress.lock().unwrap().position, 100 + 1000 + 4 + 6);
        assert_eq!(progress.lock().unwrap().wire_bytes, 10);

        // Retrying part 1 resets only part 1 while keeping part 2's 6 bytes and monotonic wire_bytes.
        ByteStream::new(body1_retry).collect().await.unwrap();
        assert_eq!(progress.lock().unwrap().position, 100 + 1000 + 4 + 6);
        assert_eq!(progress.lock().unwrap().wire_bytes, 14);

        progress.lock().unwrap().confirm_part(1, 4);
        assert_eq!(progress.lock().unwrap().confirmed_bytes, 1004);
        assert_eq!(progress.lock().unwrap().position, 100 + 1004 + 6);
    }
}
