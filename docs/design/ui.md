# 显示、触摸与 UI

- 状态：v1（2026-11-22，已上板）
- 拥有者：本文 = 480×800 面板、Xorg 旋转、触摸矩阵、800×480 横屏 UI、`media.sock` 预览消费
- 硬件事实来自 Waveshare `3.5inch 480x800 LCD` 与板上实测；服务划分见 [architecture.md](architecture.md)

## 1. 硬件与显示

| 项 | 值 |
|---|---|
| 面板 | 3.5″ IPS，480×800，HDMI，USB 电容触摸（5 点） |
| 触摸设备 | `0eef:0005 WaveShare WS170120`，`hid-multitouch` |
| 默认方向 | 480×800 竖屏 |
| 产品方向 | **800×480 横屏**：`xrandr --output HDMI-1 --rotate left` |
| Xorg | `root`，`Xorg :0 -ac -nolisten tcp vt7`（`tspi-cam-xorg.service`） |

`display-setup`（`deploy/bin/display-setup`）在 Xorg 就绪后执行旋转，并写触摸矩阵：

```text
90°:  LIBINPUT_CALIBRATION_MATRIX = 0 -1 1  1 0 0
270°: LIBINPUT_CALIBRATION_MATRIX = 0  1 0 -1 0 1
```

当前样机用 90° 矩阵；如果触摸左右/上下镜像，换成 270°。矩阵同时放在
`/etc/udev/rules.d/99-waveshare-touch.rules`，重启后仍生效。

## 2. UI

- 进程：`tspi-cam-ui`，`User=tspi-cam`、`Group=video`、`DISPLAY=:0`；纯 IPC 客户端，
  不读 `/dev/video*`、不读 evdev。
- 框架：`eframe 0.37` + `egui_glow`（EGL/GLES 3.2，Mali-G52）；窗口 800×480、无边框、不可缩放。
- 布局（DJI liveview-first）：
  - 预览：800×448 NV12，1:1 画在 `y=16`；
  - 左上：红点 + `REC mm:ss` / `READY` / `SERVICE OFFLINE`；
  - 右上：外置卡剩余 GB；
  - 右下：76 px 录制键（录制中变红方块），命中区 96 px；
  - 左下：`VIDEO 1920×1080 · 30 FPS`。
- 预览消费：`media.subscribe {max_fps:10}` → 每帧一行 `media.frame` 头 +
  `payload_len` 字节 NV12；CPU 做 NV12→RGBA（800×448，10 fps），不做缩放。
- 重绘：新帧/触摸/状态变化时重绘；空闲时 `request_repaint_after(100ms)`。

## 3. 失败路径

| 场景 | UI 行为 |
|---|---|
| `actiond` 不在 | 显示 `SERVICE OFFLINE`；不退出、不阻塞 Xorg |
| `media.sock` 断开 | 保留最后一帧/`NO PREVIEW`，后台每秒重连 |
| 录制中 | 录制键变方块，状态显示 `REC mm:ss` |
| 停止中 | 显示 `SAVING…`，录制键显示 busy 环 |
| `record.start` 返回 `E_HW/E_STORAGE/E_CFG` | 状态胶囊显示错误文本，停留 `READY` |

## 4. 验收

- `xrandr` 为 `800x480 ... left`；
- 截图（`ffmpeg -f x11grab -video_size 800x480 -i :0`）能看到实时预览与状态胶囊；
- 点击录制键：`actionctl status` 从 `idle` → `recording` → `idle`；
- 触摸矩阵正确：点右下录制键能触发，点四角坐标不镜像；
- `actiond` 停止时 UI 显示 `SERVICE OFFLINE`，不崩溃。
