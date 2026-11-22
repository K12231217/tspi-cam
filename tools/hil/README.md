# tspi-cam HIL 验收

目标：在泰山派 1M（RK3566 / Ubuntu 20.04 / 外置 ext4 SD / 480×800 USB 触摸）上证明
“录制 + 预览 + UI + 存储 + 标定”可交付。所有命令在板上执行，除标定求解在 PC。

## 0. 前置

```bash
systemctl is-active rkaiq_3A.service          # 必须 active，否则画面发绿
systemctl is-active actiond.service tspi-cam-ui.service tspi-cam-xorg.service
mountpoint -q /mnt/rec                         # 外置卡已挂载
ls -l /dev/spidev3.0                           # 应为 root:video 0660
```

3A 必须是 RK3566 版：`dpkg -l camera-engine-rkaiq` 显示 `2.0x60.1 ... rkisp v21(rk356x)`。
板上的 `3.0x8.5 ... rk3588` 会 core dump。

## 1. 静态门禁（PC）

```bash
bash tools/check.sh
cargo xtask test
cargo check --workspace --target aarch64-unknown-linux-gnu
bash deploy/build.sh
```

## 2. 10 分钟录制 soak

```bash
tools/hil/soak.sh 600
```

判据（`check_record.py` 自动检查）：

- `index.json.complete == true`
- 活跃 PTS `(N-1)/(t_last-t_first) >= 29.5` fps
- IMU 活跃速率 `>= 205 Hz`（目标 208）
- `gap_frames == 0`、`queue_dropped == 0`、`errors == []`
- CSV 行数 == `frames` / `imu_samples`
- `ffprobe video.mkv` 的 codec/width/height 与 `index.json` 一致

当前二进制固定 `V4L2_BUFFER_COUNT=24` 与 writer 队列 64 帧；`gap_frames` 仍非 0 时先查
`dmesg | grep MIPI`，再查 `journalctl -u actiond | grep 'sequence gap'`。

## 3. 预览

```bash
python3 - <<'PY'
import socket,json,time
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect("/run/tspi-cam/media.sock")
s.sendall(b'{"jsonrpc":"2.0","id":1,"method":"media.subscribe","params":{"max_fps":10}}\n')
f=s.makefile("rb"); print(f.readline().decode().strip())
for _ in range(20):
    h=json.loads(f.readline()); p=h["params"]
    data=f.read(p["payload_len"])
    assert len(data)==p["payload_len"]
print("20 frames OK", p["width"], p["height"], p["stride"])
PY
```

判据：ack `800×448 nv12`；每帧 `payload_len == 537600`；20 帧耗时约 2 s（10 fps）。
UI 由 `tspi-cam-ui.service` 启动；`xrandr` 应为 `800x480 ... left`。

## 4. UI/触摸

1. 看屏幕：预览在 `y=16`、状态在左上、录制键在右下；无 `NO PREVIEW`。
2. 点录制键：`actionctl status` 变 `recording`；再点变 `idle`，出现 `video.mkv`。
3. 旋转方向：用 `deploy/bin/display-setup` 的矩阵；若触摸左右/上下反了，把
   `libinput Calibration Matrix` 从 `0 -1 1 1 0 0` 换成 `0 1 0 -1 0 1`。
4. 断 actiond：`sudo systemctl stop actiond`，UI 应显示 `SERVICE OFFLINE`，不崩溃。

## 5. 存储

```bash
# 卡不在：拒绝录制，不回退
sudo systemctl stop mnt-rec.mount
actionctl start        # 期望 E_STORAGE (1003)
sudo systemctl start mnt-rec.mount tspi-cam-storage.service

# 录制中拔卡：停录且返回 E_STORAGE；重新插卡后需 restart actiond
sudo systemctl restart actiond
```

掉电：用 KA3005P 在随机 10–120 s 切断输出，20 次起步。每次上电后：

```bash
sudo dumpe2fs -h /dev/mmcblk1p1 | grep -E "state|errors"
sudo e2fsck -fn /dev/mmcblk1p1
```

