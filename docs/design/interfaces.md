# tspi-cam crate 边界与接口

- 状态：v2（2026-11-16，按 review 修订）· 拥有者：本文 = "crate 怎么分、trait 长什么样、谁依赖谁"
- 线上协议见 [ipc.md](ipc.md)，服务划分见 [architecture.md](architecture.md)。
- 修订要点：`FrameLease` 改为**拥有式**（不再借用 `FrameSource`）；补 Buffer Pool 与编码器输入归还
  契约；修正 NV12 常量；补分辨率缩放契约；crate 先不拆细；去掉全局 `cargo` target。

## 1. Workspace 划分（先一个 core，七个模块）

review 结论：**在第一份可运行实现之前不拆六个 crate**。边界靠目录 + 依赖门禁，不靠 crate 数量。

| crate | 类型 | 拥有 | 允许依赖 |
|---|---|---|---|
| `action-ipc` | lib | 线上契约：`Call`/`Event`、方法名、错误码、socket 常量、帧头、**serde 夹具测试** | serde, serde_json, semver |
| `action-contract` | lib | 器件事实：传感器模式、NV12/stride 公式、编码器上限、IMU 寄存器；**零依赖** | 无 |
| `action-config` | lib | 配置 schema、默认值、两层合并（`/etc` + `/var/lib`）、校验 | ipc, contract, serde, toml, thiserror |
| `action-core` | lib | 采集/编码/IMU/写盘/时钟/存储/缩放/预览，按模块划分：`capture/ encode/ imu/ record/ clock/ storage/ scale/ preview/` | ipc, contract, serde, serde_json, thiserror, libc, vqf |
| `actiond` | bin | 服务：状态机、IPC server、设备锁、事件推送 | core, ipc, config, contract, serde, serde_json, libc, log, env_logger |
| `tspi-cam-ui`（文档里的服务名 `uid`） | bin | UI：Xorg/egui、触摸、预览订阅 | ipc, serde_json, eframe |
| `actionctl` | bin | CLI：所有 `Call` 的薄客户端 | ipc, config, serde_json |
| `actioncal` | bin | 离线标定：抢锁、采数、写 `calibration.json` | core, contract, config, serde_json |
| `xtask` | bin | 门禁与打包 | 无（只读仓库） |
| `action-vqf` | lib (vendored) | 上游 `vqf-rs` 0.3.0 的 VQF 姿态滤波；文件保持与上游一致，clippy 全 allow | libm, micromath（仅 optional feature） |

注：`action-core` 的 `libc` 是 `capture/v4l2.rs`、`imu` 的 ioctl 与 `encode/mpp.rs` 的
`dlopen` 所需，`vqf` 是 `orientation.rs` 的姿态滤波；两者都是实现层依赖，不进 `action-contract`。
`action-core` **不**依赖 `action-config`：配置在 `actiond` 里合并后以参数传入，core 不读文件。
`action-config` 允许 `contract` 是为了按传感器模式/分辨率白名单校验配置；不复制常量。

`action-core` 内部模块边界（禁止互相反向依赖，`xtask arch` 检查 `use`）：

```text
clock ◄── capture ◄── scale ◄── encode
  ▲         ▲                      ▲
  └── imu   └────── record ◄───────┘
storage ◄── record
session.rs（装配层）：只有它能同时 use capture/encode/imu/record/scale
```

内部模块允许依赖（`cargo xtask arch` 解析本表；不要只改上面的图）：

| 模块 | 允许 `use crate::` |
|---|---|
| `types` | 无 |
| `clock` | types |
| `capture` | clock, types |
| `scale` | types |
| `encode` | capture, scale, types |
| `imu` | clock, types |
| `storage` | types |
| `record` | capture, encode, scale, storage, clock, types |
| `preview` | capture, types |
| `orientation` | types |
| `session` | 全部 |

**Host 可编译是硬要求**：所有 OS 相关代码（v4l2/MPP/spidev/DRM）放在
`#[cfg(target_os = "linux")]` 模块里；协议、状态机、`Index` 序列化、Buffer Pool 记账、
配置合并必须在 **host（WSL/x86_64）** 上 `cargo test` 可跑。板上只跑集成验证。

