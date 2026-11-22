//! Recording pipeline: one directory per clip, an Annex-B video stream, two
//! CSV sidecars and the final `index.json`.
//!
//! v1 writes `video.h264` (MPP packet data is Annex-B). A Matroska muxer is
//! deliberately out of scope: `frames.csv` already carries the per-frame
//! monotonic timestamp, so the PC side can remux without inventing timing:
//! `ffmpeg -f h264 -r 30 -i video.h264 -c copy video.mkv`.
//!
//! Integrity follows `docs/design/record-format.md`: `index.json` is written
//! last through a temporary file, and only `complete=true` means the stop
//! sequence finished.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};

use action_ipc::params::{Codec as IpcCodec, RecId};
use action_ipc::results::{
    IndexDropped, IndexSummary, RecordError as IndexError, TimestampSemantics,
};
use action_ipc::ErrorClass;

use crate::clock::SystemTimebase;
use crate::encode::{Codec, EncodedPacket};
use crate::types::{Geometry, ImuSample};

const VIDEO_FILE: &str = "video.h264";
const MKV_FILE: &str = "video.mkv";
const VIDEO_QUEUE_FRAMES: usize = 64;
const IMU_QUEUE_SAMPLES: usize = 4096;
const FRAMES_FILE: &str = "frames.csv";
const IMU_FILE: &str = "imu.csv";
const INDEX_FILE: &str = "index.json";

#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error("recording I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("not enough free space: need {need_mb} MB, have {free_mb} MB")]
    NoSpace { need_mb: u64, free_mb: u64 },
    #[error("recording already finished")]
    Finished,
    #[error("required storage mount is missing: {path}")]
    NotMounted { path: String },
    #[error("video writer thread failed")]
    WriterThread,
}

/// Everything the recorder needs that is known before the first frame.
#[derive(Debug, Clone)]
pub struct RecordConfig {
    pub dir: PathBuf,
    pub codec: Codec,
    pub geom: Geometry,
    pub bitrate_kbps: u32,
    pub fps: u32,
    pub gop: u32,
    pub headroom_mb: u64,
    /// If set, recordings are refused unless this path is a mount point.
    /// Product builds set it to `/mnt/rec` so a missing card cannot silently
    /// fall back to the root filesystem.
    pub require_mount: Option<PathBuf>,
}

/// Owns the recorder state and both writer threads. Video packets and IMU
/// samples cross bounded channels so a slow SD-card write cannot stall the
/// capture or sensor threads.
pub struct Recorder {
    rec_id: RecId,
    dir: PathBuf,
    video_tx: Option<SyncSender<VideoItem>>,
    video_thread: Option<JoinHandle<Result<u64, RecordError>>>,
    imu_tx: Option<SyncSender<ImuItem>>,
    imu_thread: Option<JoinHandle<Result<u64, RecordError>>>,
    started_ns: u64,
    frames_count: u64,
    imu_count: u64,
    dropped: IndexDropped,
    errors: Vec<IndexError>,
    codec: IpcCodec,
    width: u32,
    height: u32,
    fps: u32,
    headroom_mb: u64,
    finished: bool,
    queue_dropped: u64,
    imu_dropped: u64,
}

enum VideoItem {
    Packet {
        data: Vec<u8>,
        frame_id: u64,
        pts_ns: u64,
    },
    Stop,
}

enum ImuItem {
    Sample(ImuSample),
    Stop,
}

