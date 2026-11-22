//! `actiond`: recording daemon. Sole owner of the camera, IMU and storage.
//!
//! v1 serves the control socket directly (the same JSON-RPC/NDJSON contract as
//! `docs/design/ipc.md`). It binds the socket itself for manual HIL runs; a
//! systemd socket unit can replace this later without changing the protocol.
//!
//! The recording path is one vertical slice: `record.start` opens V4L2 + MPP +
//! SPI and starts the capture/IMU threads; `record.stop` drains the encoder and
//! finalizes `index.json`.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = linux::run() {
        eprintln!("actiond: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("actiond runs on the board only (linux); host builds are for checking");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, File, OpenOptions};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread;
    use std::time::{Duration, Instant};

    use action_config::Config;
    use action_contract::sensor;
    use action_core::encode::Codec as CoreCodec;
    use action_core::preview::PreviewSource;
    use action_core::record::{free_mb, RecordConfig};
    use action_core::session::{Session, SessionConfig, SessionError, Stats};
    use action_core::types::Geometry;
    use action_ipc::error::{ErrorClass, RpcError, StateReason};
    use action_ipc::event::Progress;
    use action_ipc::params::{
        Codec as IpcCodec, DeleteParams, HelloParams, ListParams, RecId, StartParams, StopParams,
    };
    use action_ipc::results::{
        CalibrateEntered, CalibrateLeft, CameraInfo, ConfigView, Deleted, DeviceInfo, Dropped,
        EncodeInfo, EncoderLimits, FrameFormat, HelloResult, IndexSummary, ListResult,
        MediaSubscribed, Ok, SensorInfo, Started, State, Status, Subscribed,
    };
    use action_ipc::wire::{Id, Notification, Request, Response};
    use action_ipc::{Call, Event as WireEvent, API_VERSION};

    const DEFAULT_CONFIG: &str = "/etc/tspi-cam/actiond.toml";
    const DEFAULT_SOCKET: &str = "/run/tspi-cam/record.sock";
    const DEFAULT_MEDIA_SOCKET: &str = "/run/tspi-cam/media.sock";
    const DEFAULT_LOCK: &str = "/var/lib/tspi-cam/device.lock";

    static SHUTDOWN: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_signal(_signal: libc::c_int) {
        SHUTDOWN.store(true, Ordering::Release);
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let args = Args::parse()?;
        let config = Config::load(&args.config).unwrap_or_else(|e| {
            eprintln!(
                "warning: cannot load {:?} ({e}); using defaults",
                args.config
            );
            Config::default()
        });
        env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or(&config.log.level),
        )
        .init();

        log::info!(
            "actiond starting: camera={} imu={} socket={}",
            config.camera.device,
            config.imu.device,
            args.socket.display()
        );

        let _lock = lock_device(&args.lock)?;
        let record_listener = bind_socket(&args.socket)?;
        let media_listener = bind_socket(&args.media_socket)?;
        let preview = Arc::new(PreviewSource::start(
            config.preview.device.clone(),
            Geometry::new(config.preview.width, config.preview.height),
            config.preview.max_fps,
        ));
        let daemon = Arc::new(Daemon::new(config, preview));

        // systemd stop (SIGTERM) must finalize the current recording, not
        // drop its index. The accept loop polls a flag because `accept()` is
        // otherwise uninterruptible on this libc.
        // SAFETY: the handler only stores an atomic; that is signal-safe.
        unsafe {
            libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        }
        record_listener.set_nonblocking(true)?;

        let media_daemon = Arc::clone(&daemon);
        thread::spawn(move || {
            for stream in media_listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let daemon = Arc::clone(&media_daemon);
                        thread::spawn(move || {
                            if let Err(e) = handle_media_conn(stream, daemon) {
                                log::warn!("media connection ended: {e}");
                            }
                        });
                    }
                    Err(e) => log::warn!("media accept failed: {e}"),
                }
            }
        });

        loop {
            if SHUTDOWN.load(Ordering::Acquire) {
                break;
            }
            match record_listener.accept() {
                Ok((stream, _)) => {
                    let daemon = Arc::clone(&daemon);
                    thread::spawn(move || {
                        if let Err(e) = handle_conn(stream, daemon) {
                            log::warn!("connection ended: {e}");
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(e) => log::warn!("accept failed: {e}"),
            }
        }
        daemon.shutdown();
        Ok(())
    }

    struct Args {
        config: PathBuf,
        socket: PathBuf,
        media_socket: PathBuf,
        lock: PathBuf,
    }

    impl Args {
        fn parse() -> Result<Self, String> {
            let mut args = std::env::args().skip(1);
            let mut config = PathBuf::from(DEFAULT_CONFIG);
            let mut socket = PathBuf::from(DEFAULT_SOCKET);
            let mut media_socket = PathBuf::from(DEFAULT_MEDIA_SOCKET);
            let mut lock = PathBuf::from(DEFAULT_LOCK);
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--config" => {
                        config = args
                            .next()
                            .ok_or_else(|| "--config needs a path".to_string())?
                            .into();
                    }
                    "--socket" => {
                        socket = args
                            .next()
                            .ok_or_else(|| "--socket needs a path".to_string())?
                            .into();
                    }
                    "--media-socket" => {
                        media_socket = args
                            .next()
                            .ok_or_else(|| "--media-socket needs a path".to_string())?
                            .into();
                    }
                    "--lock" => {
                        lock = args
                            .next()
                            .ok_or_else(|| "--lock needs a path".to_string())?
                            .into();
                    }
                    "--help" | "-h" => {
                        return Err(
                            "usage: actiond [--config PATH] [--socket PATH] [--media-socket PATH] [--lock PATH]"
                                .to_string(),
                        );
                    }
                    other if !other.starts_with('-') => config = other.into(),
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            Ok(Self {
                config,
                socket,
                media_socket,
                lock,
            })
        }
    }

    fn lock_device(path: &Path) -> Result<File, Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(path)?;
        use std::os::unix::io::AsRawFd;
        // SAFETY: `file` owns a valid descriptor.
        let ret = unsafe { flock(file.as_raw_fd(), 2 | 4) };
        if ret != 0 {
            return Err(
                format!("device lock {} is held by another process", path.display()).into(),
            );
        }
        Ok(file)
    }

    fn bind_socket(path: &Path) -> Result<UnixListener, Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
        Ok(listener)
    }

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    struct Daemon {
        config: Config,
        state: Mutex<Slot>,
        preview: Arc<PreviewSource>,
    }

    enum Slot {
        Idle,
        Recording(Active),
        Stopping(Stopping),
    }

    struct Active {
        session: Session,
        stats: Arc<Stats>,
    }

    struct Stopping {
        stats: Arc<Stats>,
        started: u64,
    }

    impl Daemon {
        fn new(config: Config, preview: Arc<PreviewSource>) -> Self {
            Self {
                config,
                state: Mutex::new(Slot::Idle),
                preview,
            }
        }

        /// SIGTERM/SIGINT path: stop the active recording and let
        /// `Session::stop` write the index. A stopping session is left to its
        /// existing thread; process exit is bounded by systemd's TimeoutStopSec.
        fn shutdown(&self) {
            let Ok(mut slot) = self.state.lock() else {
                return;
            };
            match std::mem::replace(&mut *slot, Slot::Idle) {
                Slot::Recording(active) => {
                    if let Err(e) = active.session.stop() {
                        log::error!("shutdown finalize failed: {e}");
                    }
                }
                other => *slot = other,
            }
        }

        fn lock_state(&self) -> Result<MutexGuard<'_, Slot>, RpcError> {
            self.state
                .lock()
                .map_err(|_| RpcError::class(ErrorClass::Ipc, "state lock poisoned"))
        }

        fn dispatch(&self, call: &Call) -> Result<serde_json::Value, RpcError> {
            match call {
                Call::Hello(params) => self.hello(params),
                Call::RecordStatus => self.status(),
                Call::RecordStart(params) => self.start(params),
                Call::RecordStop(params) => self.stop(params),
                Call::RecordList(params) => self.list(params),
                Call::RecordGet(id) => self.get(id),
                Call::RecordDelete(params) => self.delete(params),
                Call::RecordSubscribe => self.subscribe(),
                Call::DeviceInfo => self.device_info(),
                Call::DeviceConfigGet => self.config_view(),
                // Present in the contract but intentionally not in this slice.
                Call::MediaSubscribe(_) | Call::MediaUnsubscribe => Err(RpcError::class(
                    ErrorClass::Ipc,
                    "media socket is not implemented in this build",
                )),
                Call::DeviceConfigSet(_) => Err(RpcError::class(
                    ErrorClass::Ipc,
                    "device.config.set is not implemented",
                )),
                Call::DeviceCalibrateEnter => Err(RpcError::class(
                    ErrorClass::Ipc,
                    "calibration handoff is not implemented",
                )),
                Call::DeviceCalibrateLeave => Err(RpcError::class(
                    ErrorClass::Ipc,
                    "calibration handoff is not implemented",
                )),
                Call::SystemLogTail(_) => Err(RpcError::class(
                    ErrorClass::Ipc,
                    "system.log.tail is not implemented",
                )),
                Call::SystemShutdown(_) => Err(RpcError::class(
                    ErrorClass::Ipc,
                    "system.shutdown is not implemented",
                )),
            }
        }

        fn hello(&self, params: &HelloParams) -> Result<serde_json::Value, RpcError> {
            log::info!("hello from {} (api {})", params.client, params.api_version);
            value(HelloResult {
                api_version: API_VERSION,
                server: "actiond".to_string(),
                build: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
            })
        }

        fn status(&self) -> Result<serde_json::Value, RpcError> {
            let disk = free_mb(Path::new(&self.config.record.dir)).unwrap_or(0);
            let slot = self.lock_state()?;
            let status = match &*slot {
                Slot::Idle => Status {
                    state: State::Idle,
                    rec_id: None,
                    elapsed_ms: 0,
                    frames: 0,
                    imu_samples: 0,
                    dropped: Dropped::default(),
                    disk_free_mb: disk,
                    camera: CameraInfo {
                        width: self.config.camera.width,
                        height: self.config.camera.height,
                        fps: self.config.camera.fps,
                    },
                    encode: EncodeInfo {
                        codec: IpcCodec::H264,
                        bitrate_kbps: self.config.record.bitrate_kbps,
                    },
                    last_error: None,
                },
                Slot::Recording(active) => status_from_stats(&active.stats, State::Recording, disk),
                Slot::Stopping(stopping) => {
                    let mut status = status_from_stats(&stopping.stats, State::Stopping, disk);
                    status.elapsed_ms = action_core::clock::SystemTimebase::system_now()
                        .as_nanos()
                        .saturating_sub(stopping.started)
                        / 1_000_000;
                    status
                }
            };
            value(status)
        }

        fn start(&self, params: &StartParams) -> Result<serde_json::Value, RpcError> {
            if !sensor::is_supported_resolution(params.encode.width, params.encode.height) {
                return Err(RpcError::class(
                    ErrorClass::Config,
                    format!(
                        "resolution {}x{} is not supported",
                        params.encode.width, params.encode.height
                    ),
                ));
            }
            let codec = match params.codec {
                IpcCodec::H264 => CoreCodec::H264,
                IpcCodec::H265 => CoreCodec::H265,
            };
            let fps = self.config.camera.fps.max(1);
            let cfg = SessionConfig {
                camera_device: self.config.camera.device.clone(),
                imu_device: self.config.imu.device.clone(),
                record: RecordConfig {
                    dir: PathBuf::from(&self.config.record.dir),
                    codec,
                    geom: Geometry::new(params.encode.width, params.encode.height),
                    bitrate_kbps: params.bitrate_kbps,
                    fps,
                    gop: fps.saturating_mul(2),
                    headroom_mb: self.config.record.storage_headroom_mb,
                    require_mount: self.config.record.require_mount.as_ref().map(PathBuf::from),
                },
            };

            let mut slot = self.lock_state()?;
            match &*slot {
                Slot::Idle => {}
                Slot::Recording(_) => {
                    return Err(RpcError::state(
                        StateReason::AlreadyRecording,
                        "already recording",
                    ));
                }
                Slot::Stopping(_) => {
                    return Err(RpcError::state(
                        StateReason::BusyStopping,
                        "still finalizing the previous recording",
                    ));
                }
            }

            let session = Session::start(cfg).map_err(session_error)?;
            let stats = session.stats();
            let rec_id = stats.rec_id.clone();
            *slot = Slot::Recording(Active { session, stats });
            value(Started {
                rec_id,
                state: State::Recording,
            })
        }

        fn stop(&self, _params: &StopParams) -> Result<serde_json::Value, RpcError> {
            let active = {
                let mut slot = self.lock_state()?;
                let (stats, started) = match &*slot {
                    Slot::Recording(active) => (Arc::clone(&active.stats), active.stats.started_ns),
                    Slot::Idle => {
                        return Err(RpcError::state(StateReason::NotRecording, "not recording"));
                    }
                    Slot::Stopping(_) => {
                        return Err(RpcError::state(
                            StateReason::BusyStopping,
                            "still finalizing",
                        ));
                    }
                };
                let replacement = Slot::Stopping(Stopping { stats, started });
                match std::mem::replace(&mut *slot, replacement) {
                    Slot::Recording(active) => active,
                    _ => unreachable!("state was checked above"),
                }
            };

            let result = active.session.stop();
            if let Ok(mut slot) = self.state.lock() {
                *slot = Slot::Idle;
            }
            let index = result.map_err(session_error)?;
            value(index)
        }

        fn subscribe(&self) -> Result<serde_json::Value, RpcError> {
            value(Subscribed { subscribed: true })
        }

        fn progress(&self) -> Option<Progress> {
            let slot = self.state.lock().ok()?;
            match &*slot {
                Slot::Recording(active) => Some(progress(&active.stats)),
                Slot::Stopping(stopping) => Some(progress(&stopping.stats)),
                Slot::Idle => None,
            }
        }

        fn list(&self, params: &ListParams) -> Result<serde_json::Value, RpcError> {
            let mut records = scan_records(Path::new(&self.config.record.dir))?;
            records.sort_by_key(|a| std::cmp::Reverse(a.started_mono_ns));
            let before = params.before.as_ref().map(RecId::as_str);
            let filtered: Vec<IndexSummary> = records
                .into_iter()
                .filter(|r| before.is_none_or(|id| r.rec_id.as_str() < id))
                .collect();
            let limit = usize::from(params.limit.max(1));
            let has_more = filtered.len() > limit;
            let page: Vec<IndexSummary> = filtered.into_iter().take(limit).collect();
            let next = if has_more {
                page.last().map(|r| r.rec_id.clone())
            } else {
                None
            };
            value(ListResult {
                records: page,
                next,
            })
        }

        fn get(&self, id: &RecId) -> Result<serde_json::Value, RpcError> {
            value(read_index(Path::new(&self.config.record.dir), id)?)
        }

        fn delete(&self, params: &DeleteParams) -> Result<serde_json::Value, RpcError> {
            if !params.confirm {
                return Err(RpcError::invalid_params(
                    "confirm",
                    "record.delete requires confirm=true",
                ));
            }
            {
                let slot = self.lock_state()?;
                if let Slot::Recording(active) = &*slot {
                    if active.stats.rec_id == params.rec_id {
                        return Err(RpcError::state(
                            StateReason::Recording,
                            "cannot delete the recording in progress",
                        ));
                    }
                }
            }
            let dir =
                Path::new(&self.config.record.dir).join(format!("rec-{}", params.rec_id.as_str()));
            let bytes = dir_bytes(&dir)?;
            let deleting = dir.with_file_name(format!("rec-{}-deleting", params.rec_id.as_str()));
            fs::rename(&dir, &deleting).map_err(storage_error)?;
            fs::remove_dir_all(&deleting).map_err(storage_error)?;
            value(Deleted {
                deleted_bytes: bytes,
            })
        }

        fn device_info(&self) -> Result<serde_json::Value, RpcError> {
            value(DeviceInfo {
                sensor: SensorInfo {
                    w: sensor::SOURCE_WIDTH,
                    h: sensor::SOURCE_HEIGHT,
                    fps: sensor::SOURCE_FPS,
                    mode: sensor::MBUS_MODE.to_string(),
                },
                encoders: EncoderLimits {
                    h264_fps_1080p: 36,
                    h265_fps_1080p: 36,
                },
                imu: action_ipc::results::ImuInfo {
                    who_am_i: 0x6B,
                    odr_hz: action_contract::imu::ODR_HZ,
                },
                build: env!("CARGO_PKG_VERSION").to_string(),
            })
        }

        fn config_view(&self) -> Result<serde_json::Value, RpcError> {
            let view = ConfigView(serde_json::json!({
                "camera": {
                    "device": self.config.camera.device,
                    "width": self.config.camera.width,
                    "height": self.config.camera.height,
                    "fps": self.config.camera.fps,
                },
                "imu": {
                    "device": self.config.imu.device,
                    "rate_hz": self.config.imu.rate_hz,
                },
                "record": {
                    "dir": self.config.record.dir,
                    "storage_headroom_mb": self.config.record.storage_headroom_mb,
                    "bitrate_kbps": self.config.record.bitrate_kbps,
                },
            }));
            value(view)
        }
    }

    fn status_from_stats(stats: &Stats, state: State, disk_free_mb: u64) -> Status {
        Status {
            state,
            rec_id: Some(stats.rec_id.clone()),
            elapsed_ms: stats.elapsed_ms(),
            frames: stats.frames.load(Ordering::Relaxed),
            imu_samples: stats.imu_samples.load(Ordering::Relaxed),
            dropped: stats.dropped(),
            disk_free_mb,
            camera: stats.camera,
            encode: stats.encode,
            last_error: stats.last_error(),
        }
    }

    fn progress(stats: &Stats) -> Progress {
        Progress {
            rec_id: stats.rec_id.clone(),
            elapsed_ms: stats.elapsed_ms(),
            frames: stats.frames.load(Ordering::Relaxed),
            imu_samples: stats.imu_samples.load(Ordering::Relaxed),
            dropped: stats.dropped(),
        }
    }

    fn session_error(e: SessionError) -> RpcError {
        match &e {
            SessionError::Capture(_) | SessionError::Encode(_) | SessionError::Imu(_) => {
                RpcError::class(ErrorClass::Hardware, e.to_string())
            }
            SessionError::Record(action_core::record::RecordError::NoSpace { .. })
            | SessionError::Record(action_core::record::RecordError::Io(_))
            | SessionError::Record(action_core::record::RecordError::NotMounted { .. }) => {
                RpcError::class(ErrorClass::Storage, e.to_string())
            }
            SessionError::Record(_) => RpcError::class(ErrorClass::Storage, e.to_string()),
            SessionError::Thread(_) | SessionError::Panicked => {
                RpcError::class(ErrorClass::Ipc, e.to_string())
            }
        }
    }

    fn storage_error(e: std::io::Error) -> RpcError {
        RpcError::class(ErrorClass::Storage, e.to_string())
    }

    fn value<T: serde::Serialize>(value: T) -> Result<serde_json::Value, RpcError> {
        serde_json::to_value(value)
            .map_err(|e| RpcError::class(ErrorClass::Ipc, format!("serialize result: {e}")))
    }

    fn scan_records(dir: &Path) -> Result<Vec<IndexSummary>, RpcError> {
        let entries = fs::read_dir(dir).map_err(storage_error)?;
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(id) = name.strip_prefix("rec-") else {
                continue;
            };
            if let Ok(index) = read_index(dir, &RecId::new(id)) {
                out.push(index);
            }
        }
        Ok(out)
    }

    fn read_index(dir: &Path, id: &RecId) -> Result<IndexSummary, RpcError> {
        let path = dir.join(format!("rec-{}", id.as_str())).join("index.json");
        let text = fs::read_to_string(&path).map_err(storage_error)?;
        serde_json::from_str(&text)
            .map_err(|e| RpcError::class(ErrorClass::Storage, format!("bad index.json: {e}")))
    }

    fn dir_bytes(dir: &Path) -> Result<u64, RpcError> {
        let entries = fs::read_dir(dir).map_err(storage_error)?;
        let mut total = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                total += fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            }
        }
        Ok(total)
    }

    fn handle_conn(stream: UnixStream, daemon: Arc<Daemon>) -> std::io::Result<()> {
        let reader_stream = stream.try_clone()?;
        let writer = Arc::new(Mutex::new(stream));
        let mut reader = BufReader::new(reader_stream);
        let subscribed = Arc::new(AtomicBool::new(false));
        let mut line = String::new();

        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let request = match Request::decode(line.trim_end()) {
                Ok(request) => request,
                Err(error) => {
                    let _ = write_response(&writer, &Response::failure(Id::Number(0), error));
                    continue;
                }
            };
            let is_subscribe = matches!(request.call, Call::RecordSubscribe);
            let response = match daemon.dispatch(&request.call) {
                Ok(result) => Response::success(request.id, result),
                Err(error) => Response::failure(request.id, error),
            };
            let _ = write_response(&writer, &response);
            if is_subscribe && response.error.is_none() && !subscribed.swap(true, Ordering::AcqRel)
            {
                spawn_notifier(
                    Arc::clone(&writer),
                    Arc::clone(&daemon),
                    Arc::clone(&subscribed),
                );
            }
        }
        subscribed.store(false, Ordering::Release);
        Ok(())
    }

    fn handle_media_conn(stream: UnixStream, daemon: Arc<Daemon>) -> std::io::Result<()> {
        let reader_stream = stream.try_clone()?;
        let mut reader = BufReader::new(reader_stream);
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let request = match Request::decode(line.trim_end()) {
            Ok(request) => request,
            Err(error) => {
                let writer = Arc::new(Mutex::new(stream));
                let _ = write_response(&writer, &Response::failure(Id::Number(0), error));
                return Ok(());
            }
        };
        let Call::MediaSubscribe(params) = request.call else {
            let writer = Arc::new(Mutex::new(stream));
            let error =
                RpcError::class(ErrorClass::Ipc, "media socket only accepts media.subscribe");
            let _ = write_response(&writer, &Response::failure(request.id, error));
            return Ok(());
        };

        let geom = daemon.preview.geometry();
        let ack = MediaSubscribed {
            subscribed: true,
            width: geom.w,
            height: geom.h,
            format: FrameFormat::Nv12,
        };
        let result = serde_json::to_value(ack)
            .map_err(|e| std::io::Error::other(format!("serialize ack: {e}")))?;
        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
        let writer = Arc::new(Mutex::new(stream));
        write_response(&writer, &Response::success(request.id, result))?;

        let fps = u32::from(params.max_fps.max(1)).min(daemon.preview.fps().max(1));
        let interval = Duration::from_millis(1000 / u64::from(fps.max(1)));
        let mut last_id: Option<u64> = None;
        let mut last_sent = Instant::now() - interval;

        loop {
            if let Some(frame) = daemon.preview.latest() {
                if last_id != Some(frame.frame_id) && last_sent.elapsed() >= interval {
                    let header = action_ipc::results::FrameHeader {
                        frame_id: frame.frame_id,
                        pts_ns: frame.pts.as_nanos(),
                        width: frame.width,
                        height: frame.height,
                        format: FrameFormat::Nv12,
                        stride: frame.stride,
                        payload_len: frame.payload.len() as u32,
                    };
                    let notification = Notification::new(WireEvent::MediaFrame(header));
                    let mut bytes = serde_json::to_vec(&notification)
                        .map_err(|e| std::io::Error::other(format!("serialize frame: {e}")))?;
                    bytes.push(b'\n');
                    let mut writer = writer
                        .lock()
                        .map_err(|_| std::io::Error::other("media writer poisoned"))?;
                    if writer
                        .write_all(&bytes)
                        .and_then(|_| writer.write_all(&frame.payload))
                        .and_then(|_| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                    last_id = Some(frame.frame_id);
                    last_sent = Instant::now();
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn write_response(writer: &Arc<Mutex<UnixStream>>, response: &Response) -> std::io::Result<()> {
        write_json(writer, response)
    }

    fn write_notification(
        writer: &Arc<Mutex<UnixStream>>,
        notification: &Notification,
    ) -> std::io::Result<()> {
        write_json(writer, notification)
    }

    fn write_json<T: serde::Serialize>(
        writer: &Arc<Mutex<UnixStream>>,
        value: &T,
    ) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(value)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        bytes.push(b'\n');
        let mut stream = writer
            .lock()
            .map_err(|_| std::io::Error::other("writer poisoned"))?;
        stream.write_all(&bytes)?;
        stream.flush()
    }

    fn spawn_notifier(
        writer: Arc<Mutex<UnixStream>>,
        daemon: Arc<Daemon>,
        subscribed: Arc<AtomicBool>,
    ) {
        thread::spawn(move || {
            while subscribed.load(Ordering::Acquire) {
                if let Some(progress) = daemon.progress() {
                    let notification = Notification::new(WireEvent::RecordProgress(progress));
                    if write_notification(&writer, &notification).is_err() {
                        break;
                    }
                }
                thread::sleep(Duration::from_secs(1));
            }
            subscribed.store(false, Ordering::Release);
        });
    }

    // Keep these imports referenced so a future daemon can implement the
    // contract without a second round of import churn.
    #[allow(dead_code)]
    fn _contract_markers() {
        let _ = CalibrateEntered {
            lock: action_ipc::results::LockState::Held,
        };
        let _ = CalibrateLeft { reopened: false };
        let _ = MediaSubscribed {
            subscribed: false,
            width: 0,
            height: 0,
            format: action_ipc::results::FrameFormat::Nv12,
        };
        let _ = Ok { ok: false };
    }
}
