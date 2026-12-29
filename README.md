# ly-plc

通用 PLC 通讯库（Rust），与具体业务无关，可被任意上位机工程复用。

- **协议**：Modbus TCP、西门子 S7（S7comm / ISO-on-TCP，S7-200 SMART / 300 / 400 / 1200 / 1500）、三菱 MC（3E 帧二进制，Q / L / iQ-R / iQ-F）、内置模拟器
- **通用地址表**：各协议原生地址字符串 + 数据类型 + 字节序 + 读写权限
- **轮询引擎**：按区域合并连续地址批量读取、断线自动重连、心跳、边沿事件
- **日志**：SQLite 存储连接/值变化/写入/异常/边沿等事件，支持条件查询与点位值回放
- **无框架依赖**：通过 `EventSink` 回调向外推送事件，可对接 Tauri、Web 服务或 CLI

## 地址格式

| 协议 | 示例 | 说明 |
| --- | --- | --- |
| Modbus TCP | `HR100` `IR0` `C10` `DI3` `HR5.3` `40001` `30001` | HR/IR/C/DI 为 0 起始偏移；5/6 位传统地址为 1 起始；`.n` 为寄存器位 |
| S7 | `DB1.DBW0` `DB1.DBX2.3` `DB1.8` `M10.0` `MW20` `I0.1` `QD4` `VW100` | 字节寻址，Bool 需带位号；`V` 等价于 `DB1`（200 SMART） |
| MC | `D100` `D100.F` `M10` `X1F` `Y20` `W1A` `R200` `ZR1000` `SM400` | X/Y/B/W/SB/SW 为十六进制（iQ-F 可切换 X/Y 八进制）；字软元件位号为十六进制 |

数据类型：`bool` `u8` `i8` `u16` `i16` `u32` `i32` `f32` `f64` `string` `smartString` `bytes`（8 位类型仅字节寻址的 S7 可用）。

`string` 仅 S7 可用，对应 S7 `STRING[n]`，地址写成 `起始字节.最大长度`，如 `DB1.DBB38.24` 占 38–63 共 26 字节（2 字节头 + 24 字符），值为 JSON 字符串。读取时 PLC 声明的最大长度必须与点位一致，否则报错；写入只接受单字节字符，超长直接拒绝，同时写最大长度头并以 0 补齐。

`smartString` 仅 S7 可用，对应 S7-200 SMART 的字符串格式：首字节为实际长度，随后为单字节字符，没有声明长度字节。地址同样写成 `起始字节.最大长度`，如 `VB100.50` 占 100–150 共 51 字节（1 字节长度 + 50 字符）。读取时实际长度大于最大长度报错，全 0 区域读为空串；写入只接受单字节字符，超长直接拒绝，未用字节以 0 补齐。200 SMART 的 `STR_CPY`、`S==` 等字符串指令使用这种格式；PLC 程序若按 1200/1500 的 `STRING[n]` 自行维护两个头字节，则用 `string`。

`string` 与 `smartString` 仅凭字节无法区分，类型选错不一定报错，可能静默读出全是可打印字符的错误内容。例如最大长度 50 时：PLC 按 `STRING[50]` 写入 49 或 50 个字符，按 `smartString` 读会把实际长度字节当成首字符，读出以 `1` 或 `2` 开头的 50 个字符；PLC 按 200 SMART 格式写满 50 个字符且首字符编码不大于 50（如 `0`、`1`、`-`），按 `string` 读会把首字符当成实际长度，读出去掉首字符并截断的内容。字符区留有旧字符时，更短的字符串也可能误读。格式必须与 PLC 程序逐项确认，不能凭读取是否报错判断。

`bytes` 仅 S7 可用，是一段原始字节，地址写成 `起始字节.字节数`（1–256），如 `DB1.DBB38.26` 占 38–63。读到的值是 `PlcValue::Bytes`（JSON 为数字数组），不做任何解释；写入需给出恰好等长的数组。需要比 `string` 更宽松的 STRING 解析（容忍声明长度不符、保留原始字节）时，用 `bytes` 读整段区域再自行解析。

字节序：`ABCD`（大端）`CDAB`（字交换）`BADC`（字节交换）`DCBA`（小端）。未指定时 Modbus / S7 默认 `ABCD`，MC 默认 `CDAB`（低字在前）。

## S7 连接注意

