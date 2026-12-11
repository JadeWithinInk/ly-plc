# AI 辅助 PLC 调试与编程：总体设计（草案）

状态：讨论稿　｜　日期：2026-12-11　｜　范围：ly-plc 仓库及其在业务软件中的嵌入方式

## 1. 目标与非目标

### 目标

1. **在现有业务软件和 PLC 上，让 AI 能操作双方、模拟其中任一方做验证、排查交互错误。**
2. **让 AI 能对 PLC 下载程序并做真机调试**：生成 PLC 侧声明 → 编译 → 下载 → 自动验收。

### 约束

- 品牌先只支持西门子 S7，后续再扩展到其他 PLC。模型层和协议层不能写死 S7。
- 程序下载走 TIA Portal Openness。
- 业务软件（Rust + Tauri，首个落地对象是 ly-gluesight）可以修改，可以嵌入 MCP。
- 视觉算法平台 LyFlow 是独立运行的完整 MCP server，不并入业务软件。

### 非目标

- 不在本仓库实现 PLC 程序的运行环境（软 PLC 或 IEC 61131-3 解释器）。验证 PLC 程序使用 PLCSIM Advanced 或真机。
- 不在本仓库调用 TIA Openness（它是 .NET 接口，需要本机装有 TIA Portal）。这部分放在独立的工程适配器仓库，见第 10 节。
- 不做给 AI 用的通用 CLI。AI 的入口只有 MCP；`crates/ly-plc/examples/probe.rs` 保留为开发时的小工具。

## 2. 现状

### 2.1 ly-plc

- 引擎：串行化的驱动锁、按区域合并读取、断线重连、心跳；提供 `read_now`、`write_point_verified`、`poll_now`。
- `poll_count` 的语义：读到它大于写入时记下的值，缓存里的值就一定是写入之后读到的。
- 错误已分类：`PlcError` 带 kind，`is_link()` 区分链路类错误。
- SQLite 日志库，带 `context` 关联列。
- 测试：有进程内的 S7 测试服务端（`crates/ly-plc/tests/support`），也有对着 snap7 的端到端测试。

**缺口：**
- 点位只有地址和类型，没有含义（枚举值代表什么、由谁写）。
- 交互规则只存在于业务代码里。
- 没有给 AI 的操作入口。
- 没有写入策略。操作来源（actor）审计已在 0.5.0（P0）加入。
- 只有协议客户端，没有可复用的协议服务端。

### 2.2 ly-gluesight 的协议 9（第一个要用约定文件表达的真实案例）

权威说明在 `ly-gluesight/docs/integration/plc-communication-protocol.md`，代码在 `ly-gluesight/src-tauri/src/handshake.rs`、`plc_session.rs`。

- 数据区按写入方分开：
  - PLC 写 DB4：`plcVersion`、`plcHeartbeat`、`inspecting`、`partSeq`、`productCode`、`sn`；
  - PC 写 DB2：`pcVersion`、`pcHeartbeat`、`pcMode`、`resultSeq`、`resultCode`、`faultCode`、`snEcho`。
- 到件流程：
  1. PLC 依次写 `productCode`、`sn`、`partSeq`，最后把 `inspecting` 置 1；
  2. PC 看到 `inspecting` 上升沿（或 `inspecting` 为 1 时 `partSeq` 变化），**连续两次轮询内容一致**才确认收到；
  3. PC 不回写"已收到"。
- 出结果流程：
  1. `inspecting` 回到 0、且 `partSeq` 没有变化时，PC 才能出结果；
  2. PC 依次写 `resultCode`、`faultCode`、`snEcho`，**最后写 `resultSeq=partSeq`**；
  3. 每写一次都调用 `poll_now` 读回确认。
- 异常处理：
  - 检测进行中 `partSeq` 变了，记为丢件，不回结果；
  - 新件到达时如果 `resultSeq` 恰好等于新的 `partSeq`（旧结果撞号），PC 先把 `resultSeq` 写 0；
  - PC 没准备好时直接跳过这一件，由 PLC 超时后记为未检。
- 常驻输出：`pcVersion`、`pcMode` 被改动（比如 PLC 重启后）就重写。
- 地址：由 `s7_phase1_config` 硬编码偏移生成，运行时可以被 `project_config/plc.json` 覆盖。
- 模拟器：`tools/production-simulator` 里有自己的进程内 S7 服务端，以及扮演 PLC 和机械臂的逻辑。

**结论：** 协议 9 本质上是"带序号的请求/应答"，但有三点差异：
- 多一个"检测中"的电平信号；
- 收到请求后不回应答；
- 需要连续两次读取一致才确认。

约定格式必须能不靠特殊处理就表达出这些差异。

### 2.3 MCP 现状

