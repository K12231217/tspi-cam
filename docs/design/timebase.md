# 时间基准

- 状态：v1（2026-11-22，已上板）· 拥有者：本文 = 五个时间点、驱动时间戳语义、相机-IMU 时间偏移
- 接口见 [interfaces.md](interfaces.md) §2；录制字段见 [record-format.md](record-format.md)

## 1. 唯一时钟

全系统使用 **Linux `CLOCK_MONOTONIC` 纳秒**（`MonoTime`）。`SystemTimebase::system_now()`
直接调用 `clock_gettime(CLOCK_MONOTONIC)`；**不能**用进程相对的 `Instant` 纪元——否则
`frames.csv` 从“相机 uptime”开始、`imu.csv` 从“进程 uptime”开始，二者相差数百秒。

## 2. 五个时间点

| 时间点 | 定义 | 记录位置 |
|---|---|---|
| `t_capture` | 帧曝光/读出时刻；本板 rkisp 驱动时间戳是 **EOF** | `frames.csv.t_mono_ns` |
| `t_read` | 用户态 DQBUF/读完时刻 | 诊断；不用于对齐 |
| `t_drdy` | IMU 数据就绪（未接 INT，v1 不用） | M2 |
| `t_spi_read` | 12 次单字节 SPI 读完之后 | `imu.csv.t_mono_ns` |
| `t_write` | 写盘时刻 | 诊断 |

## 3. rkisp 事实（H13）

- `v4l2_buffer.flags = 0x00002001`：`V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC` + `TSTAMP_SRC_EOF`。
- 时钟域与 `CLOCK_MONOTONIC` 同域：`clock_offset_ns = 0`。
- 语义是 **EOF**：`index.json.timestamp_semantics="eof"`。若需要曝光起点，离线按
  `t_capture ≈ t_eof − 1/fps` 修正；板端不猜。

## 4. IMU

- 硬件 ODR = **208 Hz**（LSM6DSR 无 200 Hz 档）；`imu.rate_hz` 也是 208。
- 单字节读：12 次 2 字节 SPI 传输；`t_spi_read` 晚于实际采样，
  约 `12 × 16 / SPI_CLK`（1 MHz ≈ 192 µs）。
- v1 不接 DRDY；样本时间不确定度约 1/208 ≈ 4.8 ms。若要 <1 ms 对齐，必须接 INT/DRDY。

## 5. 相机-IMU 时间偏移

`δ = t_imu − t_cam` 由标定求解（见 [calibration.md](calibration.md)），写入
`calibration.json.camera_imu.time_offset_s`；板端不改 `frames.csv`/`imu.csv` 原始值。

## 6. 验收

- `frames.csv` 首行、`imu.csv` 首行、`index.json.started_mono_ns` 在同一 `CLOCK_MONOTONIC` 域，
  差值在数百毫秒内（启动顺序），不是数百秒；
- 两列时间严格递增；
- 标定后 `δ` 3 次离散 ≤5 ms，角速度残差 <5 °/s。