impl Recorder {
    /// Create the clip directory and files. Fails before touching the camera
    /// if the target filesystem is below the configured headroom.
    pub fn begin(cfg: &RecordConfig) -> Result<(Self, RecId), RecordError> {
        if let Some(required) = &cfg.require_mount {
            if !is_mountpoint(required) {
                return Err(RecordError::NotMounted {
                    path: required.display().to_string(),
                });
            }
        }
        fs::create_dir_all(&cfg.dir)?;
        let free_mb = free_mb(&cfg.dir)?;
        if free_mb < cfg.headroom_mb {
            return Err(RecordError::NoSpace {
                need_mb: cfg.headroom_mb,
                free_mb,
            });
        }

        let rec_id = unique_rec_id(&cfg.dir)?;
        let dir = cfg.dir.join(format!("rec-{}", rec_id.as_str()));
        fs::create_dir(&dir)?;
        let video = create_file(&dir.join(VIDEO_FILE))?;
        let frames = create_file(&dir.join(FRAMES_FILE))?;
        let imu = create_file(&dir.join(IMU_FILE))?;

        let (video_tx, video_rx) = sync_channel::<VideoItem>(VIDEO_QUEUE_FRAMES);
        let video_thread = thread::spawn(move || {
            video_writer(
                video_rx,
                BufWriter::with_capacity(1 << 20, video),
                BufWriter::with_capacity(1 << 16, frames),
            )
        });
        let (imu_tx, imu_rx) = sync_channel::<ImuItem>(IMU_QUEUE_SAMPLES);
        let imu_thread =
            thread::spawn(move || imu_writer(imu_rx, BufWriter::with_capacity(1 << 20, imu)));

        Ok((
            Self {
                rec_id: rec_id.clone(),
                dir,
                video_tx: Some(video_tx),
                video_thread: Some(video_thread),
                imu_tx: Some(imu_tx),
                imu_thread: Some(imu_thread),
                started_ns: SystemTimebase::system_now().as_nanos(),
                frames_count: 0,
                imu_count: 0,
                dropped: IndexDropped::default(),
                errors: Vec::new(),
                codec: match cfg.codec {
                    Codec::H264 => IpcCodec::H264,
                    Codec::H265 => IpcCodec::H265,
                },
                width: cfg.geom.w,
                height: cfg.geom.h,
                fps: cfg.fps,
                headroom_mb: cfg.headroom_mb,
                finished: false,
                queue_dropped: 0,
                imu_dropped: 0,
            },
            rec_id,
        ))
    }

