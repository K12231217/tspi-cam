# tspi-cam — agent rules

架构事实的唯一来源是 `docs/design/`（一机制一页，谁拥有谁负责）。本文件只写**行为规则**；
与 `docs/design/` 冲突时以 `docs/design/` 为准，并提 PR 修正它，不要在别处重述架构。

门禁的 owner 是 `docs/design/gates.md`。本文件只回答：**Agent 在这个仓库里必须怎么做事**。

## 1. 强制层级

从强到弱，不要把软约束说成硬门禁：

1. **架构与类型**：目录、trait、错误类型、`#[cfg(target_os = "linux")]` 让错误写法无法表达。
2. **确定性门禁**：`tools/check.sh`、`cargo xtask {arch,docs,lint,hil,test}`、CI、板端目标编译。
3. **本文件**：Agent 会漂移，规则只作辅助。
4. **人工 review**：只兜复杂业务逻辑与架构演进，不负责重复纠错。

## 2. 验证与证据

| 改动 | 最低证据 | 标签 |
|---|---|---|
| Tier A：文档、CI、`tools/xtask`、`action-ipc`/`action-config` 纯逻辑、`action-vqf` 算法 | `cargo xtask test` + `cargo check --workspace --target aarch64-unknown-linux-gnu` | `PASS` / `FAIL` / `UNVERIFIED` |
| Tier B：`capture/`、`encode/`、`imu/`、器件常量、`actiond`、`actioncal`、`deploy/`、`config/`、`tools/hil/` | 实板日志/波形/电流/`index.json` + PR 写 `HIL: PASS` 与 `HIL Evidence:` | 主机通过 ≠ 板上通过 |

- 本地主机命令：`cargo test --workspace`；Windows 上如 `link.exe` 被 Git 的 GNU `link` 抢占，用
  `RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu`（本仓库已在 GNU host 上验证）。
- 板端二进制只经 `deploy/container/build.sh` 产出（Ubuntu 20.04、glibc 2.31、可 `dlopen`）。宿主直编的
  产物上板会缺 `GLIBC_2.32+` 符号，不作为板端证据。
- 证据标签只用 `PASS` / `FAIL` / `BLOCKED` / `UNVERIFIED`；没跑就说没跑，不要用"应该"。
- **未实现的门禁会失败**：`cargo xtask ipc|smoke|size` 当前返回非零。不要引用它们的退出码作为证据。
- 测试代码可以 `unwrap`/`expect`；运行时硬件与 IO 路径禁止，失败必须映射到 `docs/design/ipc.md`
  的错误码表（含 1007 `E_ENC_LIFECYCLE`），不允许只打日志。
- 占位实现不得假装成功：`actioncal`、`tspi-cam-ui` 的 skeleton 以非零码退出；不要把 `exit 0` 加回去。

## 3. 门禁命令

```bash
tools/check.sh                                  # fmt + clippy -D warnings
cargo xtask arch                                # H1 依赖方向
cargo xtask docs --check                        # H4 FEATURE_MAP + 链接/索引
cargo xtask lint                                # H2/H5 TODO 与历史注释
cargo xtask lint --base origin/main             # 只看新增 Rust 注释
cargo xtask hil --base origin/main              # H3 Tier B 证据
cargo xtask test                                # host 测试
cargo xtask selftest                            # 证明每个门禁会红
```

- `docs/FEATURE_MAP.md` 是生成物：**禁止手改**。改目录/模块/doc 首行后跑
  `cargo xtask docs --write` 并提交。
- 新增 crate、依赖或 `action-core` 内部模块时，先改 `docs/design/interfaces.md` §1 的表，再改
  `Cargo.toml`/代码；`xtask arch` 直接解析那张表。
- 代码与文档冲突时：先改 `docs/design/` 再改代码，或在 PR 里明确说明这次是契约变更。

## 4. 注释与 TODO

- `TODO`/`FIXME` 只能写成 `TODO(owner, trigger): ...`，owner 和触发条件都不能为空。
- 非 doc 注释默认禁止解释实现；能下沉为类型、断言或 `REF:` 的，不要写成散文。
- 新增注释白名单：`///`、`//!`、`// SAFETY:`、`// ERRATA:`、`// REF:`、`// TODO(owner, trigger):`。
- 硬件勘误/寄存器时序用 `// ERRATA: <器件 §节>`；设计契约用 `// REF: <文档 §节>`。
- 不要用注释写"不要这样调用"：改成类型、私有构造、断言或 `arch` 规则。

## 5. 依赖与边界

- 新增 crate 或依赖前，先改 `docs/design/interfaces.md` §1 的允许依赖表；先加依赖后补表视为违规。
- `action-contract` 零依赖；`action-ipc` 只允许 `serde`、`serde_json`、`semver`；`xtask` 零依赖。
- OS 相关代码（v4l2/MPP/spidev/DRM）只放在 `#[cfg(target_os = "linux")]` 模块里；协议、状态机、
  Buffer Pool 记账必须 host 可测。
- 不新增线程、缓冲池或 IPC 协议：装配只发生在 `action-core::session`，线上契约只在 `action-ipc`。
- `action-core` 不读配置文件；配置在 `actiond` 合并后以参数传入。

## 6. 硬件

- `actiond` 是唯一常驻硬件持有者；`actioncal` 只能在 `device.lock`（flock）下独占设备。其余进程
  （`tspi-cam-ui`、`actionctl`）是纯 IPC 客户端，不碰 `/dev/*`。
- 设备写入（烧录、改配置、上电）前先确认目标与授权；只读探测不需要。
- socket 的属主来源是 systemd（设计中的 `actiond.socket`；当前仓库只有 `actiond.service`）；daemon 不自建
  socket、不 `fchown` 成 root。

## 7. 根因与 PR 纪律

- **S1**：根因结论必须同时给"读过的证据（`文件:行号`、日志、波形）"和"证伪路径（改完看哪个指标）"。
  禁止只贴一段代码就宣布 smoking gun。
- **S2**：一个 PR 只做一个可独立 revert 的行为改动；重构、新功能、修 Bug 不混。
- **S3**：同类错误升级硬规则按 ROI：高危首次即考虑；两周内重复两次的低级错误升门禁；半年一次的
  冷门边缘问题留在 review。
- PR 模板必须填 `HIL:` 与 `HIL Evidence:` 两行；Draft / `hil-pending/*` 才允许 `NOT_RUN`。

## 8. Skill 回归用例

`cargo xtask selftest` 是确定性判分器：复制仓库到临时目录，制造四类破坏并要求对应门禁变红：

1. 给 `action-config` 加 `actiond` 依赖 → `arch` 必须红；
2. 加 `// TODO: later` → `lint` 必须红；
3. 新增未进入 map 的 `src/*.rs` → `docs --check` 必须红；
4. Tier-B 路径分类必须把 `capture/`、`deploy/` 判红，把 `docs/`、`tools/xtask/` 判绿。

Agent 踩坑后，把最小失败模式加到 `xtask selftest` 或 `docs/design/gates.md` 的负向验证，不要只写进
prompt。

## 9. CI

`.github/workflows/guardrails.yml` 跑 host 门禁、板端目标 `check`、Tier-B 证据门禁。CI 本身在
推送前是 `UNVERIFIED`；本地以 `tools/check.sh` + `cargo xtask selftest` 为准。
