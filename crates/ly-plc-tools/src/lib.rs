//! 与传输方式无关的 PLC 工具层：宿主（业务软件的 MCP server）把 [`PlcTools::specs`] 列进自己的工具清单，
//! 把 `plc_` 开头的调用转给 [`PlcTools::call`]。设计见仓库 `docs/design/ai-assisted-plc.md` 第 8 节。
//!
//! 目前只有只读工具：`plc_status`、`plc_contract`、`plc_read`、`plc_trace`、`plc_transactions`、`plc_logs`。

mod summary;
mod time;

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use ly_plc::{now_ms, Actor, LogEntry, LogQuery, PlcEngine, TransactionQuery, TransactionRecord};
use ly_plc_contract::monitor::ChannelStatus;
use ly_plc_contract::{Channel, Contract, ContractWatch};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub use time::iso_time;

/// 工具对 PLC 的影响，对应 MCP 的 annotations（`readOnlyHint`、`destructiveHint`、`idempotentHint`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Effect {
    ReadOnly,
    Writes { destructive: bool, idempotent: bool },
}

#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    /// 参数的 JSON Schema（由参数结构体生成）。
    pub input_schema: Value,
    pub effect: Effect,
}

impl ToolSpec {
    /// MCP 工具的 `annotations`。
    pub fn annotations(&self) -> Value {
        match self.effect {
            Effect::ReadOnly => json!({ "readOnlyHint": true }),
            Effect::Writes {
                destructive,
                idempotent,
            } => json!({
                "readOnlyHint": false,
                "destructiveHint": destructive,
                "idempotentHint": idempotent,
            }),
        }
    }
}

/// 宿主连的是什么：由宿主声明，不能由 AI 传参指定。决定写类工具是否开放（P3 起）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Target {
    /// 模拟器（ly-plc-sim）。
    Sim,
    /// PLCSIM 或台架真机。
    Bench,
    /// 现场运行中的设备。
    Live,
}

/// 宿主提供的上下文。
pub trait PlcHost: Send + Sync {
    fn engine(&self) -> Arc<PlcEngine>;

    /// 宿主加载的接口约定；没有时只能按点位 ID 操作。
    fn contract(&self) -> Option<Arc<Contract>> {
        None
    }

    /// 挂在引擎上的旁观者，提供通道状态与交互记录。
    fn watch(&self) -> Option<Arc<ContractWatch>> {
        None
    }

    fn target(&self) -> Target;
}

/// 协议级错误：工具不存在或参数不合法。业务失败放在 [`ToolOutcome`] 里。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolError {
    UnknownTool(String),
    InvalidArgs(String),
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolError::UnknownTool(name) => write!(f, "没有这个工具：{name}"),
            ToolError::InvalidArgs(m) => write!(f, "参数错误：{m}"),
        }
    }
}

impl std::error::Error for ToolError {}

/// 工具结果。返回给 MCP 客户端时 `content` 既作为 JSON 文本，也作为 `structuredContent`；
/// 业务失败时 `is_error` 为真，`content` 为 `{error, kind}`，`kind` 来自 [`PlcError::kind`](ly_plc::PlcError::kind) 或工具层自己的分类。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutcome {
    pub is_error: bool,
    pub content: Value,
}

impl ToolOutcome {
    fn ok(content: Value) -> Self {
        Self {
            is_error: false,
            content,
        }
    }

    fn failure(kind: &str, error: impl Into<String>) -> Self {
        Self {
            is_error: true,
            content: json!({ "error": error.into(), "kind": kind }),
        }
    }