判据：文件系统可挂载、`e2fsck -fn` 无错误；每个录制目录要么 `complete=true`，要么
可识别为 `complete=false`。

## 6. 标定

先按 100% 比例在 A4 上打印 `tools/calib/checkerboard_9x6_20mm_A4.png`（9×6 内角点、20 mm
方格，含 100 mm 比例尺）。

```bash
sudo systemctl stop actiond
sudo -u tspi-cam /opt/tspi-cam/current/bin/actioncal \
  --session /mnt/rec/records/calib --stills 25 --static-sec 60 --motion-sec 20
# 把 session 目录拷到 PC，安装 opencv-python-headless numpy 后：
python tools/calib/solve.py <session> -o calibration.json
sudo install -m 0644 calibration.json /var/lib/tspi-cam/calibration.json
sudo systemctl start actiond
```

判据：内参重投影 RMS <0.5 px；3 次 session 的 `fx/fy` 离散 <1%；`time_offset_s` 离散 ≤5 ms；
`R_ci` 角速度残差 <5 °/s。真实棋盘未经过 HIL 前，这一项标 `UNVERIFIED`。

## 7. 离线交接

```bash
# PC
ffprobe video.mkv
# 用 Gyroflow 导入 video.mkv + imu.csv（或项目转换脚本），确认能完成一次稳定化
```

## 8. 降级路径

| 场景 | 期望 |
|---|---|
| `actiond` 不在 | UI 显示 `SERVICE OFFLINE`；`actionctl` 返回连接错误，不挂死 |
| IMU 节点缺失 | `record.start` → `E_HW`，不是崩溃 |
| 相机节点缺失 | `record.start` → `E_HW` |
| 外置卡不在 | `record.start` → `E_STORAGE` (1003) |
| 录制中磁盘满 | 正常停录，`index.json.complete=true` + `E_STORAGE` |
| `rkaiq_3A` 不在 | 画面发绿但录制仍可跑；HIL 记录为 `FAIL`（画质项） |

## 9. 服务收尾（SIGTERM）

```bash
actionctl start
sleep 3
sudo systemctl stop actiond   # 应触发 Session::stop + index.json
sudo systemctl start actiond
```

判据：最近一个录制目录 `index.json.complete == true`，不是“无 index 的目录”。
`TimeoutStopSec=30` 覆盖 1080p Finalize + remux。

## 10. MIPI 失锁

如果 `record.start` 后 `frames=0` 且 `dmesg` 出现 `rkisp-vir0: MIPI error: packet: ...`，
先 `sudo reboot`；重启后 `v4l2-ctl --stream-count=3` 必须出帧。仍报错则重新插紧 30-pin
CSI 排线/检查供电。这个恢复动作是 HIL 的一部分，不把 0 帧记录当软件成功。

## 11. 2026-11-22 实测记录

- 10 分钟 1080p30 soak：`rec-20261122-145108-2eb1`，`frames=18027`、`imu_samples=124823`、
  `gap_frames=0`、`queue_dropped=0`、`errors=[]`、活跃 30.045 fps、IMU 208.00 Hz，
  `check_record.py` 全 PASS。
- SIGTERM：录制 5 s 后 `systemctl stop actiond`，1.21 s 内退出，最新 `index.json`
  `complete=true`（150 帧 / 1059 IMU），重启后 `actiond` active。
- 无卡：`umount /mnt/rec` 后 `actionctl start` 返回 `E_STORAGE`（1003，`rc=1`），
  不创建记录；`systemctl start mnt-rec.mount` 后恢复。
- UI：`tspi-cam-xorg` + `tspi-cam-ui` active，截图 `build/final_ui.png` 显示
  READY / 1080p30 / 51.8 GB / TAP TO RECORD。
- 预览：录制中截图 `build/final_preview2.png`，画面为 800×448 NV12 实时帧；
  UI 必须装 `build/bin/tspi-cam-ui` 的最新产物，旧的 UI 二进制会显示 NO PREVIEW。