    pub fn rec_id(&self) -> &RecId {
        &self.rec_id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Hand one encoded packet to the writer thread. A full queue is an
    /// application-side drop, never backpressure on capture.
    pub fn video(&mut self, packet: &EncodedPacket) -> Result<(), RecordError> {
        if self.finished {
            return Err(RecordError::Finished);
        }
        let Some(tx) = self.video_tx.as_ref() else {
            return Err(RecordError::Finished);
        };
        let item = VideoItem::Packet {
            data: packet.data.clone(),
            frame_id: packet.frame_id,
            pts_ns: packet.pts.as_nanos(),
        };
        match tx.try_send(item) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.queue_dropped += 1;
                self.error(ErrorClass::Storage, "video writer queue full");
                Ok(())
            }
            Err(TrySendError::Disconnected(_)) => Err(RecordError::WriterThread),
        }
    }

    /// Hand one IMU sample to the writer thread. A full queue is counted and
    /// reported, never a blocking write on the sensor thread.
    pub fn imu(&mut self, sample: &ImuSample) -> Result<(), RecordError> {
        if self.finished {
            return Err(RecordError::Finished);
        }
        let Some(tx) = self.imu_tx.as_ref() else {
            return Err(RecordError::Finished);
        };
        match tx.try_send(ImuItem::Sample(*sample)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.imu_dropped += 1;
                self.error(ErrorClass::Storage, "imu writer queue full");
                Ok(())
            }
            Err(TrySendError::Disconnected(_)) => Err(RecordError::WriterThread),
        }
    }

    /// Record an error both in the index and in the daemon log path.
    pub fn error(&mut self, class: ErrorClass, message: impl Into<String>) {
        self.errors.push(IndexError {
            class,
            code: class.code(),
            message: message.into(),
            at_mono_ns: SystemTimebase::system_now().as_nanos(),
        });
    }

    pub fn set_dropped(&mut self, mut dropped: IndexDropped) {
        dropped.queue_dropped = dropped.queue_dropped.saturating_add(self.queue_dropped);
        dropped.imu_dropped = dropped.imu_dropped.saturating_add(self.imu_dropped);
        self.dropped = dropped;
    }

    pub fn free_mb(&self) -> Result<u64, RecordError> {
        free_mb(&self.dir)
    }

    pub fn below_headroom(&self) -> Result<bool, RecordError> {
        Ok(self.free_mb()? < self.headroom_mb)
    }

    /// Normal stop: flush, fsync, remux to `video.mkv`, write `index.json`,
    /// report `complete=true`. A remux failure keeps the raw file and records
    /// `E_STORAGE`; the recording itself is still complete.
    pub fn finish(mut self) -> Result<IndexSummary, RecordError> {
        let ended_ns = match self.flush_and_sync() {
            Ok(n) => n,
            Err(e) => {
                let _ = self.abort();
                return Err(e);
            }
        };
        // Unit tests use a synthetic packet; the real remux is exercised on
        // the board (HIL) where the stream is decodable.
        if !cfg!(test) {
            self.remux();
        }
        self.write_index(true, ended_ns)
    }

    /// Fault stop: best effort, `complete=false`. Still writes an index so the
    /// recording is identifiable rather than silently missing.
    pub fn abort(mut self) -> IndexSummary {
        let ended_ns = self
            .flush_and_sync()
            .unwrap_or_else(|_| SystemTimebase::system_now().as_nanos());
        match self.write_index(false, ended_ns) {
            Ok(index) => index,
            Err(_) => self.memory_index(false, ended_ns),
        }
    }

    fn flush_and_sync(&mut self) -> Result<u64, RecordError> {
        self.finished = true;
        if let Some(tx) = self.video_tx.take() {
            let _ = tx.send(VideoItem::Stop);
        }
        if let Some(tx) = self.imu_tx.take() {
            let _ = tx.send(ImuItem::Stop);
        }
        let video_result = match self.video_thread.take() {
            Some(handle) => match handle.join() {
                Ok(Ok(count)) => {
                    self.frames_count = count;
                    Ok(())
                }
                Ok(Err(e)) => {
                    self.error(ErrorClass::Storage, format!("video writer: {e}"));
                    Err(e)
                }
                Err(_) => {
                    self.error(ErrorClass::Storage, "video writer panicked");
                    Err(RecordError::WriterThread)
                }
            },
            None => Ok(()),
        };
        let imu_result = match self.imu_thread.take() {
            Some(handle) => match handle.join() {
                Ok(Ok(count)) => {
                    self.imu_count = count;
                    Ok(())
                }
                Ok(Err(e)) => {
                    self.error(ErrorClass::Storage, format!("imu writer: {e}"));
                    Err(e)
                }
                Err(_) => {
                    self.error(ErrorClass::Storage, "imu writer panicked");
                    Err(RecordError::WriterThread)
                }
            },
            None => Ok(()),
        };
        match (video_result, imu_result) {
            (Ok(()), Ok(())) => Ok(SystemTimebase::system_now().as_nanos()),
            (Err(e), _) => Err(e),
            (_, Err(e)) => Err(e),
        }
    }

    /// Lossless Annex-B -> Matroska remux. Failure is recorded, never fatal:
    /// the raw stream remains the evidence.
    fn remux(&mut self) {
        let raw = self.dir.join(VIDEO_FILE);
        let mkv = self.dir.join(MKV_FILE);
        let fps = self.fps.to_string();
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "h264", "-r", fps.as_str(), "-i"])
            .arg(&raw)
            .args(["-c", "copy"])
            .arg(&mkv)
            .status();
        match status {
            Ok(status) if status.success() => {
                if let Err(e) = fs::remove_file(&raw) {
                    self.error(
                        ErrorClass::Storage,
                        format!("remux succeeded but cannot remove {VIDEO_FILE}: {e}"),
                    );
                }
            }
            Ok(status) => self.error(
                ErrorClass::Storage,
                format!("ffmpeg remux exited with {status}"),
            ),
            Err(e) => self.error(ErrorClass::Storage, format!("ffmpeg remux failed: {e}")),
        }
    }

    fn write_index(&mut self, complete: bool, ended_ns: u64) -> Result<IndexSummary, RecordError> {
        let data_bytes = self.data_bytes();
        let mut index = self.build_index(complete, ended_ns, data_bytes);
        let encoded = serde_json::to_vec_pretty(&index)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        // Include the index itself in `bytes`, the directory's total size.
        index.bytes = data_bytes + encoded.len() as u64;
        let encoded = serde_json::to_vec_pretty(&index)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let tmp = self.dir.join("index.json.tmp");
        let _ = fs::remove_file(&tmp);
        let mut file = create_file(&tmp)?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, self.dir.join(INDEX_FILE))?;
        sync_dir(&self.dir)?;
        Ok(index)
    }

    fn memory_index(&self, complete: bool, ended_ns: u64) -> IndexSummary {
        self.build_index(complete, ended_ns, self.data_bytes())
    }

    fn build_index(&self, complete: bool, ended_ns: u64, bytes: u64) -> IndexSummary {
        let duration_ns = ended_ns.saturating_sub(self.started_ns);
        let duration_s = duration_ns as f64 / 1_000_000_000.0;
        IndexSummary {
            rec_id: self.rec_id.clone(),
            complete,
            started_mono_ns: self.started_ns,
            ended_mono_ns: ended_ns,
            duration_ms: duration_ns / 1_000_000,
            frames: self.frames_count,
            imu_samples: self.imu_count,
            dropped: self.dropped,
            bytes,
            codec: self.codec,
            width: self.width,
            height: self.height,
            timestamp_semantics: TimestampSemantics::Eof,
            clock_offset_ns: None,
            fps_actual: if duration_s > 0.0 {
                self.frames_count as f64 / duration_s
            } else {
                0.0
            },
            imu_rate_actual_hz: if duration_s > 0.0 {
                self.imu_count as f64 / duration_s
            } else {
                0.0
            },
            errors: self.errors.clone(),
        }
    }

    fn data_bytes(&self) -> u64 {
        [VIDEO_FILE, MKV_FILE, FRAMES_FILE, IMU_FILE]
            .iter()
            .filter_map(|name| fs::metadata(self.dir.join(name)).ok())
            .map(|m| m.len())
            .sum()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(tx) = self.video_tx.take() {
            let _ = tx.send(VideoItem::Stop);
        }
        if let Some(tx) = self.imu_tx.take() {
            let _ = tx.send(ImuItem::Stop);
        }
        if let Some(handle) = self.video_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.imu_thread.take() {
            let _ = handle.join();
        }
    }
}