| 项目 | 实现 | 传输 | 工具组织 | 安全 |
| --- | --- | --- | --- | --- |
| ly-gluesight | 用 hyper 手写 JSON-RPC | 无状态 HTTP，`127.0.0.1:47821` | `teach_*` 共 8 个，手写 schema，用 `match` 分派 | 部分工具有 readOnlyHint，写前核对版本（乐观并发）；**没有 PLC 工具，没有审计** |
| lyFlow | rmcp 3.13 | stdio（宿主内嵌 HTTP 还在规划） | 自建注册表 `tools() -> Vec<Tool>`，schemars 生成 schema，`Effect` 映射成 annotations | 区分只读和写入；确认和审计还在规划 |
| ly-desktop-template | rmcp 3.13 + axum | Streamable HTTP | 多个 `tool_router` | 限制只能从本机访问 |

另外，gluesight 调用 LyFlow 时用的 `run_id` 是 `{label}-{pid}-{自增}`，**不含工件或 cycle 的关联标识**。

## 3. 总体架构

```
AI 客户端（Claude Code / Codex）
 │
 ├─ MCP：业务软件进程（例如 gluesight）
 │    ├─ app_* / teach_*   业务工具
 │    └─ plc_*             ly-plc-tools 提供，使用业务软件里正在运行的那个 PlcEngine
 │         宿主注入：安全目标、确认对话框、审计、当前 cycle 上下文
 │
 ├─ MCP：LyFlow（独立 server，flow 工具）
 │
 └─ MCP：工程适配器（独立仓库，.NET / TIA Openness；第 10 节）

开发台架 / CI：
  ly-plc-mcp（独立程序，stdio）── 自带 PlcEngine ── PLCSIM Advanced / 真机 / ly-plc-sim
```

两个原则：
- **PLC 工具放进业务软件的 MCP server。** PLC 状态和业务强绑定，PLC 连接也只能有一条。
- **代码不并入业务软件。** ly-plc 只提供工具集和策略，由宿主合并；多个业务软件共用这一份实现。

AI 同时连接业务软件和 LyFlow 两个 server，两者靠关联 ID（第 8.4 节）串起来。

## 4. 仓库结构

改成 Cargo workspace。核心库不引入 rmcp、YAML 等依赖。

```
crates/ly-plc            核心库：现有代码；新增日志 actor 列、交互记录表，后期加 CPU 状态和诊断读取
crates/ly-plc-contract   接口约定：YAML 解析、静态检查、地址布局、各类生成器、通道模式的状态机
crates/ly-plc-sim        协议服务端（先做 S7，由 tests/support 正式化）+ 由约定驱动的 PLC 角色 + 故障注入
crates/ly-plc-scenario   场景描述与执行器（扮演 PLC / 扮演上位机 / 旁观）
crates/ly-plc-tools      与传输方式无关的工具层 + 安全策略 + 宿主接口；可选 feature rmcp 提供适配
crates/ly-plc-mcp        独立程序：stdio MCP；附带 gen 子命令，用于生成点位配置和 SCL
contracts/               约定文件示例，包括 gluesight-v9.yaml
docs/design/             设计文档
AGENTS.md                AI 修改本仓库时必须遵守的规则
```

`AGENTS.md` 先把散在 README 里的关键规则写清楚：
- 驱动锁必须串行；
- 遇到链路类错误要立即断开连接；
- `poll_count` 的含义；
- 单个点位的区域不拆分；
- PDU 容量限制。

## 5. 接口约定

### 5.1 三层模型

| 层 | 内容 | 写法 | 变化频率 |
| --- | --- | --- | --- |
| 信号 | 变量：类型、**写入方**、枚举含义、单位、范围、地址 | 声明式 | 低 |
| 通道 | 选一种标准握手模式，绑定到具体信号，配上时序参数 | 声明式 | 低 |
| 场景 | 业务流程、期望结果、故障注入 | 固定几个动词的声明式步骤；复杂时改写 Rust 测试 | 高 |

一份约定对应一个 PLC 连接上的一组交互。约定本身与品牌无关：地址字段按协议解析，S7 之外的协议以后再扩展。

### 5.2 信号

> P1 已在 `crates/ly-plc-contract` 实现解析、静态检查与点位配置生成；键名与 ly-plc 的 JSON 配置一致，用 camelCase。完整示例见 [`contracts/gluesight-v9.yaml`](../../contracts/gluesight-v9.yaml)。

```yaml
signals:
  partSeq:  { type: i32, writer: plc, offset: DBD8, none: 0, label: 件序号 }
  resultCode:
    type: i16
    writer: pc
    offset: DBW12
    label: 结果码
    enum: { 0: none, 1: ok, 2: localOutOfTolerance, 11..=14: ng, 90: error }
  sn:       { type: string, len: 50, writer: plc, address: DB4.DBB16.50 }
```

