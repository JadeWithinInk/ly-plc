# AGENTS.md

修改本仓库前必读。面向 AI 与人类贡献者。

## 定位

- 通用 PLC 通讯库，与具体业务无关：点位的 `tags` 由业务层定义，库不解释其含义；不要把某个业务软件的语义写进库。
- 总体方向见 [docs/design/ai-assisted-plc.md](docs/design/ai-assisted-plc.md)（接口契约、模拟服务端、MCP 工具层、安全策略的分期）。
- Cargo workspace：`crates/ly-plc` 是核心库。核心库不引入 MCP（rmcp）、YAML 等上层依赖，它们放在各自的 crate 里。共用依赖写在根 `Cargo.toml` 的 `[workspace.dependencies]`。

## 引擎不变量（改 `engine.rs` / `protocol/` 时逐条核对）

1. **驱动锁串行**：周期轮询、`poll_now`、`read_now`、写入、心跳共用同一把驱动锁，按先后串行。任何新的访问 PLC 的路径都必须走这把锁。
2. **链路错误先断再放锁**：遇到链路类错误（`PlcError::is_link()`：`Offline` / `Link` / `Timeout`）必须在放开驱动锁之前关掉连接，交给轮询任务按掉线处理并重连。否则超时后迟到的应答会错位到排在锁后面的下一次请求上。
3. **`poll_count` 语义**：轮询在持有驱动锁期间读取、发布新值并递增 `poll_count`。`write_point` 返回时记下 `poll_count = n`，之后读到 `poll_count > n`，缓存里的值就一定读于写入之后。不能改成先放锁再发布。每轮都计数，值没变时缓存里的 `PointValue.ts` 保持上次变化的时间，不代表最近一次读取的时间。
4. **区域不拆分（S7）**：单个点位的区域不拆成多次请求；合并读取的长度不超过协商 PDU 的单帧容量（读 PDU − 18、可写点位 PDU − 28 字节）。超出配置的 `pduSize` 时 `validate()` 拒绝；超出协商出的 PDU 时不发请求，`read_now` / 写入直接返回 `Rejected`，周期轮询与 `poll_now` 把 `Rejected` 写进该点位缓存的 `error`。
5. **`poll: false`** 的点位不参与轮询、不能配 `edge`，可以 `read_now`；写入照常受 `access` 限制，只读点位写入返回 `Invalid`。
6. **错误分类**：新的失败情况归入现有的 `PlcError` 变体，`is_link()` 只对确实需要重连的情况为真。调用方（包括 MCP 工具层）按 kind 判断，不解析错误文本。
7. **日志关联上下文与操作来源**：`context` 取同一轮轮询的读数；换连接、断开、关联点位读失败时清空，任何操作遇到链路类错误时在断开连接的同时清空（不等轮询任务处理掉线）。`actor` 只来自 `PlcEngine::with_actor`，不要给未标注的写入填默认值。
8. **轮询观察者**：`Observation::Poll` 在发布、计数之后、放开驱动锁之前同步发出，所以观察者按轮询顺序收到每一轮，不会与写入交错；观察者不能阻塞，也不能等待引擎。连接轮次（`session`）在连上时加一，连接结束（链路错误、手动断开、换连接）时发一次 `LinkDown`，同一轮次只发一次。

## 接口约定（`crates/ly-plc-contract`）

- 约定的键名与 ly-plc 的 JSON 配置一致，用 camelCase；结构体都带 `deny_unknown_fields`，写错键名在解析时报错。
- 语义问题放进 `Contract::check` 的报告（错误 / 警告，带 `signals.x` / `channels.y.z` 位置），不要在解析阶段报。
- `contracts/gluesight-v9.yaml` 的生成结果必须与 gluesight `s7_phase1_config` 一致（`tests/gluesight_v9.rs`）；改生成逻辑或该文件时保持这个测试通过，gluesight 那边改了协议要同步期望值。
- 设计文档第 5 节是约定格式的说明，改格式时同步。
- 旁观者（`monitor.rs`）只读，不访问 PLC，只按轮询读数推进；所有时间（含它写的日志）取 `PollFrame.ts`，不读系统时钟，测试用合成的读数（`tests/monitor.rs`）。它在驱动锁内运行，不调用宿主代码：宿主的关联上下文由宿主用 `ContractWatch::correlate` 主动推送。新的时序判断要为"同一轮里同时看到的变化"写测试。交互结果的取值见 `monitor::outcome`，工具层和外部按它筛选，改名属于破坏性变更。

## 工具层（`crates/ly-plc-tools`）

- 与传输方式无关：不依赖任何 MCP 实现，宿主把 `specs()` 转成自己的工具清单，把 `plc_` 开头的调用转给 `call`。
- 参数结构体带 `deny_unknown_fields` 并派生 `JsonSchema`，schema 由它生成；参数错误返回 `ToolError`，业务失败返回 `is_error: true` 的 `{error, kind}`。
- 写类工具（P3）受 `Target` 与安全策略限制（设计文档第 9 节），限制在库里执行，不依赖提示词。

## 日志库

- 表结构只加列、加表，不改、不删列。新列在 `Logbook::open` 时对旧库补齐（`init_schema`，在 IMMEDIATE 写事务里查列和补列，避免多个进程同时打开时重复补列），并在 `tests/engine_s7.rs` 的旧库测试里加上该版本的建表语句。
- `LogEntry` / `LogQuery` 加字段属于破坏性变更（外部有结构体字面量），写进 CHANGELOG。

## 测试

```bash
cargo fmt --all
cargo clippy --all-targets
cargo test
LY_PLC_S7_PYTHON=<装了 python-snap7 的 python 的绝对路径> cargo test --test e2e_snap7 -- --ignored --nocapture
```

- `LY_PLC_S7_PYTHON` 写解释器的绝对路径：集成测试在 `crates/ly-plc` 下运行，相对路径会找不到。脚本取自仓库的 `tools/`，需要完整的源码 checkout，crate 发布包里没有。

- 引擎行为的改动在 `crates/ly-plc/tests/engine_s7.rs` 里对着进程内 S7 测试服务端（`tests/support`）写测试。它能记录每次读请求、拒绝 COTP、只收不回（超时）、掐断连接、写入后改回原值（`pin_db`），优先用这些手段构造异常，不要依赖真实 PLC。
- 测试与示例只连本机测试服务端，不连真实设备。

## 变更与发布

- 用户可见的变化写进 `CHANGELOG.md`，分「新增 / 行为变化 / 修复 / 破坏性变更」；同步 `crates/ly-plc/Cargo.toml` 的版本号与 README。
- 文档、注释、提交信息、PR 描述用中文。非必要不加注释，公开 API 写文档注释。
- 分支名 `feat/…`、`fix/…`，不需要 Jira 编号。
