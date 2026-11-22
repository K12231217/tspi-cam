# 采集与编码

- 状态：v1（2026-11-22，已上板）· 拥有者：本文 = V4L2 mainpath/selfpath、MPP 输入输出、录制帧率
- 接口/步幅定义见 [interfaces.md](interfaces.md) §3–§5；3A 见 [ui.md](ui.md)

## 1. 两个 V4L2 节点

| 节点 | 用途 | 几何 |
|---|---|---|
| `/dev/video0` | `rkisp_mainpath`，录制 | `S_FMT` 到 `encode.geom`，默认 1920×1080 NV12 |
| `/dev/video1` | `rkisp_selfpath`，预览 | `S_FMT(800×448, NV12)`，10 fps |

两者可并发：实测 mainpath 1080p30 + selfpath 800×448 同时 30 fps，mainpath 30.05 fps。
`/dev/video1` 不经过 RGA、不做 CPU 缩放；预览复制 800×448 NV12 到最新帧槽。

## 2. 3A

OV5695 是 RAW Bayer 传感器，必须由 `rkaiq_3A_server` 做 AE/AWB/CCM。板上必须是
**RK3566 版** `camera_engine_rkaiq_rk3566.deb`（2.0x60.1，`rkisp v21(rk356x)`）；RK3588 版
`3.0x8.5` 会 core dump，画面发绿。`rkaiq_3A.service` 必须 active。

## 3. MPP 编码

- 库：`librockchip_mpp.so.1`，`dlopen` 加载；`MppApi` 表偏移 40/48/112。
- `MPP_ENC_SET_CFG` 必须同时带 `prep:width/height/hor_stride/ver_stride`，否则返回
  `MPP_ERR_VALUE` 并静默停在 1280×720。
- 输入：v1 每帧一次 `mpp_buffer_get` + `copy_nonoverlapping`（mmap NV12 → MPP 用户内存）。
  1080p 活跃 30.045 fps；5MP 22.3 fps（5MP 未达 30，v2 零拷贝目标）。
- 输出：Annex-B packet；`frame_id` 用 MPP 回吐的 token 配对，`frame_id`/`pts` 写入 `frames.csv`。
- 写盘：video packet 通过 **64 帧有界 channel** 交给独立 writer 线程，慢卡不反压采集/编码；
  队列满记 `queue_dropped`（不覆盖 `gap_frames`）。`frames.csv` 与 `video.h264` 由同一 writer
  写，`finish` 发送 Stop、join、flush/fsync 后再 remux。
- IMU：样本通过 **4096 样本有界 channel** 交给第二个 writer 线程，`imu.csv` 的慢写不再持有
  `Recorder` 锁阻塞采集；队列满记 `imu_dropped`。`finish` 先 drain 两个 writer 再写 index。
  这条是 2026-11-22 10 分钟 soak 的根因修复：IMU 在锁内 `BufWriter` flush 会阻塞采集线程，
  24 个 V4L2 buffer 也挡不住 driver `sequence` 缺口（`count=12/24` 均偶发）；独立 writer 后
  `gap_frames=0`（`rec-20261122-145108-2eb1`）。
- 停止：`submit_eos` → `flush(5s)` → drain packet → writer drain → `ffmpeg -c copy` remux `video.mkv`。

## 4. 性能判据

- 活跃 PTS `(N-1)/(t_last-t_first) ≥ 29.5` fps，10 分钟；
- `gap_frames=0`、`queue_dropped=0`；
- 索引 wall-clock `fps_actual` 含启动/停止开销，单独报告，不与活跃帧率混淆；
- 预览 10 fps 不得反压采集；`media.sock` 满队列丢最旧帧。

## 5. 失败路径

| 场景 | 行为 |
|---|---|
| `/dev/video1` 打开失败 | 预览线程每秒重试；录制不受影响 |
| `/dev/video0` 打开失败 | `record.start` → `E_HW` |
| MPP `SET_CFG` 失败 | `record.start` → `E_HW`，不静默降分辨率 |
| 编码器 flush 超时 | 记录 `complete=false` + `E_ENC_LIFECYCLE` |
| 3A 不在 | 录制可跑但画面发绿；HIL 画质项 FAIL |