- `type` 与点位配置的 `dataType` 取值相同。
- `writer` 只能是 `plc` 或 `pc`，**每个信号有且只有一个写入方**。生成的点位配置中，`writer: plc` 的信号是只读点位，`writer: pc` 的是读写点位。
- `enum` 只用于整数类型，键可以是单个值或闭区间 `a..=b`，名字是标识符。工具层输出值时同时给出名字（`plc_read` 的 `name` 字段，`plc_trace` 里写成 `resultCode 0(none) → 12(ng)`）。
- `none` 表示"空"的取值。序号类信号用它区分"没有请求"。`range` 是整数闭区间。
- `string` / `smartString` / `bytes` 必须写 `len`，并与地址里的长度一致。
- 生成点位用到的字段：`label`（点位名称，缺省为信号名）、`description`、`wordOrder`、`poll`（缺省 `true`）、`log`（是否记录值变化，缺省时心跳信号为 `false`，其余为 `true`）。另有 `unit` 只作说明。
- 点位 ID 由顶层的 `points.id` 模板生成，例如 `p_{signal}`，缺省为信号名；点位的 `tags` 固定为 `[信号名]`。
- 连接参数写在顶层 `connection`，格式与点位配置的 `connection` 相同。它是缺省的部署参数，宿主可以覆盖。

### 5.3 地址：显式地址、数据区偏移与自动布局

- **显式地址**：信号写 `address`，例如 `DB4.DBW0`，用于沿用已有的 PLC 程序。
- **数据区偏移（仅 S7）**：信号写 `offset`，例如 `DBW0`，地址由写入方的数据区拼出：

  ```yaml
  layout:
    plc: { db: 4 }
    pc:  { db: 2 }
  ```

  协议 9 用这种写法：gluesight 允许在界面上改 DB 号，改 `layout` 就能整体搬动。
- **自动布局（P4）**：信号不写地址，按写入方分到 `layout` 指定的 DB，按声明顺序排列，遵守 S7 的对齐规则：
  - 字和双字从偶数字节开始；
  - Bool 型按位打包；
  - STRING 从偶数字节开始，长度为 2 + n。

  "每个 DB 只有一个写入方"本身就是推荐做法，协议 9 也是这么分区的。P1 遇到未写地址的信号会报错。

**地址冻结（P4）：** 自动布局的结果写进同目录下的 `<name>.lock.yaml`，记录每个信号的绝对地址，提交到仓库。之后：
- 新增的信号只能追加，已有信号的地址保持不变；
- 删除或改变类型属于不兼容变更，必须提升 `version`；
- 静态检查会对比 lock 文件，发现地址漂移就报错。

### 5.4 通道模式

一共五种模式。P1 只解析和检查；P2 实现了旁观者（`ly-plc-contract` 的 `monitor`，见第 6 节）；P3 起实现发起方和应答方。

#### `request`：带序号的请求/应答（推荐的默认握手）

每个通道都必须写 `pattern`，没有缺省模式；新设计的交互优先用 `request`。

**最简形式**（新设计推荐的写法）：

```yaml
inspect:
  pattern: request
  initiator: plc
  seq: reqSeq            # 发起方写：先写参数，最后写 seq
  request: [recipe, slot]
  response: [result, score]
  ack: ackSeq            # 应答方写：先写结果，最后写 ack=seq
  timeouts: { response: 3s }   # 从 seq 发布到 ack==seq 的最长时间
```

**完整参数：**

| 参数 | 含义 | 默认 |
| --- | --- | --- |
| `initiator` | `plc` 或 `pc` | 必填 |
| `seq` | 发起方写的序号信号，整数类型 | 必填 |
| `seqRule` | `{ start: 1, wrapTo: 1, step: any \| increment }`；`any` 表示只看是否变化，不要求递增。`start`、`wrapTo` 须在 seq 的取值范围（`range`，缺省为类型范围）内，且不等于 `none`；`increment` 时 `none` 不能落在递增经过的区间里 | `any` |
| `request` | 请求字段，由发起方写，必须写在 `seq` 之前（旁观时按时间戳校验） | `[]` |
| `active` | 可选的"处理中"电平信号（bool），由发起方写，在 `seq` 之后置 1 | 无 |
| `accept` | 何时算"已收到"：`seqChange`、`activeRise`，或两者任一（`seqChange \| activeRise`） | 有 `active` 时为后者，否则为前者 |
| `stableReads` | 连续几次轮询内容一致才确认收到（去抖，属于读取策略），至少 1 | 1 |
| `acceptAck` | 可选，应答方回写"已收到"所用的信号，规则同 `ack` | 无 |
| `respondAfter` | `accept`（收到就可以应答），或 `activeFall`（必须等电平回落） | `accept` |
| `response` | 应答字段，由应答方写，必须写在 `ack` 之前 | `[]` |
| `ack` | 应答方写的回显序号信号：类型同 seq，取值范围能装下全部有效序号，`none` 不能是有效序号（否则清除后与应答无法区分） | 必填 |
| `ackClear` | `none`，或 `onCollision`：新请求到达时 ack 恰好等于新序号，应答方先把 ack 写成 `none`（ack 信号必须写 `none`） | `none` |
| `onSeqChangeWhileActive` | `lost`：处理中序号变化，本次记为丢失，不应答 | `lost` |
| `verifyWrites` | 应答方每次写入后读回确认（对应 `write_point_verified` 或 `poll_now`） | `false` |
| `timeouts` | `{ response: 应答期限, activeMax: 电平保持上限, accept: 确认收到的期限 }`；都必须大于 0；`response` 未写或为 `~` 时报"待定"警告；`activeMax` 需要 `active` | 无 |
| `decline` | `allowed`：应答方可以不应答（不就绪时跳过），由发起方超时处理；或 `forbidden` | `allowed` |