因此仓库**不设全局 `[build] target`**（那会把 `xtask`、host 单测、任何笔记本侧工具一起重定向）。
目标按调用选择：`cargo board` / `cargo board-check` / `cargo board-test`（`.cargo/config.toml` 里的
alias）或 `cargo xtask` 内部显式传 `--target`。host 测试与板端验证的分工写进 `gates.md`。

## 2. 契约层（`action-contract`，零依赖）

先定义所有跨模块共用的基础类型。**归属**：这些类型在 `action-core::types`；`action-contract`
只有常量，保持零依赖、无 serde。wire 侧用 `ipc` 的 `pts_ns: u64`，不跨层复用 `MonoTime`。

```rust
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct MonoTime(pub u64);                 // CLOCK_MONOTONIC 纳秒

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TsSource { Sof, Eof, Dequeue, Unknown } // MIPI 实测 Eof（H13，2026-11-16）；未知仍必须 Unknown

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Geometry { pub w: u32, pub h: u32 }

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PixelFormat { Nv12 }

/// 平面视图：`(offset, len)` 指向池映射；不含指针，长度用 stride/vstride 计算。
#[derive(Copy, Clone, Debug)]
pub struct FramePlanes { pub luma: (usize, usize), pub chroma: (usize, usize) }

pub const EMPTY_PLANES: FramePlanes = FramePlanes { luma: (0, 0), chroma: (0, 0) };

/// 全系统唯一时间基准。五个时间点与离线对齐的细节归 timebase.md；这里只钉接口。
pub trait Timebase: Send + Sync {
    fn now(&self) -> MonoTime;
    /// 驱动时间戳 -> 单调时钟；offset 启动时测一次中值，写入 index.json.clock_offset_ns。
    fn from_driver(&self, raw: i64, src: TsSource) -> MonoTime;
    /// 写入 index.json.timestamp_semantics；核实前返回 Unknown（不得猜成 Dequeue）。
    fn semantics(&self) -> TsSource;
}
```

```rust
/// IMU660RB = LSM6DSR 家族，WHO_AM_I(0x0F) 期望 0x6B（器件手册 + 板上实测 H3）
pub const IMU_WHO_AM_I_REG: u8 = 0x0F;
pub const IMU_WHO_AM_I: u8 = 0x6B;
/// 硬件 ODR 档位：LSM6DSR 无 200 Hz，最近档 208 Hz（H3/H6）
pub const IMU_ODR_HZ: u32 = 208;

/// OV5695 当前 BSP 只暴露一个模式（media-ctl 实测 H14）
pub const SENSOR_W: u32 = 2592;
pub const SENSOR_H: u32 = 1944;
pub const SENSOR_FPS: u32 = 30;

/// NV12 尺寸。两个步幅都要显式传：
///  - `stride`  =  V4L2 `plane_fmt[0].bytesperline`（水平，16 对齐）
///  - `vstride` = `plane_fmt[0].sizeimage` 反推的垂直步幅（= `sizeimage / (stride*3/2)`），
///                驱动不做行填充时等于 `h`；本板两种模式实测都等于 `h`。
pub const fn nv12_luma_len(stride: u32, vstride: u32) -> usize { stride as usize * vstride as usize }
pub const fn nv12_total(stride: u32, vstride: u32) -> usize { nv12_luma_len(stride, vstride) * 3 / 2 }

// 来源：`v4l2-ctl --get-fmt-video` 实测 —— 2592×1944: bytesperline=2592, sizeimage=7_558_272；
// 1920×1080: bytesperline=1920, sizeimage=3_110_400。两者都无行填充（vstride == h）。
const _: () = assert!(nv12_total(2592, 1944) == 7_558_272);
const _: () = assert!(nv12_total(1920, 1080) == 3_110_400);
const _: () = assert!(nv12_luma_len(2592, 1944) == 5_038_848);
// 驱动给 sizeimage 时，采集侧必须断言：sizeimage >= nv12_total(stride, vstride)。

/// MPP 编码器实测上限（H12/H15/H16）；策略分辨率另由配置决定
pub const ENC_FPS_CEIL_5MP: u32 = 30;      // 2592×1944 实测 30.045 fps
pub const ENC_FPS_CEIL_1080P: u32 = 36;
pub const ENC_FPS_CEIL_720P: u32 = 81;
```

