# 部署、安装与回滚

- 状态：v1（2026-11-16）· 拥有者：本文 = 安装布局、systemd 单元与切换、udev、组、回滚检查表
- 服务划分与"谁拥有什么"见 [architecture.md](architecture.md)；socket 权限表见 [ipc.md](ipc.md) §7。

## 0. 构建环境（2026-11-16 决策）

板端是 **Ubuntu 20.04 / glibc 2.31**，且 MPP 只能通过 `dlopen` 使用——这要求目标二进制
**动态链接 glibc，且符号版本 ≤2.31**。因此发布构建固定在 Ubuntu 20.04 容器里做，不依赖开发机：

```bash
deploy/container/build.sh                 # 构建 workspace
deploy/container/build.sh --example capture_probe
```

- 镜像：`deploy/container/Dockerfile`（ubuntu:20.04 + rustup + `gcc-aarch64-linux-gnu`）。
- 为什么不用 musl 静态：静态 musl 不支持 `dlopen`，`librockchip_mpp` 无法加载。
- 为什么不在开发机直接交叉编译：WSL/24.04 的 glibc 2.39 生成的二进制在板上缺
  `GLIBC_2.32/2.33/2.34` 符号；用旧 sysroot 手改链接脚本的路线已验证失败（见
  `docs/research/mpp-encoder-notes.md`）。
- 开发期权限：板上 `k` 已有 NOPASSWD sudo，`spidev3.0`（`0600 root:root`）等设备直接用
  `sudo` 访问；`spidev-bind.service`/udev 规则留到发布单元再装，不作为当前 HIL 的前置条件。

## 1. 安装布局

```text
/opt/tspi-cam/releases/<version>/
├── bin/{actiond,actionctl,tspi-cam-ui,actioncal,display-setup}
/opt/tspi-cam/current -> releases/<version>

/etc/systemd/system/actiond.service
/etc/systemd/system/tspi-cam-ui.service
/etc/systemd/system/tspi-cam-xorg.service
/etc/systemd/system/mnt-rec.mount
/etc/systemd/system/tspi-cam-storage.service
/etc/systemd/system/spidev-bind.service # 镜像提供（H5：重启后 spidev 节点需要重绑）
/etc/sysusers.d/tspi-cam.conf
/etc/tmpfiles.d/tspi-cam.conf
/etc/udev/rules.d/70-tspi-cam.rules
/etc/udev/rules.d/99-waveshare-touch.rules
/etc/tspi-cam/actiond.toml              # 基础配置；安装时存在就不覆盖
```

- v1 不用 `actiond.socket`：`actiond` 自己 `bind()` `/run/tspi-cam/record.sock` 和 `media.sock`，
  `RuntimeDirectory=tspi-cam` + `Group=video` 保证 `tspi-cam:video 0660`。systemd socket
  activation 是后续可选路径（daemon 保留 `--socket/--media-socket` 手动回退）。
- 配置/数据从不进 release：`/etc/tspi-cam`、`/var/lib/tspi-cam`、`/mnt/rec/records`。
- 录制卡是 **外置 SD `mmcblk1p1`**，ext4 label `tspi-rec`，`mnt-rec.mount` 挂 `/mnt/rec`；
  `tspi-cam-storage.service` 在挂载后创建 `/mnt/rec/records`（`tspi-cam:video 0775`）。
- OV5695 3A 依赖 **RK3566 版 `camera_engine_rkaiq_rk3566.deb`**（2.0x60.1，`rkisp v21(rk356x)`）；
  `rkaiq_3A.service` 必须 enabled+active，`actiond`/UI 都 `After=` 它。板上自带的 RK3588
  `3.0x8.5` 包会 core dump，不能用。

## 2. 账号、组与目录

```ini
# /etc/sysusers.d/tspi-cam.conf
u tspi-cam - "tspi-cam service" /var/lib/tspi-cam
m tspi-cam video
```

```ini
# /etc/tmpfiles.d/tspi-cam.conf
d /run/tspi-cam 0755 tspi-cam video -
d /var/lib/tspi-cam 0755 tspi-cam video -
```

安装器另外执行（**需要重新登录才生效**）：

```bash
usermod -aG video k      # actionctl/uid 连 socket、读 /dev/dri
# usermod -aG input k    # 仅当 Xorg 改由 k 运行时才执行（当前 xorg.service 以 root 运行）
```

- `actiond.service`：`User=tspi-cam`、`Group=video`、`SupplementaryGroups=video`；
  `RuntimeDirectory=tspi-cam`（组继承 `video`）、`StateDirectory=tspi-cam`。socket 由 daemon
  自建，组 `video` 让 UI/CLI 连接。
- `/var/lib/tspi-cam` 归 `tspi-cam:video **0755**`：写者全是 `tspi-cam`（actiond 写用户层与
  `device.json`，actioncal 以 `tspi-cam` 写 `calibration.json`），组只读即可；
  `device.lock` 也在这里（不是 `/run`）。

## 3. systemd 单元（v1 实际）

```ini
# actiond.service
[Service]
User=tspi-cam
Group=video
SupplementaryGroups=video
StateDirectory=tspi-cam
RuntimeDirectory=tspi-cam
ExecStart=/opt/tspi-cam/current/bin/actiond \
  --config /etc/tspi-cam/actiond.toml \
  --socket /run/tspi-cam/record.sock \
  --media-socket /run/tspi-cam/media.sock \
  --lock /var/lib/tspi-cam/device.lock
Restart=on-failure
RestartSec=2
TimeoutStopSec=30
KillMode=mixed
```

