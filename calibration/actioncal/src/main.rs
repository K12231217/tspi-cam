//! `actioncal`: capture a calibration session on the board.
//!
//! The solver lives on the PC (`tools/calib/solve.py`, OpenCV). The board only
//! captures deterministic data:
//!   static_imu.csv  — N seconds at rest for gyro/accel bias
//!   stills/*.nv12   — checkerboard poses for intrinsics
//!   motion/*.nv12   — checkerboard + IMU motion for R_ci and time offset
//!   stills.csv / motion.csv / meta.json
//!
//! The daemon must be stopped first: this tool takes the same `flock` on
//! `/var/lib/tspi-cam/device.lock`.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = linux::run() {
        eprintln!("actioncal: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("actioncal runs on the board only (linux)");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, File, OpenOptions};
    use std::io::{BufRead, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use action_contract::imu::ODR_HZ;
    use action_core::capture::v4l2::V4l2Capture;
    use action_core::capture::FrameSource;
    use action_core::imu::{ImuSource, Lsm6dsr};
    use action_core::types::Geometry;

    const DEFAULT_SESSION: &str = "/mnt/rec/records/calib";
    const DEFAULT_LOCK: &str = "/var/lib/tspi-cam/device.lock";
    const CAMERA_W: u32 = 1920;
    const CAMERA_H: u32 = 1080;
    const CAMERA_FPS: u32 = 30;
    const MOTION_FPS: u32 = 10;
    const CHECKER_COLS: u32 = 9;
    const CHECKER_ROWS: u32 = 6;
    const SQUARE_MM: f64 = 20.0;

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let args = Args::parse()?;
        let _lock = lock_device(&args.lock)?;
        let session = session_dir(&args.session);
        fs::create_dir_all(session.join("stills"))?;
        fs::create_dir_all(session.join("motion"))?;
        println!("session: {}", session.display());

        let mut imu = Lsm6dsr::new();
        imu.open(&args.imu, ODR_HZ)?;

        static_imu(&mut imu, &session, args.static_sec)?;

        let mut camera = V4l2Capture::open(&args.camera)?;
        let info = camera.start(Geometry::new(CAMERA_W, CAMERA_H), CAMERA_FPS)?;
        println!(
            "camera: {}x{} stride={} vstride={}",
            info.geom.w, info.geom.h, info.stride, info.vstride
        );

        stills(&mut camera, &session, &info, args.stills)?;
        motion(&mut camera, imu, &session, &info, args.motion_sec)?;
        camera.stop();

        let meta = serde_json::json!({
            "camera": args.camera,
            "imu": args.imu,
            "width": info.geom.w,
            "height": info.geom.h,
            "stride": info.stride,
            "vstride": info.vstride,
            "fps": CAMERA_FPS,
            "motion_fps": MOTION_FPS,
            "checkerboard": {"cols": CHECKER_COLS, "rows": CHECKER_ROWS, "square_mm": SQUARE_MM},
            "stills": args.stills,
            "motion_sec": args.motion_sec,
            "static_sec": args.static_sec,
            "imu_odr_hz": ODR_HZ,
            "created_unix": now_unix(),
        });
        fs::write(session.join("meta.json"), serde_json::to_vec_pretty(&meta)?)?;
        println!("done: {}", session.display());
        Ok(())
    }

    struct Args {
        camera: String,
        imu: String,
        session: PathBuf,
        lock: PathBuf,
        stills: usize,
        static_sec: u64,
        motion_sec: u64,
    }

    impl Args {
        fn parse() -> Result<Self, String> {
            let mut args = std::env::args().skip(1);
            let mut out = Self {
                camera: "/dev/video0".to_string(),
                imu: "/dev/spidev3.0".to_string(),
                session: PathBuf::from(DEFAULT_SESSION),
                lock: PathBuf::from(DEFAULT_LOCK),
                stills: 25,
                static_sec: 60,
                motion_sec: 20,
            };
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--camera" => out.camera = next(&mut args, "--camera")?,
                    "--imu" => out.imu = next(&mut args, "--imu")?,
                    "--session" => out.session = PathBuf::from(next(&mut args, "--session")?),
                    "--lock" => out.lock = PathBuf::from(next(&mut args, "--lock")?),
                    "--stills" => out.stills = parse_num(&mut args, "--stills")?,
                    "--static-sec" => out.static_sec = parse_num(&mut args, "--static-sec")?,
                    "--motion-sec" => out.motion_sec = parse_num(&mut args, "--motion-sec")?,
                    "--help" | "-h" => {
                        return Err(
                            "usage: actioncal [--camera DEV] [--imu DEV] [--session DIR] \
                             [--stills N] [--static-sec S] [--motion-sec S]"
                                .to_string(),
                        );
                    }
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            Ok(out)
        }
    }

    fn next(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
        args.next().ok_or_else(|| format!("{flag} needs a value"))
    }

    fn parse_num<T: std::str::FromStr>(
        args: &mut impl Iterator<Item = String>,
        flag: &str,
    ) -> Result<T, String> {
        let raw = next(args, flag)?;
        raw.parse()
            .map_err(|_| format!("{flag}: invalid number {raw}"))
    }

    fn lock_device(path: &Path) -> Result<File, Box<dyn std::error::Error>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn flock(fd: i32, operation: i32) -> i32;
        }
        // SAFETY: `file` owns a valid descriptor.
        let rc = unsafe { flock(file.as_raw_fd(), 2 | 4) };
        if rc != 0 {
            return Err(
                "device lock is held; stop actiond before calibrating (`sudo systemctl stop actiond`)"
                    .into(),
            );
        }
        Ok(file)
    }

    fn session_dir(base: &Path) -> PathBuf {
        base.join(format!("session-{}", now_unix()))
    }

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn wait_enter(prompt: &str) -> Result<(), Box<dyn std::error::Error>> {
        print!("{prompt}");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(())
    }

    fn static_imu(
        imu: &mut Lsm6dsr,
        session: &Path,
        seconds: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if seconds == 0 {
            return Ok(());
        }
        wait_enter(&format!(
            "stand still for {seconds}s, then press Enter to start static IMU capture"
        ))?;
        let mut file = File::create(session.join("static_imu.csv"))?;
        writeln!(file, "t_mono_ns,gx,gy,gz,ax,ay,az")?;
        let period = Duration::from_nanos(1_000_000_000 / u64::from(ODR_HZ));
        let start = Instant::now();
        let mut next = start;
        while start.elapsed() < Duration::from_secs(seconds) {
            let sample = imu.read()?;
            writeln!(
                file,
                "{},{:.7},{:.7},{:.7},{:.7},{:.7},{:.7}",
                sample.t.as_nanos(),
                sample.gyro[0],
                sample.gyro[1],
                sample.gyro[2],
                sample.accel[0],
                sample.accel[1],
                sample.accel[2],
            )?;
            next += period;
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
            } else {
                next = now;
            }
        }
        file.sync_all()?;
        Ok(())
    }

    fn stills(
        camera: &mut V4l2Capture,
        session: &Path,
        info: &action_core::capture::SourceInfo,
        count: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if count == 0 {
            return Ok(());
        }
        let mut csv = File::create(session.join("stills.csv"))?;
        writeln!(csv, "frame_id,t_mono_ns")?;
        for index in 0..count {
            wait_enter(&format!(
                "pose {}/{}: place the checkerboard, then press Enter",
                index + 1,
                count
            ))?;
            let lease = camera
                .next_frame(Duration::from_secs(1))?
                .ok_or("camera produced no frame")?;
            let planes = lease.planes();
            let mut out = File::create(session.join(format!("stills/{index:03}.nv12")))?;
            out.write_all(planes[0])?;
            out.write_all(planes[1])?;
            out.sync_all()?;
            writeln!(csv, "{},{}", lease.id, lease.pts.as_nanos())?;
            let _ = info;
        }
        csv.sync_all()?;
        Ok(())
    }

    fn motion(
        camera: &mut V4l2Capture,
        mut imu: Lsm6dsr,
        session: &Path,
        info: &action_core::capture::SourceInfo,
        seconds: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if seconds == 0 {
            return Ok(());
        }
        wait_enter(&format!(
            "move the checkerboard/camera smoothly for {seconds}s, then press Enter to start"
        ))?;
        let stop = Arc::new(AtomicBool::new(false));
        let imu_session = session.to_path_buf();
        let imu_stop = Arc::clone(&stop);
        let imu_handle = thread::spawn(move || -> Result<(), String> {
            let mut file =
                File::create(imu_session.join("motion_imu.csv")).map_err(|e| e.to_string())?;
            writeln!(file, "t_mono_ns,gx,gy,gz,ax,ay,az").map_err(|e| e.to_string())?;
            let period = Duration::from_nanos(1_000_000_000 / u64::from(ODR_HZ));
            let mut next = Instant::now();
            while !imu_stop.load(Ordering::Acquire) {
                let sample = imu.read().map_err(|e| e.to_string())?;
                writeln!(
                    file,
                    "{},{:.7},{:.7},{:.7},{:.7},{:.7},{:.7}",
                    sample.t.as_nanos(),
                    sample.gyro[0],
                    sample.gyro[1],
                    sample.gyro[2],
                    sample.accel[0],
                    sample.accel[1],
                    sample.accel[2],
                )
                .map_err(|e| e.to_string())?;
                next += period;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else {
                    next = now;
                }
            }
            file.sync_all().map_err(|e| e.to_string())?;
            Ok(())
        });

        let mut csv = File::create(session.join("motion.csv"))?;
        writeln!(csv, "frame_id,t_mono_ns")?;
        let start = Instant::now();
        let interval = Duration::from_millis(1000 / u64::from(MOTION_FPS));
        let mut last = Instant::now() - interval;
        let mut index = 0usize;
        while start.elapsed() < Duration::from_secs(seconds) {
            if let Some(lease) = camera.next_frame(Duration::from_millis(200))? {
                if last.elapsed() >= interval {
                    last = Instant::now();
                    let planes = lease.planes();
                    let mut out =
                        File::create(session.join(format!("motion/{:03}.nv12", lease.id)))?;
                    out.write_all(planes[0])?;
                    out.write_all(planes[1])?;
                    out.sync_all()?;
                    writeln!(csv, "{},{}", lease.id, lease.pts.as_nanos())?;
                    index += 1;
                }
            }
        }
        stop.store(true, Ordering::Release);
        let joined = imu_handle.join().map_err(|_| "imu thread panicked")?;
        joined?;
        csv.sync_all()?;
        let meta = serde_json::json!({
            "width": info.geom.w,
            "height": info.geom.h,
            "stride": info.stride,
            "frames": index,
        });
        fs::write(
            session.join("motion_meta.json"),
            serde_json::to_vec_pretty(&meta)?,
        )?;
        Ok(())
    }
}