> 上一版把 `2592×1944×1.5` 写成 `7_552_272`，少了 6000 字节；同时把 1080p 的
> `60×3_110_400 = 186_624_000` 误当成 5MP 的数据。两处均已按本板 `v4l2-ctl` 实测值修正，
> 并加了 1080p 的对照断言，防止再漂。

## 3. 采集：拥有式 `FrameLease` + Buffer Pool

review 的核心问题：`fn next_frame(&mut self) -> FrameLease<'_>` 表达的是**借用**
（借用期间不能再次 `next_frame`，也无法跨线程），而我们需要的是**跨线程传递的缓冲所有权**。
因此：

```rust
/// 池化的 V4L2 buffer。Pool 拥有 fd（内部 dup）与全部 mmap，且必须 Send + Sync。
pub struct BufferPool { /* Arc<PoolInner> */ }

impl BufferPool {
    /// fd 所有权归池（内部 dup）：`stop()` 不关 fd，池析构才关。
    pub fn new(fd: std::os::fd::BorrowedFd<'_>, count: u32) -> Result<Self, CaptureError>;
    /// 一步完成 DQBUF + 构造租约。pts/id 只在这里有来源，所以不提供两段式 API。
    pub fn dqbuf(&self, timeout: Duration) -> Result<Option<FrameLease>, CaptureError>;
    pub fn available(&self) -> usize;          // 原子读；精确值用 stats()
    pub fn stats(&self) -> PoolStats;          // dequeued, returned, return_errors, gap_frames
    /// 只做 VIDIOC_STREAMOFF：**不 munmap、不 REQBUFS(0)、不 close**。
    pub fn stop(&self) -> Result<(), CaptureError>;
}

pub struct FrameLease {
    pub id: u64,            // = v4l2_buffer.sequence（驱动帧序号，丢帧缺口由它算）
    pub pts: MonoTime,      // = timebase.from_driver(v4l2_buffer.timestamp, src)
    pub geom: Geometry,
    pub format: PixelFormat,
    pub stride: u32,        // 水平步幅，见 §3.3
    pub vstride: u32,       // 垂直步幅；本板两种模式都等于 h
    planes: FramePlanes,
    buf: BufferIndex,
    pool: Arc<PoolInner>,
}
impl FrameLease {
    /// 视图生命周期绑定 `&self`；不存在 `&'static` 版本（否则 lease drop 后仍可读，见 review E3）。
    pub fn planes(&self) -> [&[u8]; 2];   // [luma, chroma]
    /// dmabuf 导出（v2 优化）：v1 不实现，返回 `None`；有它时编码器可直接拿 fd。
    pub fn dmabuf(&self) -> Option<std::os::fd::BorrowedFd<'_>>;
}
impl Drop for FrameLease {
    /// 槽位 CAS: Leased -> Free，然后 QBUF 一次；失败计入 stats.return_errors，不 panic。
    fn drop(&mut self) { /* … */ }
}
unsafe impl Send for FrameLease {}   // 前提：PoolInner: Send + Sync，槽位状态 AtomicU8
// 同时断言 FrameLease: Send 且 !Sync（static_assertions），因为多线程共享同一 lease 没有意义且危险。