- S7-1200/1500 需在 TIA Portal 中启用「允许来自远程对象的 PUT/GET 通信访问」，且被访问的 DB 需取消「优化的块访问」
- 远端 TSAP 由 `连接类型 << 8 | 机架 << 5 | 插槽` 计算，也可直接指定 `localTsap` / `remoteTsap`（如 200 SMART 常用 0x0102 / 0x0201）
- 轮询时引擎把相邻点位合并成一次读取，合并后的长度不超过协商 PDU 的单帧容量；单个点位的区域不拆分，读最多 PDU − 18 字节，可写点位最多 PDU − 28 字节（PDU 240 时为 222 / 212 字节，即可写的 `smartString` 最长 211 字符、`string` 最长 210 字符）。超出配置的 `pduSize` 时校验直接拒绝；CPU 协商出的 PDU 更小时，超出的点位读写返回 `Rejected`，不发请求
- S7-200 SMART：V 区按 `DB1` 访问（`VW100` 等价 `DB1.DBW100`），CPU 协商的 PDU 为 240 字节；本地 / 远端 TSAP 0x0102 / 0x0201 按 OP（HMI）连接类型申请（远端 TSAP 高字节 0x02），避免与 Micro/WIN SMART 争用唯一的 PG 编程连接。连接被拒时可改用机架 0 / 插槽 1（0x0100 / 0x0101）或 0x1000 / 0x0300 核对

## 使用

```rust
use std::sync::Arc;
use ly_plc::{EventSink, Logbook, PlcConfig, PlcEngine, PlcEvent};

let sink: EventSink = Arc::new(|event| match event {
    PlcEvent::Values(changed) => { /* 推送到界面 */ }
    PlcEvent::Edge(edge) => { /* 业务：按 tags 判断是否触发检测 */ }
    _ => {}
});
let logbook = Arc::new(Logbook::open("plc.db".as_ref(), sink.clone(), 30)?);
let engine = PlcEngine::new(PlcConfig::load("plc.json".as_ref()).unwrap_or_default(), logbook, sink);
engine.connect().await;
engine.write_point("result", &serde_json::json!(1)).await?; // Result<(), PlcError>
```

点位的 `tags` 由业务层自由定义，库本身不解释其含义；`edge` 配置后会产生 `PlcEvent::Edge`，携带 tags 供业务分发。

### 按需读与写后确认

轮询引擎每个周期把全部点位按区合并读一遍进缓存，`values()` 取的是缓存。需要「现在」的值时：

```rust
let v = engine.read_now("result").await?;                       // 只读这个点位的区域，不经过也不更新缓存
let report = engine
    .write_point_verified("result", &json!(2), VerifyOptions { attempts: 12, delay: Duration::from_millis(5) })
    .await?;                                                    // 写 → 等 delay → read_now → 比较，不一致就重写
engine.poll_now().await?;                                       // 立即轮询一次：全部轮询点位进缓存，poll_count 加一
```

三者与轮询、`write_point` 共用同一把驱动锁，串行执行。`write_point_verified` 的期望值按读取的解码路径算（`f32` 舍入一致）；写入 / 读回本身失败立即返回，用尽次数仍不一致返回 `PlcError::Mismatch`，`VerifyError.report` 里有尝试次数与最后一次读回的值。

轮询（周期的与 `poll_now`）在持有驱动锁期间读取、发布新值并递增 `poll_count`：`write_point` 返回时记下 `poll_count = n`，之后读到 `poll_count > n` 时缓存里的值一定读于写入之后。所以「写一组点位、再从缓存核对」只需写完调用一次 `poll_now`，不用等两个轮询周期。

### 只写、不轮询的点位

点位配置 `"poll": false`（默认 `true`）后不参与轮询：不出现在 `values()` 里、不产生读取错误日志，写入照常，也可以 `read_now`。适合 PC 写给 PLC 的镜像区、应答字节。不轮询的点位不能配置 `edge`。

### 错误

`write_point` / `read_now` / `PointValue.error` / `PlcStatus.last_error` 都是 `PlcError`：

| 变体 | 含义 | `is_link()` |
| --- | --- | --- |
| `Offline` | 没有可用连接（未启动、重连中、已中断；离线标记的点位） | 是 |
| `Link` | 通讯错误（连接被重置、应答帧异常） | 是 |
| `Timeout` | 通讯 / 连接超时 | 是 |
| `Rejected` | PLC 应答了但拒绝（S7 访问失败、COTP 拒绝、Modbus 异常码、MC 结束码） | 否 |
| `Invalid` | 点位不存在、不可写、值无法编码 | 否 |
| `Decode` | 读到的数据无法按类型解码（STRING 头不符等） | 否 |
| `Mismatch` | 写后读回不一致且已用尽次数 | 否 |

`read_now` / 写入遇到链路类错误时会立即关掉当前连接（超时后迟到的应答会错位到下一次请求上），由轮询任务按掉线处理并重连。`PlcError` 序列化为 `{"kind": "timeout", "message": "通讯超时"}`；`PointValue` 的 JSON 仍是 `error` 文本，另加 `errorKind`。`impl From<PlcError> for String`，返回 `Result<_, String>` 的调用方可以继续用 `?`。

### 日志关联上下文

```rust
engine.set_log_context(Some(LogContext { point_id: "p_requestSeq".into(), label: "requestSeq".into() }));
```

