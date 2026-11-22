//! Assembly layer: the only module allowed to use capture, encode, imu and
//! record together. v1 records the camera's negotiated NV12 geometry directly
//! (no RGA yet); see `docs/design/interfaces.md` §5.
//!
//! The capture thread owns the camera and encoder. The IMU thread owns the SPI
//! device. Both append into one [`Recorder`] behind a mutex; writes are small
//! (one packet or one CSV line), so this is not the throughput bottleneck.

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use action_contract::imu::ODR_HZ;
    use action_ipc::params::RecId;
    use action_ipc::results::{CameraInfo, Dropped, EncodeInfo, IndexSummary, State};
    use action_ipc::ErrorClass;

    use crate::capture::v4l2::V4l2Capture;
    use crate::capture::{CaptureError, FrameSource};
    use crate::clock::SystemTimebase;
    use crate::encode::mpp::MppEncoder;
    use crate::encode::{EncodeError, EncoderConfig, VideoEncoder};
    use crate::imu::{ImuError, ImuSource, Lsm6dsr};
    use crate::record::{free_mb, RecordConfig, RecordError, Recorder};

    #[derive(Debug, thiserror::Error)]
    pub enum SessionError {
        #[error("capture: {0}")]
        Capture(#[from] CaptureError),
        #[error("encode: {0}")]
        Encode(#[from] EncodeError),
        #[error("imu: {0}")]
        Imu(#[from] ImuError),
        #[error("record: {0}")]
        Record(#[from] RecordError),
        #[error("recording thread failed: {0}")]
        Thread(String),
        #[error("recording thread panicked")]
        Panicked,
    }

    #[derive(Debug, Clone)]
    pub struct SessionConfig {
        pub camera_device: String,
        pub imu_device: String,
        pub record: RecordConfig,
    }

    /// Shared, lock-free counters read by `record.status` while the threads run.
    pub struct Stats {
        pub rec_id: RecId,
        pub started_ns: u64,
        pub frames: AtomicU64,
        pub imu_samples: AtomicU64,
        pub gap_frames: AtomicU64,
        pub queue_dropped: AtomicU64,
        pub imu_dropped: AtomicU64,
        pub fatal: AtomicBool,
        last_error: Mutex<Option<String>>,
        pub camera: CameraInfo,
        pub encode: EncodeInfo,
    }

    impl Stats {
        fn new(rec_id: RecId, camera: CameraInfo, encode: EncodeInfo) -> Self {
            Self {
                rec_id,
                started_ns: SystemTimebase::system_now().as_nanos(),
                frames: AtomicU64::new(0),
                imu_samples: AtomicU64::new(0),
                gap_frames: AtomicU64::new(0),
                queue_dropped: AtomicU64::new(0),
                imu_dropped: AtomicU64::new(0),
                fatal: AtomicBool::new(false),
                last_error: Mutex::new(None),
                camera,
                encode,
            }
        }

        pub fn elapsed_ms(&self) -> u64 {
            SystemTimebase::system_now()
                .as_nanos()
                .saturating_sub(self.started_ns)
                / 1_000_000
        }

        pub fn dropped(&self) -> Dropped {
            Dropped {
                gap_frames: self.gap_frames.load(Ordering::Relaxed),
                queue_dropped: self.queue_dropped.load(Ordering::Relaxed),
            }
        }

        pub fn last_error(&self) -> Option<String> {
            self.last_error.lock().ok().and_then(|guard| guard.clone())
        }

        pub fn state(&self) -> State {
            State::Recording
        }

        fn fail(&self, message: impl Into<String>, fatal: bool) {
            let message = message.into();
            if let Ok(mut guard) = self.last_error.lock() {
                *guard = Some(message);
            }
            if fatal {
                self.fatal.store(true, Ordering::Release);
            }
        }
    }

    /// One live recording. Dropping it without `stop()` stops the threads but
    /// deliberately does not write an index: only `record.stop` finalizes.
    pub struct Session {
        stop: Arc<AtomicBool>,
        stats: Arc<Stats>,
        recorder: Option<Arc<Mutex<Recorder>>>,
        capture: Option<JoinHandle<()>>,
        imu: Option<JoinHandle<()>>,
    }

    impl Session {
        pub fn start(cfg: SessionConfig) -> Result<Self, SessionError> {
            if let Some(required) = &cfg.record.require_mount {
                if !crate::record::is_mountpoint(required) {
                    return Err(SessionError::Record(RecordError::NotMounted {
                        path: required.display().to_string(),
                    }));
                }
            }
            // Refuse before touching the camera when the target filesystem is
            // already below the configured headroom.
            let free = free_mb(&cfg.record.dir)?;
            if free < cfg.record.headroom_mb {
                return Err(SessionError::Record(RecordError::NoSpace {
                    need_mb: cfg.record.headroom_mb,
                    free_mb: free,
                }));
            }

            let mut camera = V4l2Capture::open(&cfg.camera_device)?;
            let source = camera.start(cfg.record.geom, cfg.record.fps)?;

            let encoder = MppEncoder::open(&EncoderConfig {
                codec: cfg.record.codec,
                geom: source.geom,
                stride: source.stride,
                vstride: source.vstride,
                bitrate_kbps: cfg.record.bitrate_kbps,
                fps: cfg.record.fps,
                gop: cfg.record.gop,
                bframes: 0,
            })?;

            let mut imu = Lsm6dsr::new();
            imu.open(&cfg.imu_device, ODR_HZ)?;

            let (recorder, rec_id) = Recorder::begin(&cfg.record)?;
            let stats = Arc::new(Stats::new(
                rec_id,
                CameraInfo {
                    width: source.geom.w,
                    height: source.geom.h,
                    fps: source.fps,
                },
                EncodeInfo {
                    codec: match cfg.record.codec {
                        crate::encode::Codec::H264 => action_ipc::params::Codec::H264,
                        crate::encode::Codec::H265 => action_ipc::params::Codec::H265,
                    },
                    bitrate_kbps: cfg.record.bitrate_kbps,
                },
            ));
            let recorder = Arc::new(Mutex::new(recorder));
            let stop = Arc::new(AtomicBool::new(false));

            let capture = spawn_capture(
                camera,
                encoder,
                Arc::clone(&recorder),
                Arc::clone(&stats),
                Arc::clone(&stop),
            );
            let imu = spawn_imu(
                imu,
                Arc::clone(&recorder),
                Arc::clone(&stats),
                Arc::clone(&stop),
            );

            Ok(Self {
                stop,
                stats,
                recorder: Some(recorder),
                capture: Some(capture),
                imu: Some(imu),
            })
        }

        pub fn stats(&self) -> Arc<Stats> {
            Arc::clone(&self.stats)
        }

        /// Stop producers, drain the encoder, finalize the index. A thread
        /// fault makes the record `complete=false`; a clean stop is `true`.
        pub fn stop(mut self) -> Result<IndexSummary, SessionError> {
            self.stop.store(true, Ordering::Release);
            join(self.capture.take())?;
            join(self.imu.take())?;

            let recorder = self
                .recorder
                .take()
                .ok_or_else(|| SessionError::Thread("recorder already taken".into()))?;
            let recorder = Arc::try_unwrap(recorder)
                .map_err(|_| SessionError::Thread("recorder still referenced".into()))?
                .into_inner()
                .map_err(|_| SessionError::Thread("recorder lock poisoned".into()))?;

            let mut recorder = recorder;
            recorder.set_dropped(action_ipc::results::IndexDropped {
                gap_frames: self.stats.gap_frames.load(Ordering::Relaxed),
                queue_dropped: self.stats.queue_dropped.load(Ordering::Relaxed),
                imu_dropped: self.stats.imu_dropped.load(Ordering::Relaxed),
            });

            let frames = self.stats.frames.load(Ordering::Relaxed);
            let imu_samples = self.stats.imu_samples.load(Ordering::Relaxed);
            if frames == 0 || imu_samples == 0 {
                recorder.error(
                    ErrorClass::Hardware,
                    "recording captured no frames or IMU samples",
                );
                return Ok(recorder.abort());
            }

            if self.stats.fatal.load(Ordering::Acquire) {
                Ok(recorder.abort())
            } else {
                recorder.finish().map_err(SessionError::Record)
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = join(self.capture.take());
            let _ = join(self.imu.take());
        }
    }

    fn join(handle: Option<JoinHandle<()>>) -> Result<(), SessionError> {
        match handle {
            Some(handle) => handle.join().map_err(|_| SessionError::Panicked),
            None => Ok(()),
        }
    }

    fn spawn_capture(
        mut camera: V4l2Capture,
        mut encoder: MppEncoder,
        recorder: Arc<Mutex<Recorder>>,
        stats: Arc<Stats>,
        stop: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        thread::spawn(move || {
            let mut frames = 0u64;
            loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                match camera.next_frame(Duration::from_millis(200)) {
                    Ok(Some(lease)) => {
                        if let Err(e) = encoder.submit(lease) {
                            stats.fail(format!("encoder submit: {e}"), true);
                            break;
                        }
                        if let Err(e) = pump(&mut encoder, &recorder, &stats) {
                            stats.fail(e, true);
                            break;
                        }
                        frames += 1;
                        // Storage protection is a normal stop, not an index
                        // fault: the clip stays complete, with an E_STORAGE
                        // entry in `errors`.
                        if frames.is_multiple_of(30) {
                            if let Ok(mut rec) = recorder.lock() {
                                match rec.below_headroom() {
                                    Ok(true) => {
                                        rec.error(
                                            ErrorClass::Storage,
                                            "free space below headroom, stopping",
                                        );
                                        stats.fail("storage headroom reached", false);
                                        stop.store(true, Ordering::Release);
                                        break;
                                    }
                                    Ok(false) => {}
                                    Err(e) => stats.fail(format!("statvfs: {e}"), false),
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        if let Err(e) = pump(&mut encoder, &recorder, &stats) {
                            stats.fail(e, true);
                            break;
                        }
                    }
                    Err(CaptureError::Stopped) => break,
                    Err(e) => {
                        stats.fail(format!("capture: {e}"), true);
                        break;
                    }
                }
            }

            if let Err(e) = encoder.submit_eos() {
                stats.fail(format!("encoder eos: {e}"), true);
            }
            if let Err(e) = encoder.flush(Duration::from_secs(5)) {
                // The tail could not be drained: do not claim a complete file.
                stats.fail(format!("encoder flush: {e}"), true);
            }
            let _ = pump(&mut encoder, &recorder, &stats);
            camera.stop();
            if let Some(pool) = camera.stats() {
                stats.gap_frames.store(pool.gap_frames, Ordering::Relaxed);
            }
        })
    }

    fn spawn_imu(
        mut imu: Lsm6dsr,
        recorder: Arc<Mutex<Recorder>>,
        stats: Arc<Stats>,
        stop: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        thread::spawn(move || {
            let period = Duration::from_nanos(1_000_000_000 / u64::from(ODR_HZ));
            let mut next = Instant::now();
            loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                match imu.read() {
                    Ok(sample) => {
                        let mut rec = match recorder.lock() {
                            Ok(rec) => rec,
                            Err(_) => {
                                stats.fail("recorder lock poisoned", true);
                                break;
                            }
                        };
                        if let Err(e) = rec.imu(&sample) {
                            stats.fail(format!("imu write: {e}"), true);
                            break;
                        }
                        stats.imu_samples.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        stats.fail(format!("imu read: {e}"), true);
                        break;
                    }
                }
                next += period;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else if now.duration_since(next) > Duration::from_millis(100) {
                    // We fell far behind (scheduling or SPI stall); resync
                    // instead of accumulating a burst of back-to-back reads.
                    next = now;
                }
            }
        })
    }

    fn pump(
        encoder: &mut MppEncoder,
        recorder: &Mutex<Recorder>,
        stats: &Stats,
    ) -> Result<(), String> {
        loop {
            match encoder.poll(Duration::ZERO) {
                Ok(Some(packet)) => {
                    let mut rec = recorder
                        .lock()
                        .map_err(|_| "recorder lock poisoned".to_string())?;
                    rec.video(&packet)
                        .map_err(|e| format!("video write: {e}"))?;
                    stats.frames.fetch_add(1, Ordering::Relaxed);
                }
                Ok(None) => return Ok(()),
                Err(e) => return Err(format!("encoder poll: {e}")),
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{Session, SessionConfig, SessionError, Stats};

/// Kept visible so a `Geometry` import in downstream code does not accidentally
/// become platform-conditional when the module is compiled on a host.
#[allow(unused_imports)]
use crate::types::Geometry as _Geometry;