fn video_writer(
    rx: Receiver<VideoItem>,
    mut video: BufWriter<File>,
    mut frames: BufWriter<File>,
) -> Result<u64, RecordError> {
    let mut count = 0u64;
    while let Ok(item) = rx.recv() {
        match item {
            VideoItem::Stop => break,
            VideoItem::Packet {
                data,
                frame_id,
                pts_ns,
            } => {
                video.write_all(&data)?;
                writeln!(frames, "{frame_id},{pts_ns}")?;
                count += 1;
            }
        }
    }
    video.flush()?;
    frames.flush()?;
    video.get_ref().sync_all()?;
    frames.get_ref().sync_all()?;
    Ok(count)
}

fn imu_writer(rx: Receiver<ImuItem>, mut imu: BufWriter<File>) -> Result<u64, RecordError> {
    let mut count = 0u64;
    while let Ok(item) = rx.recv() {
        match item {
            ImuItem::Stop => break,
            ImuItem::Sample(sample) => {
                writeln!(
                    imu,
                    "{},{:.7},{:.7},{:.7},{:.7},{:.7},{:.7}",
                    sample.t.as_nanos(),
                    sample.gyro[0],
                    sample.gyro[1],
                    sample.gyro[2],
                    sample.accel[0],
                    sample.accel[1],
                    sample.accel[2],
                )?;
                count += 1;
            }
        }
    }
    imu.flush()?;
    imu.get_ref().sync_all()?;
    Ok(count)
}

fn create_file(path: &Path) -> Result<File, std::io::Error> {
    OpenOptions::new().create_new(true).write(true).open(path)
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> Result<(), std::io::Error> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) -> Result<(), std::io::Error> {
    Ok(())
}

#[cfg(unix)]
pub fn free_mb(path: &Path) -> Result<u64, RecordError> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        RecordError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains NUL",
        ))
    })?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid C string and `stat` is writable.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(RecordError::Io(std::io::Error::last_os_error()));
    }
    let block = stat.f_frsize as u64;
    let available = stat.f_bavail as u64;
    Ok(available.saturating_mul(block) / (1024 * 1024))
}

#[cfg(not(unix))]
fn free_mb(_path: &Path) -> Result<u64, RecordError> {
    Ok(u64::MAX)
}