时长写成毫秒整数，或带单位 `ms` / `s` / `min` / `h` 的字符串；换算成毫秒溢出时报解析错误。

通道用到的信号（包括 `state` 观察的信号）都必须参与轮询（不能 `poll: false`），旁观者靠周期读数判断。

#### `heartbeat`：双方各自维护的心跳计数

```yaml
heartbeat:
  pattern: heartbeat
  plc: { signal: plcHeartbeat, timeout: 3s }
  pc:  { signal: pcHeartbeat, period: 500ms }   # 生成点位配置的 heartbeat，由引擎翻转
```

两侧至少写一侧，信号为整数类型。整个约定最多一个 PC 侧心跳（引擎只支持一个心跳点位）。引擎在每轮轮询时才检查是否该翻转，所以 `period` 不能小于轮询周期；PLC 侧的 `timeout` 必须大于轮询周期。

#### `version`：接口版本校验

```yaml
version: { pattern: version, plc: plcVersion, pc: pcVersion }
```

双方各自写一个版本号，也可以只写一侧（只校验那一侧）。信号为整数类型，`version` 要在信号的 `range`（缺省为类型范围）内。连接后校验写了的各侧都等于 `contract.version`，不一致时整个约定进入"未就绪"状态。

#### `hold`：常驻输出

```yaml
mode: { pattern: hold, by: pc, signals: [pcVersion, pcMode] }
```

由 `by` 一方（缺省 `pc`）持续保持这些信号。发现被改动（比如 PLC 重启后被清零）就重写，并对重写日志限频。`hold` 不能包含 `request` / `heartbeat` 负责写的信号（会覆盖应答序号或心跳）；与 `version` 共用信号可以，协议 9 的 `pcVersion` 就是这样。

#### `state`：枚举状态字

```yaml
status: { pattern: state, signal: plcState, transitions: { idle: [running], running: [idle, fault], fault: [idle] } }
```

信号必须有至少一个枚举值，转换表里只能用它的枚举名。`state` 只观察，不占用信号。旁观时出现非法转换会被标记出来。

### 5.5 约束表达式

用于跨字段的校验和写入前置条件，只支持很小的一套语法（自己实现，没有引入表达式库）：
- 比较：`== != < <= > >=`；逻辑：`&& || !`；括号。
- 优先级从高到低：比较、`!`、`&&`、`||`。`!` 作用于其后的整个比较：`!seq == 1` 即 `!(seq == 1)`。
- 操作数：信号名、枚举名、`true` / `false`、整数（`-3`，超出 i64 报错）、小数（`0.5`、`-1.25`，小数点两侧都要有数字，不支持 `.5`、`1.`、指数）、字符串（单引号或双引号括起，不支持转义，所以不能同时含两种引号）。
- `!` 与括号的嵌套不超过 32 层。
- `true`、`false` 是关键字，不能用作信号名或枚举名。

不支持函数、变量赋值和循环。

```yaml
constraints:
  - "resultCode == error || faultCode == 0"
```

名字先当信号名。与带枚举的信号比较时，不是信号名的名字当作对面信号的枚举名（落在该名字的任一区间内即相等）；同时是两者时报歧义。枚举名和布尔值只能用 `==` / `!=`；两侧类型必须一致；bool 信号可以单独作为条件。

求值：整数之间按精确值比较，整数与小数按浮点比较；信号读数的类型与信号类型不符（比如整数信号读到小数、读到 NaN）时返回错误，不会当作条件成立或不成立。

用在三个地方：旁观时逐条校验、扮演角色时拒绝发出违规写入、安全策略的前置条件（第 9 节）。

### 5.6 静态检查

P1 已实现（`Contract::check`，结果分错误和警告，带出错位置如 `channels.part.ack`）：
- 信号名、通道名、枚举名是标识符且不是 `true` / `false`；`points.id` 模板包含 `{signal}`。
- 解析阶段：未知字段（包括 `connection` 及其子配置里写错的键名）、重复的键、无法识别的时长直接报错。
- 每个信号有地址（`address` 与 `offset` 二选一）；地址能被协议解析；PC 写的信号所在区域可写；`len` 与地址一致。
- 地址不重叠（同一字节里的不同 S7 位不算重叠）；Modbus / MC 的同一个字里，不同写入方各写一位也算冲突（写位要读改写整个字，会覆盖对方在两步之间的更新）。
- `len` 在类型允许的范围内（STRING 1–254，bytes 1–256）。
- `enum`、`range`、`none` 只用于整数类型且在类型范围内；枚举区间不重叠。
- 通道引用的信号存在、参与轮询，读写方向与信号的 `writer` 一致，类型符合模式要求；`seq`、`ack`、`active`、请求和应答字段、心跳信号只能属于一个通道，`hold` 不能重写它们。
- 序号与哨兵：`ack` / `acceptAck` 的范围装得下全部有效序号，它们的 `none` 不是有效序号；递增序号不经过 `none`。
- 时序：各时长大于 0；心跳与轮询周期的关系（见 5.4）。
- 各模式参数之间的依赖（见 5.4）。
- 约束表达式能解析，引用的信号和枚举名存在，类型一致。
- 最后用生成的点位配置跑一遍 `PlcConfig::validate`（PDU 容量、轮询周期等）。