    pub fn text(&self) -> String {
        serde_json::to_string_pretty(&self.content).unwrap_or_default()
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadArgs {
    /// 信号名（有约定时）或点位 ID；不填读全部。
    #[serde(default)]
    signals: Vec<String>,
    /// true：绕过轮询缓存，立即从 PLC 读（与轮询、写入串行）；false：读轮询缓存。
    #[serde(default)]
    now: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TraceArgs {
    /// 交互 ID，如 `part#1234`；只写通道名时取该通道最近一次。序号会回绕，可用 start / end 限定是哪一次。
    transaction: Option<String>,
    /// 开始时间（Unix 毫秒）。不按交互查时缺省为一分钟前。
    start: Option<i64>,
    /// 结束时间（Unix 毫秒），缺省为现在。
    end: Option<i64>,
    /// 只看这些信号；按交互查时缺省为该通道的信号。
    #[serde(default)]
    signals: Vec<String>,
    /// 最多返回的事件数，缺省 300，最多 1000。
    limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TransactionsArgs {
    channel: Option<String>,
    seq: Option<i64>,
    /// 关联上下文，如宿主的 cycle_id。
    context: Option<String>,
    /// 只看这些结果：completed、violation、timeout、lost、skipped、interrupted。
    #[serde(default)]
    outcomes: Vec<String>,
    /// 开始时间不早于（Unix 毫秒）。
    start: Option<i64>,
    /// 开始时间不晚于（Unix 毫秒）。
    end: Option<i64>,
    /// 缺省 20，最多 1000。
    limit: Option<u32>,
    offset: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LogsArgs {
    start: Option<i64>,
    end: Option<i64>,
    /// info、warn、error。
    #[serde(default)]
    levels: Vec<String>,
    /// connection、value、write、edge、error、config、contract。
    #[serde(default)]
    categories: Vec<String>,
    /// 信号名（有约定时）或点位 ID。
    signal: Option<String>,
    context: Option<String>,
    /// 操作来源，如 `user`、`agent:claude-code`；`agent` 匹配全部 AI 客户端。
    actor: Option<String>,
    keyword: Option<String>,
    /// 缺省 100，最多 1000。
    limit: Option<u32>,
    offset: Option<u32>,
}

fn schema<T: JsonSchema>() -> Value {
    let mut v = serde_json::to_value(schemars::schema_for!(T)).unwrap_or_default();
    if let Some(o) = v.as_object_mut() {
        o.remove("$schema");
        o.remove("title");
    }
    v
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T, ToolError> {
    let args = if args.is_null() { json!({}) } else { args };
    serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))
}

pub struct PlcTools<H> {
    host: H,
}

impl<H: PlcHost> PlcTools<H> {
    pub fn new(host: H) -> Self {
        Self { host }
    }

    pub fn host(&self) -> &H {
        &self.host
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "plc_status",
                description: "PLC 连接状态与重拨统计；加载了约定时还有约定是否就绪（版本、心跳）、各通道当前状态（进行中的交互、最近一次结果）。",
                input_schema: schema::<NoArgs>(),
                effect: Effect::ReadOnly,
            },
            ToolSpec {
                name: "plc_contract",
                description: "接口约定摘要：信号（写入方、地址、类型、枚举）、通道（握手模式与参数）、约束。",
                input_schema: schema::<NoArgs>(),
                effect: Effect::ReadOnly,
            },
            ToolSpec {
                name: "plc_read",
                description: "读信号或点位的值，枚举值同时给出名字。缺省读轮询缓存；now 为 true 时立即从 PLC 读。部分读失败时失败的条目带 error / errorKind；全部失败时整个结果是错误，kind 取第一个失败的分类。",
                input_schema: schema::<ReadArgs>(),
                effect: Effect::ReadOnly,
            },
            ToolSpec {
                name: "plc_trace",
                description: "时间线：按交互 ID（如 part#1234）或时间窗口，按时间顺序列出值变化、写入、交互阶段、连接与约定问题。排查某一件的问题先用它。",
                input_schema: schema::<TraceArgs>(),
                effect: Effect::ReadOnly,
            },
            ToolSpec {
                name: "plc_transactions",
                description: "最近的交互记录（每次请求/应答一条）及结果，可按通道、序号、关联上下文、结果筛选，例如只看 timeout。",
                input_schema: schema::<TransactionsArgs>(),
                effect: Effect::ReadOnly,
            },
            ToolSpec {
                name: "plc_logs",
                description: "PLC 日志查询：连接、值变化、写入（带操作来源）、约定问题等，按时间从新到旧。",
                input_schema: schema::<LogsArgs>(),
                effect: Effect::ReadOnly,
            },
        ]
    }

    /// 是否是本工具层的工具。
    pub fn handles(&self, name: &str) -> bool {
        self.specs().iter().any(|s| s.name == name)
    }

    /// 调用工具。`actor` 是发起调用的 AI 客户端，写类工具（P3 起）用它记录操作来源。
    pub async fn call(
        &self,
        name: &str,
        args: Value,
        _actor: &Actor,
    ) -> Result<ToolOutcome, ToolError> {
        match name {
            "plc_status" => {
                parse::<NoArgs>(args)?;
                Ok(self.status())
            }
            "plc_contract" => {
                parse::<NoArgs>(args)?;
                Ok(match self.host.contract() {
                    Some(c) => ToolOutcome::ok(summary::contract(&c)),
                    None => no_contract(),
                })
            }
            "plc_read" => self.read(parse(args)?).await,
            "plc_trace" => self.trace(parse(args)?),
            "plc_transactions" => self.transactions(parse(args)?),
            "plc_logs" => self.logs(parse(args)?),
            other => Err(ToolError::UnknownTool(other.into())),
        }
    }

    fn status(&self) -> ToolOutcome {
        let engine = self.host.engine();
        let contract = self.host.contract();
        ToolOutcome::ok(json!({
            "target": self.host.target(),
            "link": engine.status(),
            "contract": contract.as_ref().map(|c| json!({ "interface": c.interface, "version": c.version })),
            "monitor": self.host.watch().map(|w| w.status()),
        }))
    }

    /// 信号名或点位 ID → （显示名、点位 ID）。
    fn resolve(&self, name: &str) -> Result<(String, String), ToolError> {
        if let Some(c) = self.host.contract() {
            if c.signals.get(name).is_some() {
                return Ok((name.to_string(), c.point_id(name)));
            }
            if let Some((signal, _)) = c.signals.iter().find(|(s, _)| c.point_id(s) == name) {
                return Ok((signal.to_string(), name.to_string()));
            }
        }
        let config = self.host.engine().config();
        if config.points.iter().any(|p| p.id == name) {
            return Ok((name.to_string(), name.to_string()));
        }
        Err(ToolError::InvalidArgs(format!(
            "没有这个信号或点位：{name}"
        )))
    }

    fn all_signals(&self) -> Vec<(String, String)> {
        match self.host.contract() {
            Some(c) => c
                .signals
                .iter()
                .map(|(s, _)| (s.to_string(), c.point_id(s)))
                .collect(),
            None => self
                .host
                .engine()
                .config()
                .points
                .into_iter()
                .map(|p| (p.id.clone(), p.id))
                .collect(),
        }
    }

    /// 点位 ID → 信号名。
    fn signal_of(&self, point_id: &str) -> Option<String> {
        let c = self.host.contract()?;
        let found = c
            .signals
            .iter()
            .find(|(s, _)| c.point_id(s) == point_id)
            .map(|(s, _)| s.to_string());
        found
    }

    async fn read(&self, args: ReadArgs) -> Result<ToolOutcome, ToolError> {
        let targets = if args.signals.is_empty() {
            self.all_signals()
        } else {
            args.signals
                .iter()
                .map(|s| self.resolve(s))
                .collect::<Result<_, _>>()?
        };
        let engine = self.host.engine();
        let contract = self.host.contract();
        let cache = engine.values();
        let config = engine.config();
        let mut items = Vec::new();
        for (signal, point_id) in targets {
            let mut item = Map::new();
            item.insert("signal".into(), json!(signal));
            item.insert("pointId".into(), json!(point_id));
            let (value, error) = if args.now {
                match engine.read_now(&point_id).await {
                    Ok(v) => (Some(v), None),
                    Err(e) => (None, Some(e)),
                }
            } else if let Some(pv) = cache.get(&point_id) {
                item.insert("ts".into(), json!(pv.ts));
                (pv.value.clone(), pv.error.clone())
            } else if config.points.iter().any(|p| p.id == point_id && !p.poll) {
                item.insert("note".into(), json!("不参与轮询，用 now: true 读"));
                (None, None)
            } else {
                (None, None)
            };
            item.insert("value".into(), json!(value));
            if let (Some(c), Some(v)) = (&contract, &value) {
                if let Some(name) = summary::enum_name(c, &signal, v) {
                    item.insert("name".into(), json!(name));
                }
            }
            if let Some(e) = error {
                item.insert("error".into(), json!(e.message()));
                item.insert("errorKind".into(), json!(e.kind()));
            }
            items.push(Value::Object(item));
        }
        let failed: Vec<&Value> = items.iter().filter(|i| i.get("error").is_some()).collect();
        if !items.is_empty() && failed.len() == items.len() {
            let first = failed[0];
            return Ok(ToolOutcome {
                is_error: true,
                content: json!({
                    "error": first["error"],
                    "kind": first["errorKind"],
                    "now": args.now,
                    "items": items,
                }),
            });
        }
        Ok(ToolOutcome::ok(json!({ "now": args.now, "items": items })))
    }

    fn channel_signals(&self, channel: &str) -> Vec<String> {
        let Some(c) = self.host.contract() else {
            return Vec::new();
        };
        match c.channels.get(channel) {
            Some(Channel::Request(r)) => [Some(&r.seq), r.active.as_ref(), Some(&r.ack)]
                .into_iter()
                .flatten()
                .chain(r.accept_ack.iter())
                .chain(r.request.iter())
                .chain(r.response.iter())
                .cloned()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// 进行中的交互（旁观者里的），按通道。
    fn in_flight(&self) -> Vec<TransactionRecord> {
        let Some(w) = self.host.watch() else {
            return Vec::new();
        };
        w.status()
            .channels
            .into_iter()
            .filter_map(|c| match c {
                ChannelStatus::Request { in_flight, .. } => in_flight.map(|b| *b),
                _ => None,
            })
            .collect()
    }

    /// 按交互 ID 找：已落库的与进行中的一起比较，取开始时间最晚的一次。
    fn find_transaction(
        &self,
        key: &str,
        start: Option<i64>,
        end: Option<i64>,
    ) -> Result<Result<Option<TransactionRecord>, ToolOutcome>, ToolError> {
        let invalid = || ToolError::InvalidArgs(format!("交互 ID 应写成 通道#序号 或 通道：{key}"));
        let (channel, seq) = match key.split_once('#') {
            Some((ch, seq)) => (
                ch.trim(),
                Some(seq.trim().parse::<i64>().map_err(|_| invalid())?),
            ),
            None => (key.trim(), None),
        };
        if channel.is_empty() {
            return Err(invalid());
        }
        if let Some(c) = self.host.contract() {
            if !matches!(c.channels.get(channel), Some(Channel::Request(_))) {
                return Err(ToolError::InvalidArgs(format!(
                    "约定里没有 request 通道 {channel}"
                )));
            }
        }
        let page = match self
            .host
            .engine()
            .logbook()
            .query_transactions(&TransactionQuery {
                channel: Some(channel.to_string()),
                seq,
                start,
                end,
                limit: Some(1),
                ..TransactionQuery::default()
            }) {
            Ok(p) => p,
            Err(e) => return Ok(Err(ToolOutcome::failure("logbook", e))),
        };
        let in_window = |t: &TransactionRecord| {
            t.channel == channel
                && seq.is_none_or(|s| t.seq == Some(s))
                && start.is_none_or(|s| t.start_ts >= s)
                && end.is_none_or(|e| t.start_ts <= e)
        };
        let found = page
            .items
            .into_iter()
            .chain(self.in_flight().into_iter().filter(in_window))
            .max_by_key(|t| t.start_ts);
        Ok(Ok(found))
    }

    /// 时间窗口内的日志。指定了点位时按点位分别查询（先过滤再限量），另加不属于点位的连接、配置、约定日志。
    fn window_logs(
        &self,
        from: i64,
        to: i64,
        points: &HashSet<String>,
    ) -> Result<(Vec<LogEntry>, bool), String> {
        let logbook = self.host.engine().logbook().clone();
        let window = |point_id: Option<String>, categories: Vec<String>| LogQuery {
            start: Some(from),
            end: Some(to),
            point_id,
            categories,
            limit: Some(1000),
            ..LogQuery::default()
        };
        let mut queries = Vec::new();
        if points.is_empty() {
            queries.push((window(None, Vec::new()), false));
        } else {
            for p in points {
                queries.push((window(Some(p.clone()), Vec::new()), false));
            }
            let general = ["connection", "config", "contract"]
                .map(String::from)
                .to_vec();
            queries.push((window(None, general), true));
        }
        let mut entries = Vec::new();
        let mut truncated = false;
        for (q, unbound_only) in queries {
            let page = logbook.query(&q)?;
            truncated |= page.total > page.items.len() as i64;
            entries.extend(
                page.items
                    .into_iter()
                    .filter(|e| !unbound_only || e.point_id.is_none()),
            );
        }
        entries.sort_by_key(|e| (e.ts, e.id));
        Ok((entries, truncated))
    }

    fn phase_events(t: &TransactionRecord, base: i64) -> Vec<(i64, u8, Value)> {
        t.phases
            .iter()
            .map(|p| {
                (
                    p.ts,
                    1,
                    json!({
                        "t": time::offset(p.ts - base),
                        "ts": p.ts,
                        "kind": "phase",
                        "text": format!("{} {}", t.key(), p.name),
                    }),
                )
            })
            .collect()
    }

    fn trace(&self, args: TraceArgs) -> Result<ToolOutcome, ToolError> {
        const MARGIN: i64 = 1_000;
        check_window(args.start, args.end)?;
        let now = now_ms();
        let limit = args.limit.unwrap_or(300).clamp(1, 1000) as usize;
        let mut selected: Vec<String> = Vec::new();
        for s in &args.signals {
            selected.push(self.resolve(s)?.1);
        }
        let contract = self.host.contract();
        let (transaction, from, to, base) = match &args.transaction {
            Some(key) => match self.find_transaction(key, args.start, args.end)? {
                Err(outcome) => return Ok(outcome),
                Ok(None) => {
                    return Ok(ToolOutcome::failure(
                        "notFound",
                        format!("没有找到交互 {key}"),
                    ))
                }
                Ok(Some(t)) => {
                    if args.signals.is_empty() {
                        selected = self
                            .channel_signals(&t.channel)
                            .iter()
                            .filter_map(|s| contract.as_ref().map(|c| c.point_id(s)))
                            .collect();
                    }
                    let (from, to) = (t.start_ts - MARGIN, t.end_ts.unwrap_or(now) + MARGIN);
                    let base = t.start_ts;
                    (Some(t), from, to, base)
                }
            },
            None => {
                let from = args.start.unwrap_or(now - 60_000);
                (None, from, args.end.unwrap_or(now), from)
            }
        };
        let selected: HashSet<String> = selected.into_iter().collect();
        let (logs, mut truncated) = match self.window_logs(from, to, &selected) {
            Ok(r) => r,
            Err(e) => return Ok(ToolOutcome::failure("logbook", e)),
        };
        let mut events: Vec<(i64, u8, Value)> = logs
            .iter()
            .map(|e| (e.ts, 0, self.event(e, base, contract.as_deref())))
            .collect();
        match &transaction {
            Some(t) => events.extend(Self::phase_events(t, base)),
            None => {
                let stored =
                    match self
                        .host
                        .engine()
                        .logbook()
                        .query_transactions(&TransactionQuery {
                            start: Some(from),
                            end: Some(to),
                            limit: Some(200),
                            ..TransactionQuery::default()
                        }) {
                        Ok(p) => p,
                        Err(e) => return Ok(ToolOutcome::failure("logbook", e)),
                    };
                truncated |= stored.total > stored.items.len() as i64;
                let in_window = |t: &TransactionRecord| t.start_ts >= from && t.start_ts <= to;
                for t in stored
                    .items
                    .iter()
                    .chain(self.in_flight().iter().filter(|t| in_window(t)))
                {
                    events.extend(Self::phase_events(t, base));
                }
            }
        }
        events.sort_by_key(|(ts, order, _)| (*ts, *order));
        truncated |= events.len() > limit;
        events.truncate(limit);
        Ok(ToolOutcome::ok(json!({
            "transaction": transaction.as_ref().map(|t| summary::transaction(t, contract.as_deref())),
            "window": { "start": from, "end": to, "startTime": iso_time(from), "endTime": iso_time(to) },
            "base": base,
            "truncated": truncated,
            "events": events.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>(),
        })))
    }

    fn event(&self, e: &LogEntry, base: i64, contract: Option<&Contract>) -> Value {
        let signal = e.point_id.as_deref().and_then(|p| self.signal_of(p));
        let text = match (e.category.as_str(), &signal) {
            ("value", Some(s)) => {
                let show = |v: &Option<String>| match v {
                    Some(v) => match contract.and_then(|c| summary::enum_name_text(c, s, v)) {
                        Some(name) => format!("{v}({name})"),
                        None => v.clone(),
                    },
                    None => "--".into(),
                };
                format!("{s} {} → {}", show(&e.old_value), show(&e.new_value))
            }
            (_, Some(s)) => format!("{s} {}", e.message),
            (_, None) => match &e.point_name {
                Some(n) => format!("{n} {}", e.message),
                None => e.message.clone(),
            },
        };
        let mut v = json!({
            "t": time::offset(e.ts - base),
            "ts": e.ts,
            "kind": e.category,
            "text": text,
        });
        if e.level != "info" {
            v["level"] = json!(e.level);
        }
        if let Some(a) = &e.actor {
            v["actor"] = json!(a);
        }
        v
    }

    fn transactions(&self, args: TransactionsArgs) -> Result<ToolOutcome, ToolError> {
        check_window(args.start, args.end)?;
        let q = TransactionQuery {
            start: args.start,
            end: args.end,
            channel: args.channel,
            seq: args.seq,
            context: args.context,
            outcomes: args.outcomes,
            limit: Some(args.limit.unwrap_or(20)),
            offset: args.offset,
        };
        let page = match self.host.engine().logbook().query_transactions(&q) {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutcome::failure("logbook", e)),
        };
        let contract = self.host.contract();
        Ok(ToolOutcome::ok(json!({
            "total": page.total,
            "items": page.items.iter().map(|t| summary::transaction(t, contract.as_deref())).collect::<Vec<_>>(),
        })))
    }

    fn logs(&self, args: LogsArgs) -> Result<ToolOutcome, ToolError> {
        check_window(args.start, args.end)?;
        let point_id = match &args.signal {
            Some(s) => Some(self.resolve(s)?.1),
            None => None,
        };
        let q = LogQuery {
            start: args.start,
            end: args.end,
            levels: args.levels,
            categories: args.categories,
            point_id,
            context: args.context,
            actor: args.actor,
            keyword: args.keyword,
            limit: Some(args.limit.unwrap_or(100)),
            offset: args.offset,
        };
        let page = match self.host.engine().logbook().query(&q) {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutcome::failure("logbook", e)),
        };
        let items: Vec<Value> = page
            .items
            .iter()
            .map(|e| {
                let mut v = serde_json::to_value(e).unwrap_or_default();
                v["time"] = json!(iso_time(e.ts));
                if let Some(s) = e.point_id.as_deref().and_then(|p| self.signal_of(p)) {
                    v["signal"] = json!(s);
                }
                v
            })
            .collect();
        Ok(ToolOutcome::ok(
            json!({ "total": page.total, "items": items }),
        ))
    }
}

fn check_window(start: Option<i64>, end: Option<i64>) -> Result<(), ToolError> {
    match (start, end) {
        (Some(s), Some(e)) if s > e => {
            Err(ToolError::InvalidArgs(format!("start {s} 晚于 end {e}")))
        }
        _ => Ok(()),
    }
}

fn no_contract() -> ToolOutcome {
    ToolOutcome::failure("noContract", "宿主没有加载接口约定")
}