```ini
# mnt-rec.mount
[Mount]
What=/dev/disk/by-label/tspi-rec
Where=/mnt/rec
Type=ext4
Options=rw,noatime,nodiratime,errors=remount-ro

# tspi-cam-storage.service (After=mnt-rec.mount, RequiresMountsFor=/mnt/rec)
ExecStart=/bin/sh -c 'install -d -o tspi-cam -g video -m 0775 /mnt/rec/records'

# tspi-cam-xorg.service
ExecStart=/usr/lib/xorg/Xorg :0 -ac -nolisten tcp vt7

# tspi-cam-ui.service
User=tspi-cam
Group=video
Environment=DISPLAY=:0
ExecStartPre=/opt/tspi-cam/current/bin/display-setup
ExecStart=/opt/tspi-cam/current/bin/tspi-cam-ui
```

- `actiond`/UI 都 `After=rkaiq_3A.service`；3A 不在时画面发绿，但录制链路仍能跑。
- `display-setup` 在 Xorg 就绪后执行 `xrandr --output HDMI-1 --rotate left`，并给
  `WaveShare WS170120` 写 `libinput Calibration Matrix 0 -1 1 1 0 0`；方向不对时改成 270° 矩阵。
- UI 是纯 IPC 客户端，daemon 不在时显示 `SERVICE OFFLINE`，不阻塞 Xorg。

## 4. udev 规则

```udev
KERNEL=="spidev3.0", GROUP="video", MODE="0660"
KERNEL=="mpp_service", GROUP="video", MODE="0660"
SUBSYSTEM=="video4linux", GROUP="video", MODE="0660"
KERNEL=="media[0-9]*", SUBSYSTEM=="media", GROUP="video", MODE="0660"
KERNEL=="card[0-9]", SUBSYSTEM=="drm", GROUP="video", MODE="0660"
KERNEL=="renderD*", SUBSYSTEM=="drm", GROUP="video", MODE="0660"
KERNEL=="rga", GROUP="video", MODE="0660"
# Waveshare 3.5" 480x800 USB touch, rotated 90° with the display
ENV{ID_INPUT_TOUCHSCREEN}=="1", ENV{LIBINPUT_CALIBRATION_MATRIX}="0 -1 1 1 0 0"
```

- 3A：安装 `camera_engine_rkaiq_rk3566.deb`（2.0x60.1，`rkisp v21(rk356x)`），
  `systemctl enable --now rkaiq_3A.service`。板上自带的 `3.0x8.5 ... rk3588` 会 core dump。
- 触摸方向不对时把矩阵换成 270°：`0 1 0 -1 0 1`，并同步改 `display-setup`。

- 安装后：`udevadm control --reload && udevadm trigger`。
- `spidev3.0` 只在 `spidev-bind.service` 绑定后出现，规则对"后出现"的设备同样生效；
  `actiond.service` 的 `After=/Wants=spidev-bind.service` 覆盖开机顺序。
- **未验证项**：`/dev/dma_heap/*`、`/dev/ion` 是否需要同组访问（v2 零拷贝才用）。
  验收命令：`sudo -u tspi-cam test -r /dev/dma_heap/system && echo ok`。没有这条，
  "全部设备由 udev 授权"就是假命题——写进 §6 检查表。

## 5. 切换与回滚

```bash
# 安装新版本（同一文件系统上的 rename，没有 unlink 窗口）
tar -C /opt/tspi-cam/releases -xf release-<v>.tar
ln -s releases/<v> /opt/tspi-cam/current.tmp
mv -T /opt/tspi-cam/current.tmp /opt/tspi-cam/current
systemctl restart actiond.service uid.service

# 回滚
ln -s releases/<prev> /opt/tspi-cam/current.tmp
mv -T /opt/tspi-cam/current.tmp /opt/tspi-cam/current
systemctl restart actiond.service uid.service
```

- 保留 `current` + 上一个版本；健康检查通过后再删更旧的。
- 切换前**必须**先 `record.stop`（或 `systemctl stop actiond` 让其 Finalize）；
  正在录制时直接 restart 会让当前记录 `complete=false`。
- `TimeoutStopSec` 要足够覆盖 Finalize（1080p/5MP 5 s 级），建议 30 s；`KillMode=mixed`
  让 `actiond` 自己收尾。

## 6. 验收检查表（安装/升级后各跑一次）

| # | 检查 | 期望 |
|---|---|---|
| 1 | `systemctl start actiond.socket actiond.service` | 无 `EPERM`，`journalctl -u actiond` 无 error |
| 2 | `stat -c '%a %U:%G' /run/tspi-cam/*.sock` | `660 root:video` |
| 3 | `sudo -u k /opt/tspi-cam/current/bin/actionctl hello` | 返回 `api_version` |
| 4 | `sudo -u tspi-cam test -r /dev/video0 -a -w /dev/mpp_service -a -r /dev/spidev3.0 -a -r /dev/rga` | 全可读/写 |
| 5 | `stat -c "%U:%G %a" /var/lib/tspi-cam && sudo -u tspi-cam touch /var/lib/tspi-cam/.probe` | `tspi-cam:video 755`，可写 |
| 5b | `sudo -u tspi-cam test -r /dev/dma_heap/system` | `UNVERIFIED`（v2 才需要；失败记录，不阻塞 v1） |
| 6 | `actionctl record.start` + 5 s + `record.stop` | `index.json.complete == true`，`frames > 0` |
| 7 | 回滚到上一版并重复 1–3 | 全部通过，旧录制仍可 `record.list` |
| 8 | `systemctl is-active spidev-bind.service` | `active (exited)`；失败时 `actiond` 报 `E_HW` 而不是崩溃 |
