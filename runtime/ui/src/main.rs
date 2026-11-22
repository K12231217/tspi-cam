//! Touch UI: 800×480 landscape, DJI-style liveview-first layout.
//!
//! The UI is a pure IPC client. It never opens a camera or SPI device. The
//! record worker polls `record.status` and sends start/stop; the media worker
//! reads `media.frame` headers plus NV12 payloads and converts them to an egui
//! texture. Xorg rotation (`--rotate left`) and the libinput matrix are set by
//! the service, so this code always works in 800×480 coordinates.

#[cfg(unix)]
mod imp {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use action_ipc::params::{Codec, HelloParams, Resolution, StartParams, StopParams};
    use action_ipc::results::{State, Status};
    use action_ipc::wire::{Id, Notification, Request, Response};
    use action_ipc::{Call, Event, API_VERSION};
    use eframe::egui::{
        self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, TextureHandle,
        TextureOptions, Vec2,
    };

    const BG: Color32 = Color32::from_rgb(8, 9, 11);
    const FG: Color32 = Color32::from_rgb(242, 242, 244);
    const MUTED: Color32 = Color32::from_rgb(150, 154, 162);
    const RED: Color32 = Color32::from_rgb(235, 64, 64);
    const PILL: Color32 = Color32::from_rgba_premultiplied(8, 9, 11, 180);

