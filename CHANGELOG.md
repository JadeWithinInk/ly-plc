# 变更记录

## 0.5.1

### 修复

- 值变化、边沿和点位读取错误日志使用该轮轮询的采样时间，修复跨毫秒时交互阶段在 `plc_trace` 中排到对应点位变化之前的问题。

## 0.5.0

### 新增

- `PlcEngine::with_actor(Actor)` 返回 `ActorScope`，提供 `write_point` / `write_point_verified`，经它写入的日志（含读回不一致的警告）带操作来源 `actor`：`app`、`user`、`agent:<客户端>`。直接调用 `PlcEngine` 上的方法不带。
- `LogQuery.actor` 按操作来源精确查询，`agent` 匹配全部 AI 客户端（`agent:` 开头，区分大小写）。
- 轮询观察者：`PlcEngine::add_observer` / `remove_observer`，每轮轮询（含 `poll_now`）读完后在持有驱动锁期间收到 `Observation::Poll(PollFrame)`（本轮全部读数、连接轮次 `session`、`poll_count`），连接结束时收到一次 `Observation::LinkDown`。观察者 panic 时被摘下并记一条错误日志，轮询照常进行。
- 交互记录：日志库新增 `plc_transaction` 表，`Logbook::record_transaction(TransactionRecord)` 写入、`query_transactions(&TransactionQuery)` 按时间、通道、序号、关联上下文、结果查询。与日志共用写入线程、分开提交，一边写入失败不连累另一边。打开旧库时自动建表；保留天数同日志。
- `Category::Contract`（`contract`）：对照接口约定发现的问题。

### 行为变化

- `disconnect()` 可以重复调用：上一次调用在等待驱动锁时被取消（任务已停、连接还在），再调用一次会把清理做完。此前第二次调用直接返回，状态停在已连接。
- `apply_config` 换连接时在驱动锁内换配置并摘下旧连接，取消只会发生在改动之前或关闭旧连接时。

### 修复

- 按需读、写入遇到链路类错误时，在断开连接的同时清掉日志关联上下文。此前要等轮询任务处理掉线才清，这期间的写入（返回 `Offline`）日志仍带掉线前的上下文，会被归到旧工件下。
- 打开日志库时在 IMMEDIATE 写事务里建表、补列，多个进程同时打开旧库时不再因重复补列失败。

### 破坏性变更

- `LogEntry` 新增 `actor` 字段、`LogQuery` 新增 `actor` 字段：完整的结构体字面量需要补字段。日志库表 `plc_log` 新增 `actor` 列，打开旧库时自动补列，旧记录为空。
- `Category` 新增变体 `Contract`：对它做穷举 `match` 的代码需要补分支。

### 其他

- 仓库改为 Cargo workspace，库移到 `crates/ly-plc`。以 git 依赖引用的写法不变。

## 0.4.0

### 新增

- `PlcEngine::set_log_context(Some(LogContext { point_id, label }))`：日志关联点位。之后每条日志的 `context` 带上该点位当前值（如 `requestSeq=12`）；值变化日志取同一轮轮询的读数，读失败、不参与轮询或未连接（含 `apply_config` 换连接后还没读到新 PLC）时不附带。
- `LogQuery.context` 按上下文精确查询；关键字搜索也匹配上下文。

### 破坏性变更

- `LogEntry` 新增 `context` 字段、`LogQuery` 新增 `context` 字段：完整的结构体字面量需要补字段（用 `..Default::default()` 的 `LogQuery` 不受影响）。日志库表 `plc_log` 新增 `context` 列，打开旧库时自动补列，旧记录为空。

## 0.3.1

### 新增

- `PlcEngine::poll_now()`：立即轮询一次，读全部轮询点位、发布到缓存并递增 `poll_count`，不等下一个周期；与周期轮询、写入共用驱动锁，不发心跳，不改写 `cycle_ms`（它只记周期轮询的耗时）。未连接返回 `Offline`，链路类错误同 `write_point` 关闭连接交给轮询任务重连。

### 行为变化