pub trait FrameSource: Send {
    fn start(&mut self, geom: Geometry, fps: u32) -> Result<SourceInfo, CaptureError>;
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<FrameLease>, CaptureError>;
    /// 只 STREAMOFF；已发出的 lease 仍然可读，munmap 只发生在池析构。
    fn stop(&mut self);
    fn info(&self) -> SourceInfo;
}
```

### 3.0 内存模型（v1 说清楚，不假装零拷贝）

- **板上节点是 multiplanar**：`V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE`、`v4l2_format` 208 B、`v4l2_buffer` 88 B + `v4l2_plane` 数组；`plane_fmt[0].sizeimage`/`bytesperline` 在本内核分别位于 `v4l2_format` 偏移 28/32（`tools/hil/h13_probe.py` 实测，勿照抄 mainline 头文件）。
- **v1 使用 V4L2 `mmap` 缓冲**（与已验证的 gst 路径一致），**不调用 `VIDIOC_EXPBUF`**。
  因此 `FrameLease` 只提供 CPU 视图；`dmabuf()` 返回 `None`。
- MPP 编码器接收的是"用户内存 + 步幅"（`mpp_frame_set_buffer` 包装），**不假设硬件直接读这块内存**；
  因此输入归还时机只按"该帧的 packet 已产出"判定（§4），与内存是否 dmabuf 无关。
- **v2 才引入零拷贝**：`VIDIOC_EXPBUF` → `mpp_buffer_import`，届时 `dmabuf()` 返回 `Some`，
  并新增一条验收：同一帧在 dmabuf 与 mmap 两种模式下编码输出必须逐字节一致。

### 3.1 安全前提与不变式（不写清楚就不能加 `unsafe`）

- **`PoolInner: Send + Sync` 是显式承诺**：`base: *mut u8` 等裸指针字段需要 `unsafe impl`，槽位状态用
  `AtomicU8`（`Free → Dequeued → Leased → Free`，CAS 迁移）。用 `Cell<usize>` 记账会丢 5–8% 的更新
  （review 实验 E2：20 万次并发，期望 1,000,000 次计数，实测 936k–949k），`available()` 与
  `qbuf_calls` 就永远对不上。
- **同一 buffer 不可能被租两次**：`FrameLease` 只在 `dqbuf` 内部构造（`lease()` 是私有、且不导出），
  所以"两次 Drop 两次 QBUF"在类型层面不可达。
- **`stop()` 不改内存生命周期**：只 STREAMOFF。`munmap` / `REQBUFS(0)` / `close` 只发生在
  `PoolInner::drop`。`stop()` 之后 `next_frame` 返回 `Err(CaptureError::Stopped)`（不是 `Ok(None)`）；
  此时已发出的 lease 仍可读，`Drop` 里的 QBUF 允许返回 `ENODEV/EBADF`，计入 `return_errors`。
- **容量不变式**：`count >= queue_depth + encoder_in_flight_max + 2`。本板 v1 用 **`count=24`**：
  10 分钟 soak 在 `count=8` 时出现 28 个驱动侧 `sequence` 缺口，`count=12` 仍有 1 个；
  把 IMU 写盘移出 `Recorder` 锁并改成独立 writer 后，`count=24` 的 10 分钟记录
  （`rec-20261122-145108-2eb1`）`gap_frames=0`。`queue_depth` 仍按 4（≈133 ms @30 fps）。
- **`dropped` 有两个来源，分开计数**：`gap_frames`（`sequence` 缺口，驱动侧丢）与
  `queue_dropped`（应用侧溢出）。`record.status`/`record.progress`/`index.json` 都按
  `{gap_frames,queue_dropped}` 分别上报，不允许合并成一个数；`record.event` 只报事件本身。

### 3.2 生命周期（概念图）

```text
capture: dqbuf -> lease --queue--> encode: submit(lease) --> packet(frame_id) -> Drop -> QBUF
```

`submit()` 返回**不代表**硬件读完；归还时机与配对规则见 §4（按 `frame_id`，不是 FIFO 位置）。

### 3.3 步幅（stride）的精确定义

```text
stride  = V4L2 plane_fmt[0].bytesperline           // 水平步幅；本板 2592x1944 实测 2592
vstride = plane_fmt[0].sizeimage / (stride*3/2)    // 垂直步幅；本板两种模式实测都等于 h
luma plane   = [0, stride*vstride)
chroma plane = [stride*vstride, stride*vstride + stride*(vstride/2))
total        = stride*vstride*3/2                  // 实测 sizeimage = 7_558_272
```

`vstride == h` 只是**本板实测**，不是契约：驱动给了填充就必须按 `vstride` 跳行。

- `w`、`stride`、`vstride` 是**三个不同的量**：`planes()` 返回的切片长度是 `stride*vstride`
  （chroma 为 `stride*(vstride/2)`），消费方必须用 `stride` 跳行、用 `vstride` 计算平面高度，
  不能用 `w`/`h` 代替。
- 编码器收到 `stride != w` 时必须显式设置水平步幅（`mpp_frame_set_hor_stride`）；
  RGA 路径同样按 stride 传。**任何"顺手重新打包成 w 紧凑排布"的实现都算违约**（多一次全帧拷贝）。
- 若驱动给出 `stride < w`，视为 `CaptureError::BadStride`，不允许继续。

## 4. 编码接口与输入归还

```rust
pub struct EncoderConfig {
    pub codec: Codec,          // H264 | H265
    pub geom: Geometry,        // 编码输出分辨率（白名单见 §5）
    pub stride: u32,           // 输入帧水平步幅，取自 SourceInfo::stride
    pub vstride: u32,          // 输入帧垂直步幅，取自 SourceInfo::vstride
    pub bitrate_kbps: u32,
    pub fps: u32,              // 码控必须知道输入帧率（CBR 的 fps_in/out）
    pub gop: u32,
    pub bframes: u8,           // 契约要求 0
}