    fn record_socket() -> PathBuf {
        std::env::var("TSPI_CAM_SOCK")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(action_ipc::RECORD_SOCK))
    }

    fn media_socket() -> PathBuf {
        std::env::var("TSPI_CAM_MEDIA_SOCK")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(action_ipc::MEDIA_SOCK))
    }

    #[derive(Default)]
    struct UiState {
        status: Option<Status>,
        error: Option<String>,
        busy: bool,
    }

    #[derive(Clone)]
    struct PreviewImage {
        frame_id: u64,
        image: Arc<egui::ColorImage>,
    }

    enum Command {
        Start,
        Stop,
    }

    pub fn run() -> eframe::Result {
        let state = Arc::new(Mutex::new(UiState::default()));
        let preview: Arc<Mutex<Option<PreviewImage>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel();

        {
            let state = Arc::clone(&state);
            thread::spawn(move || record_worker(state, rx, record_socket()));
        }
        {
            let preview = Arc::clone(&preview);
            thread::spawn(move || media_worker(preview, media_socket()));
        }

        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([800.0, 480.0])
                .with_decorations(false)
                .with_resizable(false)
                .with_position(egui::pos2(0.0, 0.0)),
            ..Default::default()
        };
        eframe::run_native(
            "tspi-cam-ui",
            options,
            Box::new(move |cc| {
                cc.egui_ctx.set_visuals(egui::Visuals::dark());
                Ok(Box::new(UiApp {
                    state,
                    preview,
                    tx,
                    texture: None,
                    last_frame_id: None,
                    last_repaint: Instant::now(),
                }))
            }),
        )
    }

    struct UiApp {
        state: Arc<Mutex<UiState>>,
        preview: Arc<Mutex<Option<PreviewImage>>>,
        tx: mpsc::Sender<Command>,
        texture: Option<TextureHandle>,
        last_frame_id: Option<u64>,
        last_repaint: Instant,
    }

    impl eframe::App for UiApp {
        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            let ctx = ui.ctx().clone();
            let screen = ui.max_rect();
            let painter = ui.painter().clone();

            painter.rect_filled(screen, CornerRadius::ZERO, BG);

            if let Some(preview) = self
                .preview
                .lock()
                .ok()
                .and_then(|slot| slot.as_ref().cloned())
            {
                if self.last_frame_id != Some(preview.frame_id) {
                    let options = TextureOptions::LINEAR;
                    match &mut self.texture {
                        Some(texture) => texture.set(Arc::clone(&preview.image), options),
                        None => {
                            self.texture = Some(ctx.load_texture(
                                "preview",
                                Arc::clone(&preview.image),
                                options,
                            ));
                        }
                    }
                    self.last_frame_id = Some(preview.frame_id);
                }
            }

            if let Some(texture) = &self.texture {
                let image_h = screen.width() * 448.0 / 800.0;
                let image_rect = Rect::from_min_size(
                    Pos2::new(
                        screen.left(),
                        screen.top() + (screen.height() - image_h) / 2.0,
                    ),
                    Vec2::new(screen.width(), image_h),
                );
                painter.image(
                    texture.id(),
                    image_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                painter.text(
                    screen.center(),
                    Align2::CENTER_CENTER,
                    "NO PREVIEW",
                    FontId::proportional(24.0),
                    MUTED,
                );
            }

            let (status, error, busy) = self
                .state
                .lock()
                .map(|state| (state.status.clone(), state.error.clone(), state.busy))
                .unwrap_or((None, Some("UI state poisoned".to_string()), true));

            let recording = status
                .as_ref()
                .map(|s| s.state == State::Recording)
                .unwrap_or(false);
            let stopping = status
                .as_ref()
                .map(|s| s.state == State::Stopping)
                .unwrap_or(false);

            // Top-left recording/status pill.
            let label = if let Some(error) = &error {
                error.clone()
            } else if stopping {
                "SAVING…".to_string()
            } else if recording {
                let s = status.as_ref().map(|s| s.elapsed_ms / 1000).unwrap_or(0);
                format!("REC {:02}:{:02}", s / 60, s % 60)
            } else if status.is_some() {
                "READY".to_string()
            } else {
                "SERVICE OFFLINE".to_string()
            };
            let pill = Rect::from_min_size(
                Pos2::new(screen.left() + 16.0, screen.top() + 28.0),
                Vec2::new(300.0, 40.0),
            );
            painter.rect_filled(pill, CornerRadius::same(20), PILL);
            painter.circle_filled(Pos2::new(pill.left() + 22.0, pill.center().y), 6.0, RED);
            painter.text(
                Pos2::new(pill.left() + 36.0, pill.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(18.0),
                FG,
            );
            if error.is_none() {
                painter.text(
                    Pos2::new(pill.right() - 16.0, pill.center().y),
                    Align2::RIGHT_CENTER,
                    "1080p30",
                    FontId::proportional(14.0),
                    MUTED,
                );
            }

            // Top-right storage pill.
            let disk = status
                .as_ref()
                .map(|s| format!("{:.1} GB", s.disk_free_mb as f64 / 1024.0))
                .unwrap_or_else(|| "—".to_string());
            let storage = Rect::from_min_size(
                Pos2::new(screen.right() - 188.0, screen.top() + 28.0),
                Vec2::new(172.0, 40.0),
            );
            painter.rect_filled(storage, CornerRadius::same(20), PILL);
            painter.circle_filled(
                Pos2::new(storage.left() + 20.0, storage.center().y),
                4.0,
                Color32::from_rgb(90, 200, 120),
            );
            painter.text(
                Pos2::new(storage.left() + 32.0, storage.center().y),
                Align2::LEFT_CENTER,
                disk,
                FontId::proportional(14.0),
                MUTED,
            );

            // Bottom-left mode/format.
            painter.text(
                Pos2::new(screen.left() + 24.0, screen.bottom() - 48.0),
                Align2::LEFT_CENTER,
                "VIDEO",
                FontId::proportional(13.0),
                MUTED,
            );
            painter.text(
                Pos2::new(screen.left() + 24.0, screen.bottom() - 28.0),
                Align2::LEFT_CENTER,
                "1920×1080 · 30 FPS",
                FontId::proportional(12.0),
                MUTED,
            );

            // Primary action: one 76 px target, 96 px hit area.
            let center = Pos2::new(screen.right() - 64.0, screen.bottom() - 64.0);
            let hit = Rect::from_center_size(center, Vec2::splat(96.0));
            let response = ui.interact(hit, ui.scope_id().with("record"), Sense::click());
            if response.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if response.clicked() && !busy {
                if let Ok(mut state) = self.state.lock() {
                    state.busy = true;
                }
                let _ = self.tx.send(if recording {
                    Command::Stop
                } else {
                    Command::Start
                });
            }
            let fill = if recording {
                RED
            } else {
                Color32::from_rgb(210, 48, 48)
            };
            painter.circle_filled(center, 38.0, fill);
            painter.circle_stroke(center, 38.0, Stroke::new(2.0, FG));
            if recording {
                painter.rect_filled(
                    Rect::from_center_size(center, Vec2::splat(24.0)),
                    CornerRadius::same(3),
                    FG,
                );
            } else {
                painter.circle_filled(center, 22.0, FG);
            }
            if busy {
                painter.circle_stroke(center, 46.0, Stroke::new(2.0, MUTED));
            }
            painter.text(
                Pos2::new(center.x, screen.bottom() - 12.0),
                Align2::CENTER_BOTTOM,
                if recording {
                    "TAP TO STOP"
                } else {
                    "TAP TO RECORD"
                },
                FontId::proportional(11.0),
                MUTED,
            );

            if self.last_repaint.elapsed() >= Duration::from_millis(100) {
                self.last_repaint = Instant::now();
            }
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn record_worker(state: Arc<Mutex<UiState>>, rx: mpsc::Receiver<Command>, socket: PathBuf) {
        loop {
            let stream = match UnixStream::connect(&socket) {
                Ok(stream) => stream,
                Err(e) => {
                    set_state(&state, None, Some(format!("service offline: {e}")), false);
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            let reader_stream = match stream.try_clone() {
                Ok(stream) => stream,
                Err(e) => {
                    set_state(&state, None, Some(format!("socket clone: {e}")), false);
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            let mut writer = stream;
            let mut reader = BufReader::new(reader_stream);

            let hello = Call::Hello(HelloParams {
                api_version: API_VERSION,
                client: "tspi-cam-ui/0.1".to_string(),
            });
            if rpc(&mut writer, &mut reader, hello).is_err() {
                thread::sleep(Duration::from_secs(1));
                continue;
            }

            loop {
                let command = rx.recv_timeout(Duration::from_millis(500));
                let call = match command {
                    Ok(Command::Start) => Call::RecordStart(StartParams {
                        encode: Resolution {
                            width: 1920,
                            height: 1080,
                        },
                        codec: Codec::H264,
                        bitrate_kbps: 10_000,
                        note: None,
                    }),
                    Ok(Command::Stop) => Call::RecordStop(StopParams {
                        reason: "operator".to_string(),
                    }),
                    Err(RecvTimeoutError::Timeout) => Call::RecordStatus,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                match rpc(&mut writer, &mut reader, call) {
                    Ok(value) => {
                        if let Ok(status) = serde_json::from_value::<Status>(value.clone()) {
                            set_state(&state, Some(status), None, false);
                        } else {
                            // start/stop results are not Status; refresh below.
                            set_state(&state, None, None, false);
                        }
                    }
                    Err(e) => {
                        set_state(&state, None, Some(e), false);
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn media_worker(preview: Arc<Mutex<Option<PreviewImage>>>, socket: PathBuf) {
        loop {
            let stream = match UnixStream::connect(&socket) {
                Ok(stream) => stream,
                Err(_) => {
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            let reader_stream = match stream.try_clone() {
                Ok(stream) => stream,
                Err(_) => {
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            let mut writer = stream;
            let mut reader = BufReader::new(reader_stream);
            let subscribe = Request::new(
                Id::Number(1),
                Call::MediaSubscribe(action_ipc::params::MediaSubscribeParams { max_fps: 10 }),
            );
            let line = match serde_json::to_string(&subscribe) {
                Ok(line) => line,
                Err(_) => return,
            };
            if writer
                .write_all(line.as_bytes())
                .and_then(|_| writer.write_all(b"\n"))
                .and_then(|_| writer.flush())
                .is_err()
            {
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            let mut ack = String::new();
            if reader.read_line(&mut ack).is_err() || ack.is_empty() {
                thread::sleep(Duration::from_secs(1));
                continue;
            }

            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).is_err() || header.is_empty() {
                    break;
                }
                let notification: Notification = match serde_json::from_str(header.trim_end()) {
                    Ok(notification) => notification,
                    Err(_) => break,
                };
                let Event::MediaFrame(frame) = notification.event else {
                    continue;
                };
                let mut payload = vec![0u8; frame.payload_len()];
                if reader.read_exact(&mut payload).is_err() {
                    break;
                }
                if let Some(image) = nv12_to_rgba(
                    &payload,
                    frame.width as usize,
                    frame.height as usize,
                    frame.stride as usize,
                ) {
                    if let Ok(mut slot) = preview.lock() {
                        *slot = Some(PreviewImage {
                            frame_id: frame.frame_id,
                            image: Arc::new(image),
                        });
                    }
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn set_state(
        state: &Mutex<UiState>,
        status: Option<Status>,
        error: Option<String>,
        busy: bool,
    ) {
        if let Ok(mut state) = state.lock() {
            if status.is_some() {
                state.status = status;
            }
            state.error = error;
            state.busy = busy;
        }
    }

    fn rpc(
        writer: &mut UnixStream,
        reader: &mut BufReader<UnixStream>,
        call: Call,
    ) -> Result<serde_json::Value, String> {
        let request = Request::new(Id::Number(1), call);
        let line = serde_json::to_string(&request).map_err(|e| e.to_string())?;
        writer
            .write_all(line.as_bytes())
            .and_then(|_| writer.write_all(b"\n"))
            .and_then(|_| writer.flush())
            .map_err(|e| e.to_string())?;
        let mut response = String::new();
        reader.read_line(&mut response).map_err(|e| e.to_string())?;
        if response.is_empty() {
            return Err("daemon closed the connection".to_string());
        }
        let response: Response =
            serde_json::from_str(response.trim_end()).map_err(|e| e.to_string())?;
        if let Some(error) = response.error {
            return Err(error.message);
        }
        Ok(response.result.unwrap_or(serde_json::Value::Null))
    }

    fn nv12_to_rgba(
        data: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Option<egui::ColorImage> {
        let luma = stride * height;
        if width == 0 || height == 0 || data.len() < luma + stride * (height / 2) {
            return None;
        }
        let mut pixels = Vec::with_capacity(width * height);
        for y in 0..height {
            let row = y * stride;
            let uv_row = luma + (y / 2) * stride;
            for x in 0..width {
                let yy = i32::from(data[row + x]);
                let uv = uv_row + (x / 2) * 2;
                let u = i32::from(data[uv]) - 128;
                let v = i32::from(data[uv + 1]) - 128;
                let r = (yy + ((359 * v) >> 8)).clamp(0, 255) as u8;
                let g = (yy - ((88 * u + 183 * v) >> 8)).clamp(0, 255) as u8;
                let b = (yy + ((454 * u) >> 8)).clamp(0, 255) as u8;
                pixels.push(Color32::from_rgb(r, g, b));
            }
        }
        Some(egui::ColorImage::new([width, height], pixels))
    }
}

#[cfg(unix)]
fn main() {
    if let Err(e) = imp::run() {
        eprintln!("tspi-cam-ui: {e}");
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("tspi-cam-ui requires a Unix display socket (run it on the board)");
}