计划中：
- 不允许脉冲信号（需要在约定里标出信号是电平还是脉冲，P3 起结合扮演角色实现）。
- 和 lock 文件一致；不兼容的变更必须提升 `version`（P4）。

### 5.7 生成的产物

| 产物 | 用途 | 阶段 |
| --- | --- | --- |
| 点位配置（`PlcConfig`） | 上位机直接加载。协议 9 的生成结果与 `s7_phase1_config` 完全相同，有对照测试 | P1 已完成 |
| SCL 源码：每个写入方一个 UDT，加上 DB 声明 | 通过 Openness 导入 TIA 工程（第 10 节） | P4 |
| SCL 握手 FB 模板（可选） | 应答方或发起方的标准实现，PLC 工程师在此基础上补业务逻辑 | P4 |
| 通道运行时 API | 业务软件直接调用，例如 `channel("part").serve(\|req\| ...)`，不用再手写握手 | P3 / P5 |
| 人能读的接口表（Markdown） | 与 PLC 工程师评审，替代现在手写的协议说明 | 待排期 |

`cargo run -p ly-plc-contract --example contract -- <约定文件>` 打印检查结果和生成的点位配置。

### 5.8 示例：gluesight 协议 9

完整文件：[`contracts/gluesight-v9.yaml`](../../contracts/gluesight-v9.yaml)。核心的 `part` 通道：

```yaml
part:
  pattern: request
  initiator: plc
  seq: partSeq
  seqRule: { start: 1, wrapTo: 1, step: any }
  request: [productCode, sn]
  active: inspecting
  accept: seqChange | activeRise
  stableReads: 2
  respondAfter: activeFall
  response: [resultCode, faultCode, snEcho]
  ack: resultSeq
  ackClear: onCollision
  onSeqChangeWhileActive: lost
  verifyWrites: true
  decline: allowed
  timeouts:
    activeMax: 20min
    response: ~        # 待确认：PLC 程序中的 resultTimeoutMs
```

检查结果只有一条警告：`channels.part.timeouts.response` 应答期限待定。

**用约定的视角看协议 9 暴露出的问题。** 这些不是要立刻修改的地方，而是将来出协议 10 时的输入：
- 没有 `acceptAck`：PLC 无法区分"PC 跳过了这一件"和"PC 处理得慢"，只能等超时。
- `ackClear` 是 PC 单方面清零，PLC 不确认。
- 机械臂与 PLC 之间的 PartArrived、PartDone 脉冲和 Line0 门控不属于 PC–PLC 约定的范围。以后可以加一个 `external:` 段记录它们作为文档，但不生成点位，也不参与校验（尚未实现）。

## 6. 三种运行方式

同一份约定，三种执行方式：

| 方式 | 执行方扮演 | 对面 | 典型用途 |
| --- | --- | --- | --- |
| 扮演 PLC | `ly-plc-sim` 起 S7 服务端，按约定扮演 PLC | 真实业务软件，只需要改 IP 和端口 | 没有 PLC 时验证上位机；故障注入 |
| 扮演上位机 | `PlcEngine` 加上通道的发起方或应答方状态机 | PLCSIM Advanced 或真机 | 验证 PLC 程序；下载程序后验收 |
| 旁观 | 不写入，只读 | 真实双方 | 现场运行时对照约定，指出是哪一步出错 |

**交互记录：** 引擎在旁观或参与时，把每次 `request` 交互单独记成一条记录，写入日志库的 `plc_transaction` 表（P2 已实现旁观）：
- 通道、序号、连接轮次（`session`）；
- 各阶段时间戳：`published`（首次读到新序号）、`accepted`（确认收到）、`activeRise`、`activeFall`、`ackCleared`（撞号后 ack 清成 `none`）、`acked`；
- 结果（`monitor::outcome`）：`completed`、`violation`（回显了，但过程中违反约定）、`timeout`、`lost`、`skipped`、`interrupted`（链路中断或序号复位）；
- 请求字段取发布时的值，应答字段取回显 ack 那一轮的值；
- 关联上下文：宿主调用 `ContractWatch::correlate(通道, 序号, cycle_id)` 提供，在交互结束前调用即可。

排查问题时直接给出结论，例如：`part#1234：等待 resultSeq==1234 超时（5.0s），resultSeq 停在 1233；inspecting 回落后 3.2s 内没有应答`。