pub struct EncodedPacket { pub frame_id: u64, pub pts: MonoTime, pub keyframe: bool, pub data: Vec<u8> }

pub trait VideoEncoder: Send {
    fn open(cfg: &EncoderConfig) -> Result<Self, EncodeError> where Self: Sized;
    /// 取得输入帧所有权；返回即意味着 lease 归编码器所有，调用方不得再用。
    fn submit(&mut self, frame: FrameLease) -> Result<(), EncodeError>;
    /// 阻塞至多 timeout；返回 packet 时，**该 packet 的 frame_id 对应输入已归还**（Drop lease）。
    /// 若某个 id 在流中缺席（编码器跳帧），同样归还它并计 `stats.skipped`，不静默滞留。
    fn poll(&mut self, timeout: Duration) -> Result<Option<EncodedPacket>, EncodeError>;
    fn submit_eos(&mut self) -> Result<(), EncodeError>;
    /// 发 EOS 后按 deadline 把剩余输入逐个 drain 成 packet 并归还；**只有 drain 到最后仍有
    /// 未归还的输入**才算 `LifecycleMismatch`。不允许"发完 EOS 立刻全部归还"。
    fn flush(&mut self, deadline: Duration) -> Result<(), EncodeError>;
    fn stats(&self) -> EncoderStats;   // submits, packets, skipped, in_flight, lifecycle_errors
}
```

- `stride`/`vstride` 描述**输入**帧，不能从 `geom` 推导：本板 1080p 的驱动行宽是 1920，
  但 MPP 要求它们与 width/height **在同一个 cfg 里**下发，否则 `MPP_ENC_SET_CFG` 返回
  `MPP_ERR_VALUE` 而编码器静默停在 1280x720（`feat/encode-blocked` 的全部原因）。
- `fps` 同理不可省：CBR 需要 `rc:fps_in_num/denorm`，`gop` 也按帧数表达。
- 编码器**只能**通过 `FrameLease` 取得输入；不接受 `&[u8]`，避免绕过池的裸指针。
- `submit` 后调用方不得访问该帧；想读就用 `stats()` 或自己复制后再提交（不推荐）。
- **归还按 `frame_id` 匹配**，不按 FIFO 位置：`bframes=0` 时两者等价，但按 id 才允许编码器在
  码控丢帧时"跳过某个 id"而不把后面的输入永久卡在队列里（跳过的计入 `stats.skipped`）。
- 只有 `flush(deadline)` drain 完 EOS 仍有残留输入，才算 `LifecycleMismatch`，计入
  `stats.lifecycle_errors` 并返回 `E_ENC_LIFECYCLE`；此时的录制结果是 `complete=false`，
  不是"静默丢一帧"。
- `flush` 返回 `()`，所以它 drain 出的 packet **不能丢**：实现必须把它们排队，由后续
  `poll` 按序吐出。`flush` 之后调用方要一直 `poll` 到 `None` 才算收完。

## 5. 分辨率契约（sensor / encode / preview 三个几何）

review 指出的缺口：5MP 传感器输入与 1080p 输出之间没有写明谁缩放、什么时候丢帧。

| 名称 | 取值 | 谁决定 | 说明 |
|---|---|---|---|
| `sensor.geom` | 2592×1944 @30 | 驱动（唯一模式，H14） | 传感器模式固定；**不尝试改传感器模式换帧率** |
| `capture.geom` | 与 `encode.geom` 相同（v1） | `S_FMT` | v1 直接让 rkisp mainpath 输出目标尺寸；ISP 内部是裁剪还是缩放尚未定论 |
| `encode.geom` | 白名单 `{2592×1944, 1920×1080, 1280×720, 960×540, 480×800}` | 配置 | 默认 1920×1080；v1 只校验白名单，`fps ≤ ceiling` 留到 v2 |
| `preview.geom` | 800×448 NV12（selfpath，1:1 上屏） | UI / `preview` 模块 | 从 `/dev/video1` 直出，**不参与录制**；UI 在 800×480 横屏上 letterbox |

> **v1 实现（2026-11-22，已上板）**：采集节点直接 `S_FMT` 到 `encode.geom`，记录链路不经过
> RGA；`scale` 模块留空。1080p 活跃 PTS 实测 **30.045 fps**（wall-clock 含启停 28.9），
> 5MP 实测 **22.3 fps**（本仓 MPP 路径每帧一次 memcpy）。文档旧值 30.045 fps 是 GStreamer
> 加 `queue` 的结果；本仓逐帧路径在 1080p 已达到同一活跃帧率，5MP 未达到。
> 因此 v1 的默认值是 1920×1080；RGA 缩放是 v2 目标，不是当前验收条件。

- `encode.geom == sensor.geom`：零缩放，MPP 直通；本仓 5MP 路径受每帧 memcpy 限制，实测 22.3 fps。
- 否则 v1 由 ISP `S_FMT` 直接产出目标尺寸；**RGA 缩放尚未接入**。v2 才插入 RGA：
  capture lease → RGA blit → RGA 输出 buffer（第二个池）→ 编码器。
- **RGA 吞吐尚未实测**（`UNVERIFIED`）。v2 的验收条件是绝对量：1080p 缩放 + 编码持续
  `fps_actual ≥ 25` 且 `gap_frames == 0`。达不到就保持 v1 的 ISP 直出路径。
- 预览：独立打开 rkisp selfpath `/dev/video1`，`S_FMT(800×448, NV12)`，默认 10 fps；
  **不经过 RGA、不做 CPU 缩放**。与 mainpath 1080p30 并发实测通过；UI 在 800×480 横屏上
  以 1:1 画在 `y=16`。
- 配置校验（`action-config`）：v1 由 `actiond` 按 `action-contract::sensor::is_supported_resolution`
  拒绝白名单外的 `encode.geom`；`fps ≤ ceiling` 的完整校验与 `E_CFG` 在 v2 补齐。

## 6. IMU 接口

```rust
pub struct ImuSample {
    pub t: MonoTime,        // t_spi_read；M2 可换 t_drdy
    pub gyro: [f32; 3],     // rad/s
    pub accel: [f32; 3],    // m/s²
    pub raw: [i16; 6],      // 原始 LSB（保留以便离线重算）
}

