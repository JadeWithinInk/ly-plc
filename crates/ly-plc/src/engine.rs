use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::error::PlcError;
use crate::event::{EdgeEvent, EventSink, PlcEvent};
use crate::logbook::{now_ms, Actor, Category, Level, LogEntry, Logbook};
use crate::model::{Access, DataType, EdgeMode, PlcConfig, PlcPoint, WordOrder};
use crate::plan;
use crate::protocol::{
    self, sim::SimMemory, DriverError, Location, Protocol, Region, RegionData, WriteValue,
};
use crate::value::{self, PlcValue};

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkState {
    Disconnected,
    Connecting,
    Connected,
    Error,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlcStatus {
    pub state: LinkState,
    pub message: String,
    pub since: i64,
    pub last_poll: Option<i64>,
    pub cycle_ms: Option<u64>,
    pub poll_count: u64,
    pub error_count: u64,
    /// `connect()` 以来的拨号总次数（含成功的）。
    pub dials: u64,
    /// 本次掉线以来的拨号次数（含成功的那次）；首次连接时是连上之前的拨号次数。
    /// 链路再次中断时清零，所以恢复之后读到的就是这次恢复用了几次拨号。
    pub outage_dials: u32,
    /// 最近一次拨号失败的原因。连接成功后保留，`connect()` 时清空。
    pub last_dial_error: Option<PlcError>,
    /// 最近一次导致状态变为 `Error` 的错误（拨号失败或已连接后的链路错误）。
    pub last_error: Option<PlcError>,
}

/// 点位在轮询缓存里的值。
///
/// 序列化为 `{"value", "error", "errorKind", "ts"}`：`error` 仍是文本（与 0.1 的 JSON 兼容），
/// `errorKind` 是 [`PlcError::kind`]。
#[derive(Clone, Debug, PartialEq)]
pub struct PointValue {
    pub value: Option<PlcValue>,
    pub error: Option<PlcError>,
    pub ts: i64,
}

impl Serialize for PointValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("PointValue", 4)?;
        s.serialize_field("value", &self.value)?;
        s.serialize_field("error", &self.error.as_ref().map(PlcError::message))?;
        s.serialize_field("errorKind", &self.error.as_ref().map(PlcError::kind))?;
        s.serialize_field("ts", &self.ts)?;
        s.end()
    }
}

/// 日志关联点位：每条日志附带该点位当前值，写成 `标签=值`（如 `requestSeq=12`），见 [`PlcEngine::set_log_context`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogContext {
    pub point_id: String,
    pub label: String,
}

/// 一次轮询（周期轮询或 [`PlcEngine::poll_now`]）读到的全部参与轮询的点位，交给观察者。
#[derive(Clone, Debug)]
pub struct PollFrame {
    /// 连接轮次：每次连上 PLC（含重连）加一，从 1 开始。
    pub session: u64,
    /// 计入这次轮询之后的 [`PlcStatus::poll_count`]。
    pub poll_count: u64,
    pub ts: i64,
    /// 本轮读数，键为点位 ID。值没变的点位也在其中，`ts` 是本轮的时间。
    pub values: HashMap<String, PointValue>,
}

/// 观察者收到的通知，见 [`PlcEngine::add_observer`]。
#[derive(Clone, Debug)]
pub enum Observation {
    Poll(PollFrame),
    /// 连接轮次 `session` 结束：链路出错、手动断开或换连接。
    LinkDown {
        session: u64,
        ts: i64,
    },
}

/// 轮询观察者。在持有驱动锁期间同步调用，必须很快返回，不能阻塞或等待引擎。
pub type Observer = Arc<dyn Fn(&Observation) + Send + Sync>;

/// [`PlcEngine::add_observer`] 返回的编号，用于 [`PlcEngine::remove_observer`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObserverId(u64);

/// [`PlcEngine::write_point_verified`] 的参数：最多写几次，每次写后等多久再读回。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifyOptions {
    pub attempts: u32,
    pub delay: Duration,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self {
            attempts: 3,
            delay: Duration::from_millis(5),
        }
    }
}

