# tspi-cam 门禁（`cargo xtask`）

- 状态：v1（2026-11-21）· 拥有者：本文 = "哪些检查是硬的、跑什么命令、怎么证明它会红"
- 契约与 crate 边界见 [interfaces.md](interfaces.md)；硬件证据格式见 [deploy.md](deploy.md) 的验收表。
- 原则：**未实现的检查必须失败**。`xtask` 不返回"看起来通过"的 0。

## 1. 硬门禁（CI 必跑）

| 命令 | 层 | 检查 | 负向验证（必须看到红） |
|---|---|---|---|
| `tools/check.sh` | H2 | `cargo fmt --check` + `cargo clippy --workspace --all-targets -- -D warnings`；运行时 bin/lib 再跑 `-D clippy::unwrap_used`（测试与 vendored VQF 除外） | 删一个 `return`、加 `let unused` 或运行时 `unwrap()` → 红 |
| `cargo xtask arch` | H1 | crate 依赖表（[interfaces.md](interfaces.md) §1）+ `action-core` 内部 `crate::` 方向 | 给 `action-config` 加 `actiond` 依赖 → 红 |
| `cargo xtask docs --check` | H4 | `docs/FEATURE_MAP.md` 与目录/模块/doc 注释一致；`docs/design` 链接与索引有效 | 新增一个 `src/*.rs` 不重生成 map → 红 |
| `cargo xtask lint` | H2/H5 | `TODO(owner, trigger):` 格式；非 doc 注释不得写历史/补丁合理化 | 加 `// TODO: later` → 红 |
| `cargo xtask lint --base origin/main` | H5 | PR 新增的 Rust 注释只能是 `///`、`//!`、`SAFETY:`、`ERRATA:`、`REF:`、`TODO(owner, trigger):` | 新增 `// 这里先这样` → 红 |
| `cargo xtask test` | H3 | host `cargo test --workspace` | 让一个 Buffer Pool 计数少 1 → 红 |
| `cargo check --workspace --target aarch64-unknown-linux-gnu` | H3 | 板端目标可编译（Tier A 的最低固件证据） | 在 `#[cfg(target_os = "linux")]` 里写错类型 → 红 |
| `cargo xtask hil --base origin/main` | H3 | Tier B 改动必须 `HIL: PASS` + 证据；`NOT_RUN` 只允许 Draft / `hil-pending/*` | 改 `capture/v4l2.rs` 且 `HIL: NOT_RUN` → 红 |

`cargo xtask selftest` 会把仓库复制到临时目录，依次制造上面四类破坏，并断言对应门禁返回非零。
CI 与本地都跑它；"红过"因此是可重复的，而不是口头承诺。

## 2. 未实现的门禁

以下命令仍在 [interfaces.md](interfaces.md) §8 的契约里，但当前实现会**立即失败**：

- `cargo xtask ipc`：文档 JSON 块与 `action-ipc/tests/wire.rs` 夹具的语义比对；
- `cargo xtask smoke`：板上 `record.status → start 5 s → stop` 与 `index.json` 核对；
- `cargo xtask size`：产物大小上限。

在它们实现前，不要把 `cargo xtask ipc|smoke|size` 的退出码当作证据。`ipc` 门禁的替代是
`cargo test -p action-ipc --test wire`（只证明夹具与类型一致，不证明文档与夹具同步）。

## 3. 硬件分级（Tier A / Tier B）

| Tier | 判定路径 | 合入 main 的最低证据 |
|---|---|---|
| A | 文档、CI、`tools/xtask`、`action-ipc`/`action-config` 的纯逻辑、`action-vqf` 算法、host 单测 | `cargo xtask test` + 板端目标 `cargo check` 绿灯；允许 `HIL: NOT_RUN` |
| B | `runtime/action-core/src/{capture,encode,imu,record}/`、`clock.rs`、`session.rs`、`preview.rs`、`runtime/action-core/examples/`、`runtime/action-contract/src/*` 的器件常量、`runtime/actiond/`、`runtime/ui/`、`calibration/actioncal/`、`deploy/`、`config/`、`tools/hil/` | 实板证据：RTT/串口日志、示波器波形、电流采样或 `index.json`；PR 写 `HIL: PASS` + `HIL Evidence: <路径/链接>` |

无实板时只能停在 Draft PR 或 `hil-pending/*` 分支。CI 对这两种情况传 `--allow-not-run`；
其余 `HIL: NOT_RUN` 一律阻断。门禁只验证"声明与证据字段存在"，**不验证证据本身真实**——那是
review 的责任。

路径命中 Tier B 但 diff 只改了注释、空行或 skeleton 的 `process::exit(...)` 时，门禁自动降为
Tier A（`hil` 会打印降级文件）。任何其他代码行——哪怕只有一行——仍要求板端证据。这样修 TODO
或把 skeleton 的假成功改成非零退出不会逼着人伪造 HIL；真正的硬件行为改动仍然被拦住。

PR 模板固定字段（`hil` 门禁按行解析）：

```text
HIL: NOT_RUN
HIL Evidence:
```

## 4. 依赖与模块边界（H1）

- crate 间只允许 [interfaces.md](interfaces.md) §1 表中的方向；新增依赖必须先改表，再加 `Cargo.toml`。
- `action-contract` 零依赖；`action-ipc` 只允许 `serde`、`serde_json`、`semver`；`xtask` 零依赖。
- `action-core` 内部 `crate::<module>` 方向由 §1 的"内部模块允许依赖"表解析；新增模块必须先入表。
- OS 代码（v4l2/MPP/spidev/DRM）只放在 `#[cfg(target_os = "linux")]` 模块；协议、状态机、Buffer Pool、
  配置合并必须 host 可测。`arch` 目前不解析 `cfg`，这条靠 review 与跨目标 `cargo check` 兜底。

## 5. 注释与 TODO（H2 / H5）

- `TODO`/`FIXME` 必须是 `TODO(owner, trigger): ...`，owner 与 trigger 都不为空。
- 非 doc 注释默认禁止解释实现；能编码成类型、断言或 `REF:` 的，不要写成注释。
- 白名单：`///`、`//!`、`// SAFETY:`、`// ERRATA:`、`// REF:`、`// TODO(...)`、`// FIXME(...)`。
- `lint --base` 只看新增行；存量注释由 `cargo xtask lint` 的 TODO/历史模式检查约束。
- 规格升级按 ROI：高危（静默错误、越界、烧管失控）首次即考虑升硬门禁；两周内重复两次的低级错误
  升硬门禁；半年一次的冷门边缘问题留在 review 清单。

## 6. 失败后的排查协议（S1）

根因结论必须同时给出：

1. 读过的具体证据：`文件:行号`、日志、波形、复现步骤；
2. 证伪路径：如果这个根因成立，改完后哪个可观测指标会变化、如何观测。

只贴代码片段、无法解释关键异常现象的"smoking gun"不算结论。

## 7. 单个 PR 一个行为（S2）

一个 PR 只承载一个可独立 revert 的行为改动。重构、新功能、修 Bug 不混在一个 PR；行数不设上限，
职责单一才是标准。PR 模板的验证字段必须逐项勾选或注明 `NOT_RUN` 的原因。