**旁观的实现**（`ly-plc-contract::monitor`）：
- 引擎每轮轮询读完后，在持有驱动锁期间把本轮全部读数交给观察者（`PlcEngine::add_observer`），所以旁观者按轮询顺序看到每一轮，不会与写入交错；嵌在业务软件里时，看到的正是业务软件自己的那份读数。观察者 panic 时被摘下并记错误日志，不影响轮询；`ContractWatch` 在锁内只推进内存状态、投递日志，不调用宿主代码。
- 旁观者不读系统时钟，所有时间（含它写的日志）取轮询时间，超时也只在轮询时判断。两轮之间的先后无法分辨：同一轮里同时看到的变化按对被观察方有利的顺序解释；期限只在上一轮也已超出时才算违反，回显第一次被读到时已过应答期限的，记为完成并注明"无法确定是否超时"。
- `request`：
  - 新请求是序号变化，或同一序号在上一件结束（或已有过上升沿）后 `active` 再次上升（`accept` 含 `activeRise` 时）；连续 `stableReads` 轮一致（连同请求字段）才确认，只出现一轮的毛刺不算，中间读失败要重新数。
  - 确认之前：`active` 回落算进行中的那一件，上升算新请求；ack 等于新序号（撞号）以及随后清成 `none` 都记在新请求上。
  - 处理中（上一轮和这一轮 `active` 都为 1）序号变化，上一件记 `lost`；没有应答就出现新请求，上一件记 `skipped`（`decline: forbidden` 时另记违反约定）；序号复位成 `none` 记 `interrupted`。撞号且 `ackClear: onCollision` 时，ack 先清成 `none` 再回显才算应答。
  - 会标记：电平回落前应答（`respondAfter: activeFall`，按该件自己的上升、回落判断）、请求字段在发布后改变（电平为 1 时直接算；回落后的改变可能是在预写下一件，交互以回显或超时结束时才算）、ack 写成别的序号、递增序号跳号、确认收到超时、电平保持超过 `activeMax`、应答时约束不成立。超时结束之后才回显的，另记一条"超时之后才应答"日志。
- 旁观开始（含重连后）时序号已发布但 ack 不等于它的，按进行中的交互接着看，记录里注明发布时间不准；`respondAfter: activeFall` 且 `ackClear: onCollision` 时，ack 等于序号而电平仍为 1，按撞号的新件接着看（电平为 1 时不可能已经应答）。
- `heartbeat`：PLC 侧超过 `timeout` 不变、上位机侧超过 3 倍 `period`（至少 `period` 加两个轮询周期）不变即判为停止，恢复时再记一条；读到值后要见到一次变化才算在跳，读失败后同样要重新确认。`version`：与 `contract.version` 不一致时记日志。`state`：不在枚举里的值（包括旁观开始的第一个读数）、转换表之外的转换记日志。`hold`：P2 只在状态里报告当前值。
- 约束：引用了某个 `request` 通道应答字段的，只在回显那一轮判断（应答方逐个字段写入，写的过程中可能暂时不成立），不成立时这次交互算违反约定并记日志；其余约束连续两轮不成立才记日志（读失败中断计数），恢复时再记一条。
- 就绪：连着 PLC、写了的各侧版本读得到且一致、心跳都确认在变化；`MonitorStatus.reasons` 列出不就绪的原因。

**ly-plc-sim** 合并 `tests/support` 的 S7 服务端和 gluesight production-simulator 里服务端部分的能力：
- 记录读写请求；
- 拒绝 COTP 连接、只收不回、主动断开、写入后改回原值；
- 心跳停止、版本号错误。

gluesight 的模拟器以后只保留相机图像流和机械臂节拍，PLC 部分改用 ly-plc-sim。

## 7. 场景

```yaml
scenario: part_lost_then_ok
contract: gluesight-v9.yaml
play: plc
steps:
  - wait: ready                       # version 与 heartbeat 通道就绪
  - call: part { productCode: 3, sn: "SN0001" }
    active_for: 4s
    change_seq_while_active: true     # 故障注入：处理中改序号
    expect: lost
  - call: part { productCode: 3, sn: "SN0002" }
    active_for: 4s
    expect: { resultCode: ok, faultCode: 0, snEcho: "SN0002" }
    within: 5s
  - fault: drop_link
  - wait: ready
    within: 10s
```

- 动词只有五个：`wait`、`call`、`set`、`expect`、`fault`。`call` 按扮演的角色执行对应通道的发起方逻辑。
- 涉及相机、算法等 PLC 之外的条件（比如结果必须是 OK 就需要有合格的图像）时，由宿主提供钩子。gluesight 可以把自己的模拟器接进来。ly-plc 只负责 PLC 这一侧。
- 逻辑一旦复杂（循环、按条件分支），就改写成 Rust 集成测试，调用同一套 API。不自己维护一门通用脚本语言。

## 8. MCP 工具层

### 8.1 与传输方式无关的接口

gluesight 用手写的 JSON-RPC，lyFlow 用 rmcp，所以工具层不能绑定任何一种 MCP 实现。

