# 标定

- 状态：v1（2026-11-22，采数与 PC 求解已实现；真实棋盘 HIL 待跑）
- 拥有者：本文 = `actioncal` 采数格式、PC 求解器、`calibration.json` schema、验收阈值
- 设备锁交接见 [architecture.md](architecture.md) §3；时间语义见 [timebase.md](timebase.md)

## 1. 流程（手动，v1）

```bash
sudo systemctl stop actiond
sudo -u tspi-cam /opt/tspi-cam/current/bin/actioncal \
  --session /mnt/rec/records/calib --stills 25 --static-sec 60 --motion-sec 20
# 把 session 拷到 PC
python tools/calib/solve.py <session> -o calibration.json
sudo install -m 0644 calibration.json /var/lib/tspi-cam/calibration.json
sudo systemctl start actiond
```

`actioncal` 与 `actiond` 抢同一把 `/var/lib/tspi-cam/device.lock`；daemon 在跑时直接拒绝。
v1 不实现 `device.calibrate.enter/leave` 的 IPC 交接。

## 2. 采数格式

```text
calib/session-<unix>/
├── static_imu.csv      # 60 s 静止: t_mono_ns,gx,gy,gz,ax,ay,az
├── stills/000.nv12 …   # 25 个棋盘姿态，1920×1080 NV12
├── stills.csv          # frame_id,t_mono_ns
├── motion/000.nv12 …   # 20 s、10 fps 连续运动
├── motion.csv          # frame_id,t_mono_ns（文件名 = frame_id）
├── motion_imu.csv      # 208 Hz IMU
└── meta.json           # 几何、stride、棋盘参数、帧数
```

棋盘：**9×6 内角点、20 mm 方格、哑光硬板**（A4 可 1:1 打印；25 mm 需要 A3）。
可直接打印 `tools/calib/checkerboard_9x6_20mm_A4.png`（300 dpi，含 100 mm 比例尺）；相机
1920×1080、30 fps；IMU 208 Hz。
`stills` 用于内参，`motion` 用于 \(R_{ci}\) 与时间偏移；`static_imu` 用于零偏。

## 3. PC 求解（`tools/calib/solve.py`）

- 内参：`findChessboardCorners` + `cornerSubPix` + `calibrateCamera`（OpenCV）。
- 旋转：棋盘 PnP 得到相机角速度 \(\omega_c(t)\)；陀螺 \(\omega_i(t+\delta)\)；
  对 \(\delta\) 网格搜索，每个 \(\delta\) 用 Kabsch 解 \(R_{ci}\)，取残差最小：
  \[
  \min_{R_{ci},\delta}\sum_t\left\|\omega_c(t)-R_{ci}\omega_i(t+\delta)\right\|^2
  \]
- 平移固定为 0：手持防抖由旋转主导，厘米级杠杆臂可忽略。
- 零偏：`static_imu.csv` 的陀螺/加速度均值。

## 4. `calibration.json`

```json
{
  "camera": {"intrinsics": {"fx": 0, "fy": 0, "cx": 0, "cy": 0, "dist": [0,0,0,0,0]},
             "width": 1920, "height": 1080},
  "camera_imu": {"extrinsics": {"rotation": [[1,0,0],[0,1,0],[0,0,1]],
                                "translation": [0,0,0]},
                 "time_offset_s": 0.0},
  "imu": {"bias": {"gyro": [0,0,0], "accel": [0,0,0]},
          "mounting_rotation": [0,0,0,1]}
}
```

`time_offset_s = t_imu − t_cam`；对齐时 `t_cam' = t_cam + δ`。板端录制不改原始 CSV。

## 5. 验收

| 项 | 判据 |
|---|---|
| 内参重投影 | RMS < 0.5 px |
| 3 次 session 重复性 | `fx/fy` 离散 < 1% |
| 时间偏移 | 3 次 `δ` 离散 ≤ 5 ms |
| 旋转 | 角速度残差 < 5 °/s（目标 2° 姿态误差） |
| 零偏 | 静止陀螺残差 < 0.2 °/s |
| 端到端 | `calibration.json` 被 `actiond` 读取；Gyroflow 稳定化无肉眼可见的时偏/滚转残差 |

真实棋盘 3 次 session 未跑之前，本页整体标 `UNVERIFIED`。