pub trait ImuSource: Send {
    fn open(&mut self, spi: &str, odr_hz: u32) -> Result<ImuInfo, ImuError>;
    fn read(&mut self) -> Result<ImuSample, ImuError>;
    fn last_timing(&self) -> (MonoTime, MonoTime);
}
```

硬约束：**单字节读**（H6：本板多字节自增读返回冻结/错位数据，`docs/research/imu-spi-notes.md`）；
ODR 默认 208（配置项）；换算系数在 `action-contract`；节点权限靠 udev（`deploy.md` §4），不靠 sudo。

## 7. 写盘接口

```rust
pub struct RecordConfig {
    pub dir: PathBuf,          // /mnt/rec/records
    pub codec: Codec,
    pub geom: Geometry,
    pub bitrate_kbps: u32,
    pub fps: u32,
    pub gop: u32,
    pub headroom_mb: u64,
    /// If set, refuse to record unless this path is a mount point.
    pub require_mount: Option<PathBuf>,
}

pub struct Recorder { /* 两个独立线程：video / imu */ }

impl Recorder {
    pub fn begin(cfg: RecordConfig) -> Result<(Self, RecId), RecordError>;
    pub fn video(&mut self, pkt: &EncodedPacket) -> Result<(), RecordError>;
    pub fn imu(&mut self, s: &ImuSample) -> Result<(), RecordError>;
    pub fn finish(self) -> Result<Index, RecordError>;  // Drain→fsync→index.json.tmp→rename→fsync(dir)
    pub fn abort(self) -> Index;                        // 尽力落盘，complete=false
}
```

## 8. 门禁（`cargo xtask`，单一构建入口）

| 子命令 | 检查 | 负向验证（必须看到红） |
|---|---|---|
| `xtask arch` | 解析 [interfaces.md](interfaces.md) §1 的 crate 依赖表与内部模块方向（不依赖工作区可编译） | 给 `action-config` 加 `actiond` 依赖 → 红 |
| `xtask ipc` | [ipc.md](ipc.md) §8 全部条目；文档 JSON 块 = 测试夹具 | 改文档示例不改测试 → 红；删 `deny_unknown_fields` → 红（**未实现，当前必红**） |
| `xtask test` | host（WSL/x86_64）`cargo test`：状态机、协议往返、Buffer Pool 记账、Index 序列化 | 让 `return_buffer` 少调一次 → 红 |
| `xtask docs` | 生成 `docs/FEATURE_MAP.md` 并 `--check`；设计页链接与索引有效 | 新增 `src/*.rs` 不重生成 map → 红 |
| `xtask lint` | `TODO(owner, trigger):`、历史注释、新增注释白名单 | 加 `// TODO: later` → 红 |
| `xtask hil` | Tier B 改动必须有 `HIL: PASS` + 证据；Draft/`hil-pending` 才允许 `NOT_RUN` | 改 `capture/v4l2.rs` 且 `HIL: NOT_RUN` → 红 |
| `xtask smoke` | 板上：`record.status` → `record.start` 5 s → `record.stop`；核对帧数、`index.json`、退出码 | 把 `record.sock` 指到不存在路径 → `E_IPC` 而非超时（**未实现，当前必红**） |
| `xtask size` | 产物大小上限 | —（**未实现，当前必红**） |

门禁的 owner 页是 [gates.md](gates.md)；本表只保留接口层面的摘要。

## 9. Buffer Pool 的验收测试（host 可跑，mock 驱动）

所有断言都针对**精确计数**，不是"没崩就算过"：

1. **容量与余量**：`count=8, queue_depth=4`；连续 `dqbuf` 8 次全部成功，第 9 次返回 `Ok(None)`（超时）；
   归还 1 个后恢复。另有一条不变式测试：`assert!(count >= queue_depth + max_in_flight + 2)`。
2. **Drop 即归还且只还一次**：N=10_000 次 lease/drop 后 `stats.returned == 10_000`、
   `stats.return_errors == 0`、`qbuf_calls == 10_000`（mock 计数）。用 `Cell` 记账的实现会在此红
   （review E2：并发下丢 5–8%）。
3. **跨线程**：`assert_send::<FrameLease>()` + `assert_not_impl_any!(FrameLease: Sync)`
   （**只断言 Send 没用**：`unsafe impl` 会让它恒过，review E1）；生产者/消费者 10k 次往返，
   `qbuf_calls == 10_000 && available() == count`。
4. **`stop()` 不动内存**：持有 1 个 lease 时 `stop()` → `munmap_calls == 0` 且 `planes()` 仍可读；
   drop lease 后 `returned == 1`；最后 drop 池 → `munmap_calls == 1`。`stop()` 后 `next_frame`
   必须返回 `Err(CaptureError::Stopped)`，不是 `Ok(None)`。
5. **fd 归属**：`BufferPool::new` 之后关掉调用方 fd，池仍能 QBUF（内部 dup 生效）；池析构后
   `close` 恰好一次。
6. **驱动丢帧计数**：mock 的 `sequence` 跳号（41, 45, ...）→ `stats.gap_frames == 3`；
   `record.status`/`record.progress`/`index.json` 的对象里两来源分别上报；`record.event`
   只断言 `class/code`（事件不带计数）。
7. **编码器配对**：mock 提交 N 帧、吐 N 个 packet，`in_flight == 0`；跳过一个 id 时
   `skipped == 1 && in_flight == 0`（不报错）；只有 `flush(deadline)` drain 完仍有残留才
   `lifecycle_errors == 1` 且返回 `E_ENC_LIFECYCLE`。
8. **归还不得早于 packet**：mock 记录每次 QBUF 的 `frame_id` 顺序，断言 `qbuf(i)` 发生在
   `poll()` 产出 `frame_id == i` 之后（不允许 submit 即刻归还）。
9. **flush 顺序**：`submit_eos` 之后 `flush(deadline)` 会逐个产出剩余 packet 并归还，
   期间 `in_flight` 单调下降；deadline 到期仍有残留才报错。