```rust
pub struct ToolSpec { pub name: &'static str, pub description: &'static str, pub input_schema: Value, pub effect: Effect }
pub enum Effect { ReadOnly, Writes { destructive: bool, idempotent: bool } }

pub trait PlcHost: Send + Sync {
    fn engine(&self) -> Arc<PlcEngine>;
    fn contract(&self) -> Option<Arc<Contract>> { None }
    fn watch(&self) -> Option<Arc<ContractWatch>> { None }   // 旁观者：通道状态与交互记录
    fn target(&self) -> Target;                              // Sim | Bench | Live
    // P3 加入：async fn confirm(&self, action: &WriteAction) -> bool;（由人在 AI 之外确认，例如弹窗）、fn audit(...)
}

pub struct PlcTools<H: PlcHost> { /* host；P3 加 policy */ }
impl<H: PlcHost> PlcTools<H> {
    pub fn specs(&self) -> Vec<ToolSpec>;
    pub async fn call(&self, name: &str, args: Value, actor: &Actor) -> Result<ToolOutcome, ToolError>;
}
```

P2 已实现（`crates/ly-plc-tools`）。交互记录的关联上下文不经 `PlcHost`，由宿主调用 `ContractWatch::correlate` 提供（见 8.4）。

- `Effect` 沿用 lyFlow 的模型，映射成 MCP annotations（readOnlyHint、destructiveHint、idempotentHint）。
- 参数结构统一使用 `deny_unknown_fields`，schema 由 schemars 生成。
- 返回值是 JSON 文本，同时附带同一份 structuredContent。业务失败用 `isError: true` 加 `{error, kind, ...}` 表示，其中 `kind` 来自 `PlcError` 的分类，或工具层自己的分类（`noContract`、`notFound`、`logbook`）；只有参数错误（含不存在的信号名）和未知工具才返回协议级错误（`ToolError`）。
- 时间一律是 Unix 毫秒；`plc_trace` 的事件另带相对交互开始的偏移（`+1.234s`），窗口和日志另带 UTC 时间文本。

### 8.2 工具清单（控制在 10 个左右）

| 工具 | 作用 | Effect |
| --- | --- | --- |
| `plc_status` | 连接状态、重拨统计、约定是否就绪（版本、心跳）、各通道当前状态 | 只读（P2） |
| `plc_contract` | 约定摘要：信号、枚举、通道、约束 | 只读（P2） |
| `plc_read` | 读信号或点位：可以读缓存，也可以 `now` 读最新值；枚举值同时给出名字 | 只读（P2） |
| `plc_trace` | 按时间窗口，或按 `通道#序号`，返回紧凑格式的时间线（值变化、写入、阶段、连接与约定问题） | 只读（P2） |
| `plc_transactions` | 最近的交互记录及结果，可以按通道、序号、关联上下文、结果筛选，例如只看超时 | 只读（P2） |
| `plc_logs` | 日志库查询（对应 `LogQuery`，信号名可代替点位 ID） | 只读（P2） |
| `plc_write` | 写约定之外的点位，或写不受通道管理的信号；受策略限制 | 写 |
| `plc_call` | 以某个角色发起一次通道交互；只在 Sim 和 Bench 目标上开放 | 写 |
| `plc_scenario_run` | 以指定方式运行场景，返回逐步结果 | 写 |

**收窄范围：**
- 被通道管理的信号（`seq`、`ack`、`active`、应答字段）不允许用 `plc_write` 直接写。gluesight 现在已经禁止手动写握手点位（`plc.rs:235`），这里在工具层保持同样的规则。
- 工具名统一加 `plc_` 前缀，与宿主的 `teach_` 等工具并列。

### 8.3 嵌入方式

- **rmcp 宿主**（ly-desktop-template、marksight，以及将来的 gluesight）：开启 `ly-plc-tools` 的 `rmcp` feature（尚未实现，第一个 rmcp 宿主接入时加），把 `ToolSpec` 转成 rmcp 的 `Tool`，宿主在 `call_tool` 里把 `plc_` 前缀的调用分派给 `PlcTools::call`。
- **gluesight**：已确定逐步统一到 rmcp，之后走 rmcp 宿主这条路径。迁移完成前，可以先在现有的手写 server 里接入：`tools/list` 追加 `specs()`，`match name` 加一个 `plc_` 前缀的分支。这只是过渡做法，不需要为它单独设计。
- **独立程序** `ly-plc-mcp`：通过 stdio 运行，自己创建 `PlcEngine`，`Target` 由命令行参数指定，**默认 `Live` 且只读**。

### 8.4 关联 ID

- 交互 ID：`{通道}#{序号}`，例如 `part#1234`。序号会回绕、会随 PLC 重启重置，所以日志库里由（通道、序号、开始时间）唯一确定一条交互。
- 宿主在交互结束前调用 `ContractWatch::correlate("part", 1234, cycle_id)`，把交互 ID 和自己的 `cycle_id` 关联起来，写进交互记录的 `context`，可以用 `plc_transactions` 的 `context` 参数反查。旁观者不调用宿主代码（它在驱动锁内运行），所以由宿主主动推送，而不是回调。
- **需要在 gluesight 侧配合修改：** 调用 LyFlow 时，`run_id` 或 label 要带上 `cycle_id`。现在是 `{label}-{pid}-{自增}`，无法反查是哪个工件。改完之后，AI 可以用一个 `cycle_id` 同时在两个 MCP server 上查到 PLC 时间线、业务日志和算法运行记录。