设置后每条日志（值变化、边沿、写入、连接等）的 `context` 都带上该点位当前值，写成 `requestSeq=12`；值变化日志取同一轮轮询读到的值，与关联点位同一轮变化的信号也归到新值下。该点位读失败、不参与轮询或未连接（含 `apply_config` 换连接后还没读到新 PLC）时不附带。按 `LogQuery { context: Some("requestSeq=12".into()), .. }` 精确查询，关键字搜索也匹配上下文。0.3 及以前建的日志库在打开时补上 `context` 列，旧记录为空。

### 操作来源

```rust
let agent = engine.with_actor(Actor::Agent("claude-code".into()));
agent.write_point("result", &json!(1)).await?;
agent.write_point_verified("result", &json!(2), VerifyOptions::default()).await?;
```

`with_actor` 返回带操作来源的视图，经它写入的日志（含写后读回不一致的警告）带 `actor` 列：`app`、`user`、`agent:<客户端>`。直接调用 `engine.write_point` 等方法的日志不带。按 `LogQuery { actor: Some("agent:claude-code".into()), .. }` 精确查询，`Some("agent".into())` 匹配全部 AI 客户端。0.4 及以前建的日志库在打开时补上 `actor` 列，旧记录为空。

### 轮询观察者与交互记录

```rust
let id = engine.add_observer(Arc::new(|o: &Observation| match o {
    Observation::Poll(frame) => { /* frame.values：本轮全部读数 */ }
    Observation::LinkDown { session, .. } => { /* 连接轮次结束 */ }
}));
```

观察者按轮询顺序收到每一轮（含 `poll_now`）的全部读数，在持有驱动锁期间同步调用，不能阻塞。`ly-plc-contract` 的 `ContractWatch::attach(&engine, &contract)` 就是这样对照约定旁观的：每次 `request` 交互写一条 `TransactionRecord` 到日志库的 `plc_transaction` 表（`Logbook::query_transactions` 按通道、序号、结果、关联上下文查询），心跳、版本、状态字、约束的问题写成 `contract` 类日志。

从 ly-plc 0.5.1 起，轮询产生的值变化、边沿和点位读取错误日志都使用同一轮的 `PollFrame.ts`。写入和连接日志仍使用各自的事件时间。

### 重拨统计

`PlcStatus` 里：`dials`（`connect()` 以来的拨号总数）、`outage_dials`（本次掉线以来的拨号次数，含成功的那次；链路再次中断时清零，所以恢复后读到的就是这次恢复用了几次）、`last_dial_error`（最近一次拨号失败的原因，连接成功后保留）、`last_error`（最近一次进入 `Error` 状态的原因）。`connect()` 时全部清零。

## 仓库结构

Cargo workspace，按 [设计文档](docs/design/ai-assisted-plc.md) 分期加入：

| 路径 | 内容 |
| --- | --- |
| `crates/ly-plc` | 通讯库本身 |
| `crates/ly-plc-contract` | PC–PLC 接口约定（YAML）：解析、静态检查、生成点位配置；旁观者（对照约定检查运行中的交互） |
| `crates/ly-plc-tools` | 与传输方式无关的只读工具（`plc_status`、`plc_trace` 等），供业务软件的 MCP server 嵌入 |
| `contracts/` | 约定文件，如 gluesight 协议 9 |
| `tools/` | 各协议的 Python 测试服务端与 probe 配置 |

```bash
cargo run -p ly-plc-contract --example contract -- contracts/gluesight-v9.yaml   # 检查约定并打印生成的点位配置
```
修改本仓库前先读 [AGENTS.md](AGENTS.md)。

外部工程以 git 依赖引用时写法不变（cargo 按包名在仓库里查找）：

```toml
ly-plc = { git = "https://github.com/JadeWithinInk/ly-plc.git", rev = "..." }
```

## 调试工具

```bash
cargo run --example probe -- config.json 点位ID=值 ...
```

读取 JSON 配置、连接 PLC、执行写入并打印全部点位当前值与日志。

无硬件时可用 `tools/` 下的 Modbus / S7 / MC 测试服务端配合 probe 自测，见 [tools/README.md](tools/README.md)。

## 测试

提交 PR、推送到 `main` 或手动运行 CI 时，GitHub Actions 在 Ubuntu 24.04 上并行执行两组检查，只有推送到 `main` 时才更新各组的 Rust 缓存。

- `quality` 检查格式、全部目标的 Clippy 警告和工作区 API 文档中的失效链接等问题。
- `tests` 先运行工作区测试，再用 Python 3.12 启动 S7、Modbus TCP 和三菱 MC 测试服务端。三个服务都只监听 `127.0.0.1` 上的临时端口，无需连接真实 PLC。

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked --no-fail-fast
```

常规测试包括进程内 S7 服务端的超时、断线和重连用例。Python 回环用例默认忽略，见[运行三种协议的回环测试](tools/README.md#回环测试)。