/// True when `path` and its parent live on different filesystems, i.e. a mount
/// is present. This is how a missing SD card is rejected before any directory
/// is created on the root filesystem.
pub fn is_mountpoint(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(here) = fs::metadata(path) else {
            return false;
        };
        let Some(parent) = path.parent() else {
            return false;
        };
        let Ok(up) = fs::metadata(parent) else {
            return false;
        };
        here.dev() != up.dev()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn unique_rec_id(dir: &Path) -> Result<RecId, RecordError> {
    for attempt in 0..16u32 {
        let id = format!(
            "{}-{:04x}",
            timestamp_id(),
            random_suffix() ^ attempt as u16
        );
        if !dir.join(format!("rec-{id}")).exists() {
            return Ok(RecId::new(id));
        }
    }
    Err(RecordError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "cannot allocate a unique recording id",
    )))
}

#[cfg(unix)]
fn timestamp_id() -> String {
    // SAFETY: libc fills `tm`; failure falls back to a numeric id below.
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::localtime_r(&now, &mut tm) };
    if ok.is_null() {
        return format!("{}", now);
    }
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(not(unix))]
fn timestamp_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

#[cfg(unix)]
fn random_suffix() -> u16 {
    use std::io::Read;
    let mut bytes = [0u8; 2];
    if let Ok(mut file) = File::open("/dev/urandom") {
        if file.read_exact(&mut bytes).is_ok() {
            return u16::from_le_bytes(bytes);
        }
    }
    (SystemTimebase::system_now().as_nanos() & 0xffff) as u16
}

#[cfg(not(unix))]
fn random_suffix() -> u16 {
    (SystemTimebase::system_now().as_nanos() & 0xffff) as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MonoTime;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tspi-cam-record-{tag}-{}-{}",
            std::process::id(),
            SystemTimebase::system_now().as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn config(dir: &Path, headroom_mb: u64) -> RecordConfig {
        RecordConfig {
            dir: dir.to_path_buf(),
            codec: Codec::H264,
            geom: Geometry::new(1920, 1080),
            bitrate_kbps: 10_000,
            fps: 30,
            gop: 60,
            headroom_mb,
            require_mount: None,
        }
    }

    #[test]
    fn finish_writes_complete_index_and_sidecars() {
        let root = temp_dir("finish");
        let (mut rec, rec_id) = Recorder::begin(&config(&root, 0)).expect("begin");
        rec.video(&EncodedPacket {
            frame_id: 7,
            pts: MonoTime(123),
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x65],
        })
        .expect("video");
        rec.imu(&ImuSample {
            t: MonoTime(456),
            gyro: [0.1, 0.2, 0.3],
            accel: [0.0, 0.0, 9.8],
            raw: [1, 2, 3, 4, 5, 6],
        })
        .expect("imu");

        let index = rec.finish().expect("finish");
        assert_eq!(index.rec_id, rec_id);
        assert!(index.complete);
        assert_eq!(index.frames, 1);
        assert_eq!(index.imu_samples, 1);
        assert_eq!(index.width, 1920);
        assert_eq!(index.height, 1080);
        assert!(index.bytes > 0);
        assert_eq!(index.timestamp_semantics, TimestampSemantics::Eof);

        let dir = root.join(format!("rec-{}", rec_id.as_str()));
        let frames = fs::read_to_string(dir.join("frames.csv")).expect("frames.csv");
        let imu = fs::read_to_string(dir.join("imu.csv")).expect("imu.csv");
        let index_text = fs::read_to_string(dir.join("index.json")).expect("index.json");
        assert_eq!(frames.trim(), "7,123");
        assert!(imu.trim().starts_with("456,"));
        assert!(index_text.contains("\"complete\": true"));

        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn abort_is_explicitly_incomplete() {
        let root = temp_dir("abort");
        let (mut rec, rec_id) = Recorder::begin(&config(&root, 0)).expect("begin");
        rec.error(ErrorClass::Hardware, "camera disappeared");
        let index = rec.abort();
        assert_eq!(index.rec_id, rec_id);
        assert!(!index.complete);
        assert_eq!(index.errors.len(), 1);
        assert_eq!(index.errors[0].class, ErrorClass::Hardware);
        fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn headroom_is_checked_before_creating_a_clip() {
        let root = temp_dir("headroom");
        let err = match Recorder::begin(&config(&root, u64::MAX)) {
            Ok(_) => panic!("must refuse"),
            Err(err) => err,
        };
        assert!(matches!(err, RecordError::NoSpace { .. }));
        let entries = fs::read_dir(&root).expect("read dir").count();
        assert_eq!(entries, 0);
        fs::remove_dir_all(root).ok();
    }
}