- 周期轮询在持有驱动锁期间发布新值并递增 `poll_count`（此前先放锁再发布、计数）。`write_point` 返回后计入的轮询一定读于写入之后，调用方「写后从缓存核对」只需等 `poll_count` 加一，不必再隔两次轮询防止同一轮旧值后发布。

### 修复

- 周期轮询的读取或心跳写遇到链路类错误（含超时）时，在放开驱动锁之前关掉连接。此前连接要等轮询任务随后重新拿锁才关，排在锁后面的 `poll_now` / `read_now` / 写入会先在已超时的连接上发请求，收到上一帧迟到的应答并当成本次结果；现在它们直接得到 `Offline`。

## 0.3.0

### 新增

- `DataType::SmartString`（`"smartString"`，仅 S7）：S7-200 SMART 字符串，首字节为实际长度，没有声明长度字节；地址 `起始字节.最大长度`，区域为最大长度 + 1 字节。与 `string` 仅凭字节无法区分，选错可能静默误读，见 README。

### 行为变化

- S7 点位区域超过配置 `pduSize` 的单帧容量（读 PDU − 18、可写点位 PDU − 28 字节）时 `validate()` 拒绝；协商出的 PDU 更小时，超出的点位读写返回 `Rejected`，不发请求。此前会照常下发，由 PLC 拒绝或断开。

### 破坏性变更

- `DataType` 新增 `SmartString` 变体：穷尽匹配需要补分支。

## 0.2.0

### 新增

- `PlcEngine::read_now(id)`：立即读一个点位（只读它自己的区域，不经过也不更新轮询缓存），与轮询共用驱动锁。
- `PlcEngine::write_point_verified(id, value, VerifyOptions { attempts, delay })`：写 → 等 `delay` → 立即读回 → 比较，不一致重写。返回 `VerifiedWrite { attempts, written, readback }`，失败为 `VerifyError { error, report }`。
- `PlcPoint.poll`（默认 `true`）：为 `false` 时不参与轮询，不进 `values()`、不产生读取错误日志，写入与 `read_now` 照常；不能配 `edge`。
- `DataType::Bytes`（`"bytes"`，仅 S7）：地址 `起始字节.字节数`，值 `PlcValue::Bytes(Vec<u8>)`（JSON 数字数组）。
- `PlcError { Offline, Link, Timeout, Rejected, Invalid, Decode, Mismatch }`（`#[non_exhaustive]`），`is_link()` / `kind()` / `message()`。
- `PlcStatus.dials` / `outage_dials` / `last_dial_error` / `last_error`。
- `DriverError::Timeout`；`PointValue` 的 JSON 增加 `errorKind`。

### 行为变化

- `read_now` / `write_point` 遇到链路类错误（断开、超时、应答帧异常）时立即关闭当前连接，由轮询任务按掉线处理并重连。0.1 会继续使用这条连接，超时后迟到的应答可能被当成下一次请求的应答。

### 破坏性变更

- `PlcEngine::write_point` 返回 `Result<(), PlcError>`（原 `Result<(), String>`）。在返回 `Result<_, String>` 的函数里用 `?` 仍可编译（`impl From<PlcError> for String`）；直接比较 / 返回 `String` 的地方需要 `.map_err(String::from)`。
- `PointValue.error` 是 `Option<PlcError>`（原 `Option<String>`）：`error.as_deref()` 改为 `error.as_ref().map(PlcError::message)`；构造时用具体变体，如 `Some(PlcError::Rejected("..".into()))`。JSON 里 `error` 仍是文本。
- `PlcValue` 新增 `Bytes` 变体；`DataType` 新增 `Bytes` 变体：穷尽匹配需要补分支。
- `PlcPoint` 新增 `poll` 字段、`PlcStatus` 新增四个字段：完整的结构体字面量需要补字段（用 `..Default::default()` 的不受影响）。
- `DriverError` 新增 `Timeout` 变体；`protocol::connect` 与各驱动的 `connect` 返回 `Result<_, DriverError>`（原 `String`）。