/// 一次写后确认的过程记录。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VerifiedWrite {
    /// 已经开始的尝试次数（1 起）。
    pub attempts: u32,
    /// 是否至少有一次写入被 PLC 接受。
    pub written: bool,
    /// 最近一次读回的值。
    pub readback: Option<PlcValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VerifyError {
    pub error: PlcError,
    pub report: VerifiedWrite,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for VerifyError {}

impl From<VerifyError> for PlcError {
    fn from(e: VerifyError) -> Self {
        e.error
    }
}

struct CompiledPoint {
    point: PlcPoint,
    loc: Location,
    order: WordOrder,
}

impl CompiledPoint {
    fn encode(&self, value: &Value) -> Result<WriteValue, PlcError> {
        let len = self.loc.len as usize;
        match self.point.data_type {
            DataType::Bool => value::parse_bool(value).map(WriteValue::Bit),
            DataType::String => value::encode_string(value, len - 2).map(WriteValue::Bytes),
            DataType::SmartString => {
                value::encode_smart_string(value, len - 1).map(WriteValue::Bytes)
            }
            DataType::Bytes => value::encode_bytes(value, len).map(WriteValue::Bytes),
            dt => value::encode(value, dt, self.order).map(WriteValue::Bytes),
        }
        .map_err(PlcError::Invalid)
    }

    /// 只覆盖本点位的读取区域。
    fn region(&self) -> Region {
        Region {
            area: self.loc.area,
            start: self.loc.start,
            count: self.loc.len,
        }
    }

    fn decode(&self, region: &Region, data: &RegionData) -> Result<PlcValue, PlcError> {
        let short = || PlcError::Decode("数据长度不足".into());
        let offset = (self.loc.start - region.start) as usize;
        match data {
            RegionData::Bits(bits) => bits
                .get(offset)
                .map(|b| PlcValue::Bool(*b))
                .ok_or_else(short),
            RegionData::Bytes(bytes) => {
                let ub = self.loc.area.unit.bytes() as usize;
                let start = offset * ub;
                let slice = bytes
                    .get(start..start + self.loc.len as usize * ub)
                    .ok_or_else(short)?;
                match (self.loc.bit, self.point.data_type) {
                    (Some(bit), _) => Ok(PlcValue::Bool(value::decode_bit(
                        slice,
                        self.loc.area.unit,
                        bit,
                    ))),
                    (None, DataType::String) => value::decode_string(slice),
                    (None, DataType::SmartString) => value::decode_smart_string(slice),
                    (None, DataType::Bytes) => Ok(PlcValue::Bytes(slice.to_vec())),
                    (None, dt) => value::decode(slice, dt, self.order),
                }
                .map_err(PlcError::Decode)
            }
        }
    }

    /// 写入 `written` 之后读回应得到的值（按读取的解码路径算，浮点舍入与读取一致）。
    fn expected(&self, written: &WriteValue) -> Result<PlcValue, PlcError> {
        match written {
            WriteValue::Bit(b) => Ok(PlcValue::Bool(*b)),
            WriteValue::Bytes(bytes) => {
                self.decode(&self.region(), &RegionData::Bytes(bytes.clone()))
            }
        }
    }
}

struct Compiled {
    config: PlcConfig,
    points: Vec<CompiledPoint>,
    heartbeat: Option<(usize, Duration)>,
}

impl Compiled {
    fn find(&self, id: &str) -> Result<&CompiledPoint, PlcError> {
        self.points
            .iter()
            .find(|p| p.point.id == id)
            .ok_or_else(|| PlcError::Invalid(format!("点位不存在或地址无效: {id}")))
    }
}

fn compile(config: PlcConfig) -> (Compiled, Vec<String>) {
    let mut errors = Vec::new();
    let mut points = Vec::new();
    let order = protocol::default_order(config.connection.protocol);
    for p in &config.points {
        match protocol::resolve(&config.connection, &p.address, p.data_type) {
            Ok(loc) => points.push(CompiledPoint {
                point: p.clone(),
                loc,
                order: p.word_order.unwrap_or(order),
            }),
            Err(e) => errors.push(format!("点位「{}」已跳过：{e}", p.name)),
        }
    }
    let heartbeat = config
        .heartbeat
        .point_id
        .as_ref()
        .and_then(|id| points.iter().position(|c| &c.point.id == id))
        .map(|i| {
            (
                i,
                Duration::from_millis(config.heartbeat.interval_ms.max(100)),
            )
        });
    (
        Compiled {
            config,
            points,
            heartbeat,
        },
        errors,
    )
}

type Driver = Option<Box<dyn Protocol>>;

/// 链路失败发生在哪个阶段：拨号失败记进 `last_dial_error`；已连接后的失败开始一次新的掉线。
#[derive(Clone, Copy, PartialEq)]
enum Failure {
    Dial,
    Link,
}

struct Shared {
    compiled: RwLock<Arc<Compiled>>,
    status: Mutex<PlcStatus>,
    values: Mutex<HashMap<String, PointValue>>,
    driver: tokio::sync::Mutex<Driver>,
    /// 驱动遇到的链路错误。连接已在出错时关掉，由轮询任务按掉线处理。
    link_fault: Mutex<Option<PlcError>>,
    /// 日志关联点位与它当前的上下文文本（`标签=值`），见 [`PlcEngine::set_log_context`]。
    log_context: Mutex<(Option<LogContext>, Option<String>)>,
    sim: Arc<Mutex<SimMemory>>,
    logbook: Arc<Logbook>,
    sink: EventSink,
    observers: Mutex<(u64, Vec<(ObserverId, Observer)>)>,
    /// 已用过的连接轮次与当前是否连着。
    session: Mutex<(u64, bool)>,
}

pub struct PlcEngine {
    shared: Arc<Shared>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Shared {
    fn log(&self, mut entry: LogEntry) {
        if entry.context.is_none() {
            entry.context = self.log_context.lock().unwrap().1.clone();
        }
        self.logbook.log(entry);
    }

    /// 关联点位的新读数：读失败、不再轮询或掉线时不附带上下文。
    fn refresh_context(&self, values: &HashMap<String, PointValue>) {
        let mut context = self.log_context.lock().unwrap();
        let text = context.0.as_ref().and_then(|point| {
            let read = values.get(&point.point_id)?;
            read.value
                .as_ref()
                .filter(|_| read.error.is_none())
                .map(|v| format!("{}={}", point.label, v.display()))
        });
        context.1 = text;
    }

    fn emit(&self, event: PlcEvent) {
        (self.sink)(event);
    }

    fn has_observers(&self) -> bool {
        !self.observers.lock().unwrap().1.is_empty()
    }

    /// 依次通知观察者。观察者 panic 时摘下它并记一条错误日志，不影响轮询。
    fn notify(&self, observation: &Observation) {
        let observers: Vec<(ObserverId, Observer)> = self.observers.lock().unwrap().1.clone();
        for (id, f) in observers {
            let call = std::panic::AssertUnwindSafe(|| f(observation));
            if std::panic::catch_unwind(call).is_err() {
                self.observers.lock().unwrap().1.retain(|(i, _)| *i != id);
                self.log(LogEntry::new(
                    Level::Error,
                    Category::Error,
                    "轮询观察者出错（panic），已摘下",
                ));
            }
        }
    }

    fn begin_session(&self) {
        let mut s = self.session.lock().unwrap();
        s.0 += 1;
        s.1 = true;
    }

    /// 结束当前连接轮次并通知观察者；没有连着时什么都不做。
    fn end_session(&self) {
        let ended = {
            let mut s = self.session.lock().unwrap();
            std::mem::replace(&mut s.1, false).then_some(s.0)
        };
        if let Some(session) = ended {
            self.notify(&Observation::LinkDown {
                session,
                ts: now_ms(),
            });
        }
    }

    fn update_status(&self, f: impl FnOnce(&mut PlcStatus)) {
        let snapshot = {
            let mut s = self.status.lock().unwrap();
            f(&mut s);
            s.clone()
        };
        self.emit(PlcEvent::Status(snapshot));
    }

    fn set_state(&self, state: LinkState, message: String) {
        self.update_status(|s| {
            if s.state != state {
                s.since = now_ms();
            }
            s.state = state;
            s.message = message;
        });
    }

    fn fail(&self, last_error: &mut Option<String>, error: PlcError, stage: Failure) {
        let message = error.to_string();
        self.update_status(|s| {
            if s.state != LinkState::Error {
                s.since = now_ms();
            }
            s.state = LinkState::Error;
            s.message = message.clone();
            s.error_count += 1;
            match stage {
                Failure::Dial => s.last_dial_error = Some(error.clone()),
                Failure::Link => s.outage_dials = 0,
            }
            s.last_error = Some(error);
        });
        if last_error.as_deref() != Some(message.as_str()) {
            self.log(LogEntry::new(
                Level::Error,
                Category::Connection,
                message.clone(),
            ));
            *last_error = Some(message);
        }
    }

    /// 驱动错误：链路类的在放开驱动锁之前关掉连接（超时后迟到的应答会错位到下一次请求上），
    /// 并清掉日志关联上下文（关联点位的值已不可信），排在锁后面的请求只会看到未连接；留给轮询任务按掉线处理。
    async fn driver_failed(&self, driver: &mut Driver, e: DriverError) -> PlcError {
        let error = PlcError::from(e);
        if error.is_link() {
            let taken = driver.take();
            self.log_context.lock().unwrap().1 = None;
            *self.link_fault.lock().unwrap() = Some(error.clone());
            self.end_session();
            if let Some(mut d) = taken {
                d.close().await;
            }
        }
        error
    }

    fn take_fault_or_offline(&self) -> PlcError {
        self.link_fault
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(PlcError::offline)
    }

    async fn read_point(&self, cp: &CompiledPoint) -> Result<PlcValue, PlcError> {
        let region = cp.region();
        let data = {
            let mut guard = self.driver.lock().await;
            let Some(driver) = guard.as_mut() else {
                return Err(PlcError::offline());
            };
            match driver.read(&region).await {
                Ok(data) => data,
                Err(e) => return Err(self.driver_failed(&mut guard, e).await),
            }
        };
        cp.decode(&region, &data)
    }

    /// 写一个点位并记日志，成功时返回实际写下的编码值。
    async fn write_point(
        &self,
        cp: &CompiledPoint,
        value: &Value,
        actor: Option<&Actor>,
    ) -> Result<WriteValue, PlcError> {
        let result = self.write_encoded(cp, value).await;
        let shown = match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let old = self
            .values
            .lock()
            .unwrap()
            .get(&cp.point.id)
            .and_then(|v| v.value.as_ref().map(|v| v.display()));
        let entry = match &result {
            Ok(_) => LogEntry::new(Level::Info, Category::Write, format!("写入 {shown}")),
            Err(e) => LogEntry::new(
                Level::Error,
                Category::Write,
                format!("写入 {shown} 失败：{e}"),
            ),
        };
        let mut entry = entry
            .point(&cp.point.id, &cp.point.name)
            .values(old, Some(shown));
        if let Some(actor) = actor {
            entry = entry.actor(actor);
        }
        self.log(entry);
        result
    }

    async fn write_encoded(
        &self,
        cp: &CompiledPoint,
        value: &Value,
    ) -> Result<WriteValue, PlcError> {
        if cp.point.access != Access::ReadWrite || !cp.loc.writable {
            return Err(PlcError::Invalid(format!(
                "点位「{}」不可写",
                cp.point.name
            )));
        }
        let encoded = cp.encode(value)?;
        let mut guard = self.driver.lock().await;
        let Some(driver) = guard.as_mut() else {
            return Err(PlcError::offline());
        };
        match driver.write(&cp.loc, &encoded).await {
            Ok(()) => Ok(encoded),
            Err(e) => Err(self.driver_failed(&mut guard, e).await),
        }
    }

    /// 一次轮询。读取、发布新值和计数都在持有驱动锁期间完成，所以写入返回之后才计入的轮询一定读于写入之后。
    ///
    /// `heartbeat` 为 `None` 时是按需轮询（[`PlcEngine::poll_now`]）：不发心跳、不推进模拟器、不记周期耗时。
    /// 链路类错误按 [`driver_failed`](Self::driver_failed) 关掉连接交给轮询任务。
    async fn poll_once(
        &self,
        c: &Compiled,
        heartbeat: Option<&mut (Instant, bool)>,
    ) -> Result<(), PlcError> {
        let started = Instant::now();
        let on_demand = heartbeat.is_none();
        let mut guard = self.driver.lock().await;
        let Some(driver) = guard.as_mut() else {
            return Err(if on_demand {
                PlcError::offline()
            } else {
                self.take_fault_or_offline()
            });
        };
        if !on_demand {
            driver.tick();
        }
        let polled: Vec<usize> = (0..c.points.len())
            .filter(|&i| c.points[i].point.poll)
            .collect();
        let locations: Vec<&Location> = polled.iter().map(|&i| &c.points[i].loc).collect();
        let blocks = plan::plan(&locations, |u| driver.max_region(u));
        let now = now_ms();
        let mut fresh: HashMap<String, PointValue> = HashMap::with_capacity(polled.len());

        for block in &blocks {
            let read = match guard.as_mut() {
                Some(driver) => driver.read(&block.region).await,
                None => return Err(PlcError::offline()),
            };
            let data = match read {
                Ok(d) => Ok(d),
                Err(e) if e.is_link() => return Err(self.driver_failed(&mut guard, e).await),
                Err(e) => Err(PlcError::from(e)),
            };
            for &m in &block.members {
                let cp = &c.points[polled[m]];
                let decoded = match &data {
                    Ok(d) => cp.decode(&block.region, d),
                    Err(e) => Err(e.clone()),
                };
                let pv = match decoded {
                    Ok(v) => PointValue {
                        value: Some(v),
                        error: None,
                        ts: now,
                    },
                    Err(e) => PointValue {
                        value: None,
                        error: Some(e),
                        ts: now,
                    },
                };
                fresh.insert(cp.point.id.clone(), pv);
            }
        }

        if let (Some((i, interval)), Some(heartbeat)) = (c.heartbeat, heartbeat) {
            if heartbeat.0.elapsed() >= interval {
                heartbeat.0 = Instant::now();
                heartbeat.1 = !heartbeat.1;
                let cp = &c.points[i];
                if let (Ok(v), Some(driver)) =
                    (cp.encode(&Value::Bool(heartbeat.1)), guard.as_mut())
                {
                    match driver.write(&cp.loc, &v).await {
                        Err(e) if e.is_link() => {
                            return Err(self.driver_failed(&mut guard, e).await)
                        }
                        _ => {}
                    }
                }
            }
        }

        let frame_values = self.has_observers().then(|| fresh.clone());
        self.apply(c, fresh);
        let mut s = self.status.lock().unwrap();
        s.poll_count += 1;
        s.last_poll = Some(now_ms());
        if !on_demand {
            s.cycle_ms = Some(started.elapsed().as_millis() as u64);
        }
        let poll_count = s.poll_count;
        drop(s);
        if let Some(values) = frame_values {
            let session = self.session.lock().unwrap().0;
            self.notify(&Observation::Poll(PollFrame {
                session,
                poll_count,
                ts: now,
                values,
            }));
        }
        drop(guard);
        Ok(())
    }

    fn apply(&self, c: &Compiled, mut fresh: HashMap<String, PointValue>) {
        self.refresh_context(&fresh);
        let mut changed: HashMap<String, PointValue> = HashMap::new();
        {
            let mut values = self.values.lock().unwrap();
            for cp in &c.points {
                let Some(new) = fresh.remove(&cp.point.id) else {
                    continue;
                };
                let old = values.get(&cp.point.id);
                if old.is_some_and(|o| o.value == new.value && o.error == new.error) {
                    continue;
                }
                self.record_change(&cp.point, old, &new);
                changed.insert(cp.point.id.clone(), new.clone());
                values.insert(cp.point.id.clone(), new);
            }
            values.retain(|id, _| c.points.iter().any(|p| &p.point.id == id && p.point.poll));
        }
        if !changed.is_empty() {
            self.emit(PlcEvent::Values(changed));
        }
    }

    fn record_change(&self, p: &PlcPoint, old: Option<&PointValue>, new: &PointValue) {
        if let Some(err) = &new.error {
            if old.is_none_or(|o| o.error.as_ref() != Some(err)) {
                self.log(
                    LogEntry::at(
                        new.ts,
                        Level::Warn,
                        Category::Error,
                        format!("读取失败：{err}"),
                    )
                    .point(&p.id, &p.name),
                );
            }
            return;
        }
        let Some(nv) = &new.value else { return };
        let ov = old.and_then(|o| o.value.as_ref());
        if p.log_changes {
            let old_text = ov.map(|v| v.display());
            let message = format!("{} → {}", old_text.as_deref().unwrap_or("--"), nv.display());
            self.log(
                LogEntry::at(new.ts, Level::Info, Category::Value, message)
                    .point(&p.id, &p.name)
                    .values(old_text, Some(nv.display())),
            );
        }
        let Some(ov) = ov else { return };
        let (was, is) = (ov.is_truthy(), nv.is_truthy());
        if was == is {
            return;
        }
        let wanted = match p.edge {
            EdgeMode::None => false,
            EdgeMode::Rising => is,
            EdgeMode::Falling => !is,
            EdgeMode::Both => true,
        };
        if wanted {
            let label = if is { "上升沿" } else { "下降沿" };
            self.log(
                LogEntry::at(new.ts, Level::Info, Category::Edge, label).point(&p.id, &p.name),
            );
            self.emit(PlcEvent::Edge(EdgeEvent {
                point_id: p.id.clone(),
                point_name: p.name.clone(),
                tags: p.tags.clone(),
                rising: is,
                value: nv.clone(),
                ts: new.ts,
            }));
        }
    }

    fn mark_offline(&self, reason: &str) {
        self.log_context.lock().unwrap().1 = None;
        let now = now_ms();
        let snapshot: HashMap<String, PointValue> = {
            let mut values = self.values.lock().unwrap();
            for v in values.values_mut() {
                *v = PointValue {
                    value: None,
                    error: Some(PlcError::Offline(reason.into())),
                    ts: now,
                };
            }
            values.clone()
        };
        if !snapshot.is_empty() {
            self.emit(PlcEvent::Values(snapshot));
        }
    }

    /// 关掉连接并结束连接轮次。轮次在关闭之前结束，关闭途中被取消也不会留下旧轮次。
    async fn drop_driver(&self) {
        let mut guard = self.driver.lock().await;
        let taken = guard.take();
        self.end_session();
        if let Some(mut d) = taken {
            d.close().await;
        }
    }

    async fn lose_link(&self, last_error: &mut Option<String>, error: PlcError) {
        self.drop_driver().await;
        self.link_fault.lock().unwrap().take();
        self.mark_offline("通讯中断");
        self.fail(last_error, error, Failure::Link);
    }
}

async fn poll_loop(shared: Arc<Shared>) {
    let mut last_error: Option<String> = None;
    let mut heartbeat = (Instant::now(), false);
    let mut last_emit = Instant::now();
    loop {
        let c = shared.compiled.read().unwrap().clone();
        let conn = &c.config.connection;
        let reconnect = Duration::from_millis(conn.reconnect_interval_ms.max(200));
        let fault = shared.link_fault.lock().unwrap().take();
        if let Some(e) = fault {
            shared.lose_link(&mut last_error, e).await;
            sleep(reconnect).await;
            continue;
        }
        {
            let mut guard = shared.driver.lock().await;
            if guard.is_none() {
                let target = conn.target();
                shared.update_status(|s| {
                    if s.state != LinkState::Connecting {
                        s.since = now_ms();
                    }
                    s.state = LinkState::Connecting;
                    s.message = format!("正在连接 {target}");
                    s.dials += 1;
                    s.outage_dials += 1;
                });
                match protocol::connect(conn, &shared.sim).await {
                    Ok(d) => {
                        *guard = Some(d);
                        shared.begin_session();
                        let message = if last_error.take().is_some() {
                            format!("重新连接成功 {target}")
                        } else {
                            format!("已连接 {target}")
                        };
                        shared.set_state(LinkState::Connected, message.clone());
                        shared.log(LogEntry::new(Level::Info, Category::Connection, message));
                    }
                    Err(e) => {
                        drop(guard);
                        shared.fail(&mut last_error, e.into(), Failure::Dial);
                        sleep(reconnect).await;
                        continue;
                    }
                }
            }
        }

        let started = Instant::now();
        if let Err(e) = shared.poll_once(&c, Some(&mut heartbeat)).await {
            shared.lose_link(&mut last_error, e).await;
            sleep(reconnect).await;
            continue;
        }
        let cycle = started.elapsed();
        if last_emit.elapsed() >= Duration::from_secs(1) {
            last_emit = Instant::now();
            shared.update_status(|_| {});
        }
        sleep(Duration::from_millis(conn.poll_interval_ms).saturating_sub(cycle)).await;
    }
}

impl PlcEngine {
    pub fn new(config: PlcConfig, logbook: Arc<Logbook>, sink: EventSink) -> Self {
        let (compiled, errors) = compile(config);
        for e in errors {
            logbook.log(LogEntry::new(Level::Warn, Category::Config, e));
        }
        let shared = Shared {
            compiled: RwLock::new(Arc::new(compiled)),
            status: Mutex::new(PlcStatus {
                state: LinkState::Disconnected,
                message: "未连接".into(),
                since: now_ms(),
                last_poll: None,
                cycle_ms: None,
                poll_count: 0,
                error_count: 0,
                dials: 0,
                outage_dials: 0,
                last_dial_error: None,
                last_error: None,
            }),
            values: Mutex::new(HashMap::new()),
            driver: tokio::sync::Mutex::new(None),
            link_fault: Mutex::new(None),
            log_context: Mutex::new((None, None)),
            sim: Arc::new(Mutex::new(SimMemory::default())),
            logbook,
            sink,
            observers: Mutex::new((0, Vec::new())),
            session: Mutex::new((0, false)),
        };
        Self {
            shared: Arc::new(shared),
            task: Mutex::new(None),
        }
    }

    pub fn config(&self) -> PlcConfig {
        self.shared.compiled.read().unwrap().config.clone()
    }

    pub fn status(&self) -> PlcStatus {
        self.shared.status.lock().unwrap().clone()
    }

    /// 轮询缓存。`poll: false` 的点位不在其中。
    pub fn values(&self) -> HashMap<String, PointValue> {
        self.shared.values.lock().unwrap().clone()
    }

    pub fn logbook(&self) -> &Arc<Logbook> {
        &self.shared.logbook
    }

    /// 注册轮询观察者：此后每次轮询（含 [`poll_now`](Self::poll_now)）读完、发布到缓存并计数之后，
    /// 在放开驱动锁之前收到 [`Observation::Poll`]；连接结束时收到 [`Observation::LinkDown`]。
    /// 观察者按轮询的先后收到通知，与写入串行，不会错过任何一轮。观察者 panic 时被摘下，并记一条错误日志。
    pub fn add_observer(&self, observer: Observer) -> ObserverId {
        let mut slot = self.shared.observers.lock().unwrap();
        slot.0 += 1;
        let id = ObserverId(slot.0);
        slot.1.push((id, observer));
        id
    }

    /// 摘下观察者。正在发出的那一次通知可能仍会送达；之后开始的轮询不再通知它。
    pub fn remove_observer(&self, id: ObserverId) {
        self.shared
            .observers
            .lock()
            .unwrap()
            .1
            .retain(|(i, _)| *i != id);
    }

    pub fn is_running(&self) -> bool {
        self.task.lock().unwrap().is_some()
    }

    pub async fn apply_config(&self, config: PlcConfig) -> Result<(), String> {
        config.validate()?;
        self.shared.logbook.set_retention(config.log_retention_days);
        let message = format!("配置已更新（{} 个点位）", config.points.len());
        let (compiled, _) = compile(config);
        // 持有驱动锁换配置并摘下旧连接，之间没有等待点：取消只可能发生在取锁之前（什么都没改）或关闭旧连接时。
        let mut guard = self.shared.driver.lock().await;
        let connection_changed = {
            let mut current = self.shared.compiled.write().unwrap();
            let changed = current.config.connection != compiled.config.connection;
            *current = Arc::new(compiled);
            changed
        };
        let old = if connection_changed {
            let old = guard.take();
            self.shared.end_session();
            self.shared.log_context.lock().unwrap().1 = None;
            self.shared.status.lock().unwrap().outage_dials = 0;
            old
        } else {
            None
        };
        drop(guard);
        if let Some(mut d) = old {
            d.close().await;
        }
        self.shared
            .log(LogEntry::new(Level::Info, Category::Config, message));
        Ok(())
    }

    pub async fn connect(&self) {
        let mut task = self.task.lock().unwrap();
        if task.is_some() {
            return;
        }
        self.shared.link_fault.lock().unwrap().take();
        self.shared.update_status(|s| {
            s.poll_count = 0;
            s.error_count = 0;
            s.dials = 0;
            s.outage_dials = 0;
            s.last_dial_error = None;
            s.last_error = None;
        });
        *task = Some(tokio::spawn(poll_loop(self.shared.clone())));
    }

    /// 断开连接。可以重复调用；上一次调用中途被取消时，再调用一次会把清理做完。
    pub async fn disconnect(&self) {
        let handle = self.task.lock().unwrap().take();
        match handle {
            Some(h) => h.abort(),
            None if self.status().state == LinkState::Disconnected => return,
            None => {}
        }
        self.shared.drop_driver().await;
        self.shared.link_fault.lock().unwrap().take();
        self.shared.values.lock().unwrap().clear();
        self.shared.log_context.lock().unwrap().1 = None;
        self.shared.emit(PlcEvent::Values(HashMap::new()));
        self.shared
            .set_state(LinkState::Disconnected, "已断开".into());
        self.shared.log(LogEntry::new(
            Level::Info,
            Category::Connection,
            "手动断开连接",
        ));
    }

    /// 立即写一个点位。与轮询共用驱动锁，写入落在两次轮询之间。
    ///
    /// 链路类错误（[`PlcError::is_link`]）会关掉当前连接，由轮询任务按掉线处理并重连。
    pub async fn write_point(&self, id: &str, value: &Value) -> Result<(), PlcError> {
        self.write_point_by(id, value, None).await
    }

    /// 以指定操作来源发起写入：经它写入的日志带 `actor`，可按 [`LogQuery::actor`](crate::LogQuery::actor) 查询。
    /// 直接调用 [`write_point`](Self::write_point) 等方法写入的日志不带 `actor`。
    pub fn with_actor(&self, actor: Actor) -> ActorScope<'_> {
        ActorScope {
            engine: self,
            actor,
        }
    }

    async fn write_point_by(
        &self,
        id: &str,
        value: &Value,
        actor: Option<&Actor>,
    ) -> Result<(), PlcError> {
        let c = self.shared.compiled.read().unwrap().clone();
        let cp = c.find(id)?;
        self.shared.write_point(cp, value, actor).await.map(|_| ())
    }

    /// 设置日志关联点位：此后每条日志（值变化、边沿、写入、连接等）的 `context` 都附带该点位当前值，
    /// 写成 `标签=值`，可按 [`LogQuery::context`](crate::LogQuery::context) 查询。值变化日志取同一轮轮询读到的值，
    /// 所以与关联点位同一轮变化的信号也归到新值下。该点位读失败、不参与轮询或未连接（含换连接后还没读到新 PLC）时不附带；
    /// `None` 取消。
    pub fn set_log_context(&self, context: Option<LogContext>) {
        let mut slot = self.shared.log_context.lock().unwrap();
        if slot.0 == context {
            return;
        }
        *slot = (context, None);
        drop(slot);
        let values = self.shared.values.lock().unwrap().clone();
        self.shared.refresh_context(&values);
    }

    /// 立即轮询一次：读全部参与轮询的点位、发布到轮询缓存并计入 `poll_count`，不等下一个轮询周期。
    ///
    /// 与周期轮询、写入共用驱动锁，按先后串行；轮询在持有驱动锁期间发布值并计数，所以在 [`write_point`](Self::write_point)
    /// 返回之后调用，返回时缓存里的值一定读于写入之后。不发心跳。未连接时返回 [`PlcError::Offline`]；
    /// 链路类错误的处理同 [`write_point`](Self::write_point)。
    pub async fn poll_now(&self) -> Result<(), PlcError> {
        let c = self.shared.compiled.read().unwrap().clone();
        self.shared.poll_once(&c, None).await
    }

    /// 立即从 PLC 读一个点位：只读这个点位的区域，不经过也不更新轮询缓存，不记日志。
    ///
    /// 与轮询共用驱动锁：轮询正在进行时等它读完这一轮。`poll: false` 的点位也可以读。
    /// 链路类错误的处理同 [`write_point`](Self::write_point)。
    pub async fn read_now(&self, id: &str) -> Result<PlcValue, PlcError> {
        let c = self.shared.compiled.read().unwrap().clone();
        let cp = c.find(id)?;
        self.shared.read_point(cp).await
    }

    /// 写入并读回确认：写 → 等 `delay` → [`read_now`](Self::read_now) → 比较，不一致就重写，最多 `attempts` 次。
    ///
    /// 期望值按读取的解码路径从写下的编码算出（`f32` 的舍入与读取一致）。写入或读回本身失败时立即返回该错误、
    /// 不再重试；用尽次数仍不一致返回 [`PlcError::Mismatch`]。两种情况的 `report` 里都有尝试次数与最后一次读回的值。
    /// 每次写入照常记日志，每次不一致记一条警告。
    pub async fn write_point_verified(
        &self,
        id: &str,
        value: &Value,
        options: VerifyOptions,
    ) -> Result<VerifiedWrite, VerifyError> {
        self.write_point_verified_by(id, value, options, None).await
    }

    async fn write_point_verified_by(
        &self,
        id: &str,
        value: &Value,
        options: VerifyOptions,
        actor: Option<&Actor>,
    ) -> Result<VerifiedWrite, VerifyError> {
        let mut report = VerifiedWrite::default();
        let c = self.shared.compiled.read().unwrap().clone();
        let fail = |error: PlcError, report: &VerifiedWrite| VerifyError {
            error,
            report: report.clone(),
        };
        let cp = c.find(id).map_err(|e| fail(e, &report))?;
        let attempts = options.attempts.max(1);
        let mut expected = None;
        for attempt in 1..=attempts {
            report.attempts = attempt;
            let written = self
                .shared
                .write_point(cp, value, actor)
                .await
                .map_err(|e| fail(e, &report))?;
            report.written = true;
            if expected.is_none() {
                expected = Some(cp.expected(&written).map_err(|e| fail(e, &report))?);
            }
            if !options.delay.is_zero() {
                sleep(options.delay).await;
            }
            let actual = self
                .shared
                .read_point(cp)
                .await
                .map_err(|e| fail(e, &report))?;
            let matched = Some(&actual) == expected.as_ref();
            report.readback = Some(actual);
            if matched {
                return Ok(report);
            }
            let shown = |v: &Option<PlcValue>| v.as_ref().map(|v| v.display()).unwrap_or_default();
            let mut entry = LogEntry::new(
                Level::Warn,
                Category::Write,
                format!(
                    "读回 {} 与写入 {} 不一致（第 {attempt}/{attempts} 次）",
                    shown(&report.readback),
                    shown(&expected)
                ),
            )
            .point(&cp.point.id, &cp.point.name);
            if let Some(actor) = actor {
                entry = entry.actor(actor);
            }
            self.shared.log(entry);
        }
        let error = PlcError::Mismatch(format!(
            "点位「{}」写后读回不一致，已尝试 {attempts} 次",
            cp.point.name
        ));
        Err(fail(error, &report))
    }
}

/// 带操作来源的引擎视图，由 [`PlcEngine::with_actor`] 得到。方法语义与 [`PlcEngine`] 上的同名方法相同，
/// 只是写入日志带上 `actor`。
pub struct ActorScope<'a> {
    engine: &'a PlcEngine,
    actor: Actor,
}

impl ActorScope<'_> {
    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// 同 [`PlcEngine::write_point`]。
    pub async fn write_point(&self, id: &str, value: &Value) -> Result<(), PlcError> {
        self.engine
            .write_point_by(id, value, Some(&self.actor))
            .await
    }

    /// 同 [`PlcEngine::write_point_verified`]。
    pub async fn write_point_verified(
        &self,
        id: &str,
        value: &Value,
        options: VerifyOptions,
    ) -> Result<VerifiedWrite, VerifyError> {
        self.engine
            .write_point_verified_by(id, value, options, Some(&self.actor))
            .await
    }
}
