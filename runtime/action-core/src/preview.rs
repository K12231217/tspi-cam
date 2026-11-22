//! Preview source: the rkisp selfpath (`/dev/video1`) scaled by the ISP to
//! the panel-sized NV12 frame. This is deliberately separate from the recording
//! mainpath; the daemon keeps the latest frame and `media.sock` subscribers
//! pull it at their own rate.
//!
//! The source is retried forever: a missing or busy preview node must not stop
//! recording. Errors are kept for status/logging instead of killing the thread.

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use crate::capture::v4l2::V4l2Capture;
    use crate::capture::{CaptureError, FrameSource};
    use crate::types::{Geometry, MonoTime};

    #[derive(Debug)]
    pub struct PreviewFrame {
        pub frame_id: u64,
        pub pts: MonoTime,
        pub width: u32,
        pub height: u32,
        pub stride: u32,
        /// Luma plane followed by the interleaved chroma plane (NV12).
        pub payload: Vec<u8>,
    }

    pub struct PreviewSource {
        geom: Geometry,
        fps: u32,
        latest: Arc<Mutex<Option<Arc<PreviewFrame>>>>,
        last_error: Arc<Mutex<Option<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl PreviewSource {
        pub fn start(device: String, geom: Geometry, fps: u32) -> Self {
            let latest = Arc::new(Mutex::new(None));
            let last_error = Arc::new(Mutex::new(None));
            let stop = Arc::new(AtomicBool::new(false));
            let handle = {
                let latest = Arc::clone(&latest);
                let last_error = Arc::clone(&last_error);
                let stop = Arc::clone(&stop);
                thread::spawn(move || run(device, geom, fps, latest, last_error, stop))
            };
            Self {
                geom,
                fps,
                latest,
                last_error,
                stop,
                handle: Some(handle),
            }
        }

        pub fn geometry(&self) -> Geometry {
            self.geom
        }

        pub fn fps(&self) -> u32 {
            self.fps
        }

        pub fn latest(&self) -> Option<Arc<PreviewFrame>> {
            self.latest.lock().ok().and_then(|slot| slot.clone())
        }

        pub fn last_error(&self) -> Option<String> {
            self.last_error.lock().ok().and_then(|slot| slot.clone())
        }
    }

    impl Drop for PreviewSource {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn run(
        device: String,
        geom: Geometry,
        fps: u32,
        latest: Arc<Mutex<Option<Arc<PreviewFrame>>>>,
        last_error: Arc<Mutex<Option<String>>>,
        stop: Arc<AtomicBool>,
    ) {
        while !stop.load(Ordering::Acquire) {
            let mut camera = match V4l2Capture::open(&device) {
                Ok(camera) => camera,
                Err(e) => {
                    set_error(&last_error, Some(format!("preview open {device}: {e}")));
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            let info = match camera.start(geom, fps) {
                Ok(info) => info,
                Err(e) => {
                    set_error(&last_error, Some(format!("preview start {device}: {e}")));
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            set_error(&last_error, None);
            let interval = Duration::from_millis(1000 / u64::from(fps.max(1)));
            let mut last_copy = Instant::now() - interval;

            loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                match camera.next_frame(Duration::from_millis(200)) {
                    Ok(Some(lease)) => {
                        // The selfpath runs at the sensor rate; copy only at
                        // the requested preview rate so the CPU sees 10 fps,
                        // not 30. The lease is returned by Drop either way.
                        if last_copy.elapsed() < interval {
                            continue;
                        }
                        last_copy = Instant::now();
                        let planes = lease.planes();
                        let mut payload = Vec::with_capacity(planes[0].len() + planes[1].len());
                        payload.extend_from_slice(planes[0]);
                        payload.extend_from_slice(planes[1]);
                        let frame = PreviewFrame {
                            frame_id: lease.id,
                            pts: lease.pts,
                            width: info.geom.w,
                            height: info.geom.h,
                            stride: info.stride,
                            payload,
                        };
                        if let Ok(mut slot) = latest.lock() {
                            *slot = Some(Arc::new(frame));
                        }
                    }
                    Ok(None) => {}
                    Err(CaptureError::Stopped) => break,
                    Err(e) => {
                        set_error(&last_error, Some(format!("preview frame: {e}")));
                        break;
                    }
                }
            }
            camera.stop();
            drop(camera);
            if !stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(500));
            }
        }
    }

    fn set_error(slot: &Mutex<Option<String>>, message: Option<String>) {
        if let Ok(mut guard) = slot.lock() {
            *guard = message;
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::{PreviewFrame, PreviewSource};