## 9. 安全

原则：**限制在库里执行，不依赖提示词，也不只依赖 AI 客户端的确认。**

| 目标 | 只读工具 | `plc_call` / 场景 | `plc_write`（不受通道管理的信号） | `plc_write`（受通道管理的信号） |
| --- | --- | --- | --- | --- |
| Sim（ly-plc-sim） | 允许 | 允许 | 允许 | 允许（用于故障注入） |
| Bench（PLCSIM 或台架真机） | 允许 | 经人确认后允许 | 经人确认后允许 | 禁止 |
| Live（现场运行中的设备） | 允许 | 禁止 | 白名单 + 经人确认 | 禁止 |

- `Target` 由宿主声明（宿主知道自己连的是模拟器还是现场），不能由 AI 传参指定。
- 白名单写在约定或宿主配置里，可以限定：值的范围和枚举、写入频率、前置条件。前置条件用约束表达式，例如 `pcMode == maintenance`。
- 所有写入都支持 `dry_run`：只返回会写哪些地址、写什么值、是否满足策略，不实际发送。
- 审计：日志库新增 `actor` 列，取值为 `app`、`user`、`agent:<客户端名>`；MCP 发起的写入还要记录工具名和参数。旧日志库打开时自动补列，做法和之前补 `context` 列相同。

## 10. 程序下载（目标 2）

- **独立仓库实现工程适配器**（C#，基于 TIA Openness），同样以 MCP server 的形式提供给 AI，至少包括：
  - 导入 SCL 源码；
  - 编译并返回诊断信息；
  - 下载前自动备份（上传当前程序或导出工程归档）；
  - 下载；
  - 对比在线和离线程序；
  - CPU 切换 RUN/STOP。
  - Openness 的版本、授权要求，以及下载功能具体用哪个接口，需要实测确认。
- **本仓库负责的部分：**
  - 从约定生成 SCL 源码（第 5.7 节），作为 PLC 侧的输入；
  - `ly-plc` 补充读取 CPU 状态和诊断缓冲区（S7 通过 SZL 读取），下载后用来判断 CPU 是否进入 RUN、有没有报错；
  - 下载完成后，自动以"扮演上位机"的方式运行验收场景。
- **安全：** 下载会让 CPU 停机，风险远高于写一个点位。
  - 每次下载都必须由人在 AI 之外确认，不允许配置成自动执行；
  - 确认前必须完成备份；
  - 确认设备处于安全状态，可以用约束表达式检查信号；
  - 验收失败时提示回滚到备份的程序。
  - 这些限制在工程适配器里执行。

## 11. 分期与验收

| 阶段 | 内容 | 验收标准 |
| --- | --- | --- |
| P0 | workspace 改造；`AGENTS.md`；日志库加 `actor` 列 | 现有测试全部通过；对外 API 只新增 `actor` 相关内容（`LogEntry` / `LogQuery` 加字段属于破坏性变更，见 CHANGELOG 0.5.0） |
| P1 | `ly-plc-contract`：解析、静态检查、显式地址与数据区偏移、点位配置生成器、约束表达式；写出 `contracts/gluesight-v9.yaml` | 生成的配置与 gluesight `s7_phase1_config` 完全一致（含改 DB 号） |
| P2 | 通道状态机的旁观角色 + `transactions` 表；`ly-plc-tools` 的只读工具；嵌入 gluesight | AI 在 gluesight 里能查状态、看时间线、按 `part#n` 定位问题。本仓库部分已完成（轮询观察者、`plc_transaction` 表、`monitor`、`ly-plc-tools`）；嵌入 gluesight 待在 gluesight 仓库进行 |
| P3 | `ly-plc-sim`；发起方和应答方状态机；场景执行器；写类工具与安全策略 | 用场景扮演 PLC 测试 gluesight，覆盖丢件、撞号、断线、心跳停止 |
| P4 | 自动布局与 lock 文件；SCL 生成；读取 CPU 状态和诊断；与工程适配器联调 | 从约定出发，在 PLCSIM Advanced 上完成导入 → 编译 → 下载 → 验收场景全部通过 |
| P5（可选） | gluesight 改用通道运行时 API 替换 `handshake.rs` 里的握手逻辑 | 行为与协议 9 一致，现有测试通过 |

## 12. 待定问题

1. 协议 9 中 PLC 侧的应答超时（`resultTimeoutMs`）具体是多少，需要和 PLC 程序核对。
2. ~~gluesight 的 MCP 是否迁移到 rmcp~~：已确定逐步统一到 rmcp（第 8.3 节）。
3. 是否把 `acceptAck` 纳入协议 10，解决"跳过"和"处理慢"无法区分的问题。
4. ~~约束表达式用现成库还是自己写~~：P1 自己实现（见 5.5），因为需要按约定解析枚举名并给出中文错误。
5. 关联 ID 的格式，以及 LyFlow 侧怎么记录宿主传来的 `cycle_id`：用 label 还是单独的 metadata 字段。
6. 本机 TIA Portal 和 Openness 的版本与授权情况；PLCSIM Advanced 是否可用。
