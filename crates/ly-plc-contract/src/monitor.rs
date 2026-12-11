//! 旁观者：只读，对照约定逐轮检查双方的读数，把每次 `request` 交互记成一条交互记录，
//! 把心跳、版本、状态字和约束的问题记成日志。设计见仓库 `docs/design/ai-assisted-plc.md` 第 6 节。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use ly_plc::{
    Category, Level, LogEntry, Observation, ObserverId, PlcEngine, PlcValue, PollFrame,
    TransactionPhase, TransactionRecord,
};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::check::seq_domain;
use crate::expr::Constraint;
use crate::schema::{
    AcceptTrigger, AckClear, Channel, Contract, Decline, HeartbeatChannel, HoldChannel, IntRange,
    RequestChannel, RespondAfter, SeqStep, StateChannel, VersionChannel,
};
use crate::Report;

/// 交互结果，写在 [`TransactionRecord::outcome`]。
pub mod outcome {
    /// 应答方回显了序号。
    pub const COMPLETED: &str = "completed";
    /// 回显了序号，但过程中违反了约定（如电平回落前应答、违反约束）。
    pub const VIOLATION: &str = "violation";
    /// 超过应答期限仍没有回显。
    pub const TIMEOUT: &str = "timeout";
    /// 处理中（`active` 为 1）序号变化，按约定记为丢失。
    pub const LOST: &str = "lost";
    /// 没有应答，发起方已发布下一个序号。
    pub const SKIPPED: &str = "skipped";
    /// 链路中断或序号复位，交互没有结束。
    pub const INTERRUPTED: &str = "interrupted";
}

/// 旁观者产生的输出：交互记录与日志，由调用方写入日志库。
#[derive(Clone, Debug)]
pub enum Output {
    Transaction(TransactionRecord),
    Log(LogEntry),
}

/// 约定的当前状态，供宿主和 AI 查询。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorStatus {
    pub interface: String,
    pub version: i64,
    /// 连着 PLC、各侧版本一致、心跳都在变化。
    pub ready: bool,
    /// 不就绪的原因。
    pub reasons: Vec<String>,
    pub session: Option<u64>,
    pub connected: bool,
    pub last_poll: Option<i64>,
    pub channels: Vec<ChannelStatus>,
    /// 当前不成立的约束（连续两轮）。
    pub violated_constraints: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase", tag = "pattern")]
pub enum ChannelStatus {
    #[serde(rename_all = "camelCase")]
    Request {
        name: String,
        seq: Option<i64>,
        ack: Option<i64>,
        active: Option<bool>,
        /// 进行中的交互。
        in_flight: Option<Box<TransactionRecord>>,
        /// 最近结束的一次交互。
        last: Option<Box<TransactionRecord>>,
        /// 本次旁观以来各结果的次数。
        counts: BTreeMap<String, u64>,
    },
    #[serde(rename_all = "camelCase")]
    Heartbeat {
        name: String,
        plc: Option<BeatStatus>,
        pc: Option<BeatStatus>,
    },
    #[serde(rename_all = "camelCase")]
    Version {
        name: String,
        plc: Option<VersionStatus>,
        pc: Option<VersionStatus>,
    },
    #[serde(rename_all = "camelCase")]
    Hold {
        name: String,
        values: BTreeMap<String, Option<PlcValue>>,
    },
    #[serde(rename_all = "camelCase")]
    State {
        name: String,
        value: Option<i64>,
        state: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BeatStatus {
    pub signal: String,
    pub value: Option<i64>,
    pub last_change: Option<i64>,
    pub timeout_ms: u64,
    pub alive: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionStatus {
    pub signal: String,
    pub value: Option<i64>,
    pub ok: bool,
}

/// 一轮读数，按信号名取值。读失败的信号没有值。
struct View<'a> {
    frame: &'a PollFrame,
    ids: &'a HashMap<String, String>,
}

impl View<'_> {
    fn get(&self, signal: &str) -> Option<&PlcValue> {
        let read = self.frame.values.get(self.ids.get(signal)?)?;
        read.value.as_ref().filter(|_| read.error.is_none())
    }

    fn int(&self, signal: &str) -> Option<i64> {
        match self.get(signal)? {
            PlcValue::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn bool(&self, signal: &str) -> Option<bool> {
        match self.get(signal)? {
            PlcValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn fields(&self, names: &[String]) -> Vec<Option<PlcValue>> {
        names.iter().map(|n| self.get(n).cloned()).collect()
    }
}

fn to_map(names: &[String], values: &[Option<PlcValue>]) -> Map<String, Value> {
    names
        .iter()
        .zip(values)
        .map(|(n, v)| (n.clone(), serde_json::to_value(v).unwrap_or(Value::Null)))
        .collect()
}

/// 时长的简短写法：`850ms`、`3.2s`、`20min`。
pub fn show_ms(ms: i64) -> String {
    if ms.abs() < 1000 {
        format!("{ms}ms")
    } else if ms.abs() < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{:.1}min", ms as f64 / 60_000.0)
    }
}

fn log(level: Level, signal: Option<(&str, &str)>, message: String) -> Output {
    let mut entry = LogEntry::new(level, Category::Contract, message);
    if let Some((id, name)) = signal {
        entry = entry.point(id, name);
    }
    Output::Log(entry)
}

struct Txn {
    seq: i64,
    session: u64,
    start_ts: i64,
    phases: Vec<TransactionPhase>,
    request: Vec<Option<PlcValue>>,
    response: Vec<Option<PlcValue>>,
    accepted: bool,
    collision: bool,
    joined: bool,
    violations: Vec<String>,
    reported: Vec<&'static str>,
}

impl Txn {
    fn phase(&mut self, name: &str, ts: i64) {
        if !self.phases.iter().any(|p| p.name == name) {
            self.phases.push(TransactionPhase {
                name: name.into(),
                ts,
            });
        }
    }

    fn accept(&mut self, ts: i64) {
        if !self.accepted {
            self.accepted = true;
            self.phase("accepted", ts);
        }
    }

    /// 同一类问题只记一次。
    fn violate(&mut self, kind: &'static str, message: String) {
        if !self.reported.contains(&kind) {
            self.reported.push(kind);
            self.violations.push(message);
        }
    }

    fn has(&self, phase: &str) -> bool {
        self.phases.iter().any(|p| p.name == phase)
    }
}

struct Candidate {
    seq: i64,
    content: Vec<Option<PlcValue>>,
    first_ts: i64,
    reads: u32,
    /// 首次读到新序号时 `active` 仍为 1（上一轮和这一轮都是 1）。
    while_active: bool,
}

struct RequestWatch {
    name: String,
    cfg: RequestChannel,
    seq_none: Option<i64>,
    ack_none: Option<i64>,
    seq_domain: Option<IntRange>,
    baseline: bool,
    seq: Option<i64>,
    ack: Option<i64>,
    active: Option<bool>,
    rise_ts: Option<i64>,
    fall_ts: Option<i64>,
    candidate: Option<Candidate>,
    current: Option<Txn>,
    last: Option<TransactionRecord>,
    /// 超时结束、尚未等到应答的序号：之后回显时记一条迟到日志。
    late: Option<i64>,
    counts: BTreeMap<String, u64>,
}

impl RequestWatch {
    fn new(name: &str, cfg: &RequestChannel, c: &Contract) -> Self {
        let seq = c.signals.get(&cfg.seq);
        Self {
            name: name.into(),
            cfg: cfg.clone(),
            seq_none: seq.and_then(|s| s.none),
            ack_none: c.signals.get(&cfg.ack).and_then(|s| s.none),
            seq_domain: seq.and_then(seq_domain),
            baseline: false,
            seq: None,
            ack: None,
            active: None,
            rise_ts: None,
            fall_ts: None,
            candidate: None,
            current: None,
            last: None,
            late: None,
            counts: BTreeMap::new(),
        }
    }

    fn reset(&mut self) {
        self.baseline = false;
        self.candidate = None;
        self.late = None;
        self.rise_ts = None;
        self.fall_ts = None;
    }

    fn key(&self, seq: i64) -> String {
        format!("{}#{seq}", self.name)
    }

    fn start(&mut self, seq: i64, session: u64, ts: i64, content: Vec<Option<PlcValue>>) -> Txn {
        Txn {
            seq,
            session,
            start_ts: ts,
            phases: vec![TransactionPhase {
                name: "published".into(),
                ts,
            }],
            request: content,
            response: Vec::new(),
            accepted: false,
            collision: false,
            joined: false,
            violations: Vec::new(),
            reported: Vec::new(),
        }
    }

    fn finish(&mut self, mut t: Txn, outcome: &str, message: String, end_ts: i64) -> Output {
        let outcome = if outcome == outcome::COMPLETED && !t.violations.is_empty() {
            outcome::VIOLATION
        } else {
            outcome
        };
        let mut parts = vec![format!("{}：{message}", self.key(t.seq))];
        if t.joined {
            parts.push("旁观开始时已在进行，发布时间不准".into());
        }
        parts.append(&mut t.violations);
        t.phases.sort_by_key(|p| p.ts);
        let record = TransactionRecord {
            id: 0,
            channel: self.name.clone(),
            seq: Some(t.seq),
            session: t.session,
            start_ts: t.start_ts,
            end_ts: Some(end_ts),
            outcome: outcome.into(),
            message: parts.join("；"),
            phases: t.phases,
            request: to_map(&self.cfg.request, &t.request),
            response: to_map(&self.cfg.response, &t.response),
            context: None,
        };
        *self.counts.entry(outcome.into()).or_default() += 1;
        self.last = Some(record.clone());
        Output::Transaction(record)
    }

    fn in_flight(&self) -> Option<TransactionRecord> {
        let t = self.current.as_ref()?;
        let mut phases = t.phases.clone();
        phases.sort_by_key(|p| p.ts);
        Some(TransactionRecord {
            id: 0,
            channel: self.name.clone(),
            seq: Some(t.seq),
            session: t.session,
            start_ts: t.start_ts,
            end_ts: None,
            outcome: "inFlight".into(),
            message: t.violations.join("；"),
            phases,
            request: to_map(&self.cfg.request, &t.request),
            response: Map::new(),
            context: None,
        })
    }

    fn link_down(&mut self, session: u64, ts: i64, out: &mut Vec<Output>) {
        if let Some(t) = self.current.take() {
            out.push(self.finish(
                t,
                outcome::INTERRUPTED,
                format!("链路中断（连接轮次 {session}）"),
                ts,
            ));
        }
        self.reset();
    }

    fn expected_after(&self, prev: Option<i64>) -> Option<i64> {
        if self.cfg.seq_rule.step != SeqStep::Increment {
            return None;
        }
        match prev {
            Some(p) if Some(p) != self.seq_none => Some(match self.seq_domain {
                Some(d) if p >= d.hi => self.cfg.seq_rule.wrap_to,
                _ => p + 1,
            }),
            _ => Some(self.cfg.seq_rule.start),
        }
    }

    fn observe(&mut self, v: &View, violated: &[String], out: &mut Vec<Output>) {
        let ts = v.frame.ts;
        let session = v.frame.session;
        let Some(seq) = v.int(&self.cfg.seq) else {
            return;
        };
        let Some(ack) = v.int(&self.cfg.ack) else {
            return;
        };
        let active = match &self.cfg.active {
            Some(a) => match v.bool(a) {
                Some(b) => Some(b),
                None => return,
            },
            None => None,
        };
        let content = v.fields(&self.cfg.request);

        if !self.baseline {
            self.baseline = true;
            self.seq = Some(seq);
            self.ack = Some(ack);
            self.active = active;
            if active == Some(true) {
                self.rise_ts = Some(ts);
            }
            if Some(seq) != self.seq_none && ack != seq && self.current.is_none() {
                let mut t = self.start(seq, session, ts, content);
                t.joined = true;
                t.accepted = true;
                self.current = Some(t);
            }
            return;
        }

        let prev_active = self.active;
        let rose = prev_active == Some(false) && active == Some(true);
        let fell = prev_active == Some(true) && active == Some(false);
        if rose {
            self.rise_ts = Some(ts);
        }
        if fell {
            self.fall_ts = Some(ts);
        }
        self.active = active;
        let prev_ack = self.ack.replace(ack);

        if Some(seq) != self.seq {
            let candidate = match self.candidate.take() {
                Some(mut c) if c.seq == seq => {
                    if c.content == content {
                        c.reads += 1;
                    } else {
                        c.content = content.clone();
                        c.reads = 1;
                    }
                    c
                }
                _ => Candidate {
                    seq,
                    content: content.clone(),
                    first_ts: ts,
                    reads: 1,
                    while_active: prev_active == Some(true) && active == Some(true),
                },
            };
            if candidate.reads >= self.cfg.stable_reads.max(1) {
                self.confirm(candidate, ack, active, session, ts, out);
            } else {
                self.candidate = Some(candidate);
                self.track(seq, ack, prev_ack, active, None, v, violated, out);
                return;
            }
        } else {
            self.candidate = None;
            if let Some(t) = self.current.as_mut() {
                if rose {
                    t.phase("activeRise", ts);
                    if self
                        .cfg
                        .accept_triggers()
                        .contains(&AcceptTrigger::ActiveRise)
                    {
                        t.accept(ts);
                    }
                }
                if fell {
                    t.phase("activeFall", ts);
                }
            }
        }

        self.track(seq, ack, prev_ack, active, Some(&content), v, violated, out);
    }

    fn confirm(
        &mut self,
        c: Candidate,
        ack: i64,
        active: Option<bool>,
        session: u64,
        ts: i64,
        out: &mut Vec<Output>,
    ) {
        let prev = self.seq.replace(c.seq);
        if let Some(old) = self.current.take() {
            let (outcome, message) = if Some(c.seq) == self.seq_none {
                (
                    outcome::INTERRUPTED,
                    format!("{} 复位为 {}，交互没有结束", self.cfg.seq, c.seq),
                )
            } else if c.while_active {
                (
                    outcome::LOST,
                    format!(
                        "处理中（{} 为 1）序号变为 {}，按约定记为丢失",
                        self.cfg.active.as_deref().unwrap_or("active"),
                        c.seq
                    ),
                )
            } else {
                (
                    outcome::SKIPPED,
                    format!(
                        "没有应答（{} 停在 {}），发起方已发布序号 {}",
                        self.cfg.ack,
                        self.ack.map_or("--".into(), |a| a.to_string()),
                        c.seq
                    ),
                )
            };
            let mut old = old;
            if outcome == outcome::SKIPPED && self.cfg.decline == Decline::Forbidden {
                old.violate("decline", "约定不允许跳过（decline: forbidden）".into());
            }
            out.push(self.finish(old, outcome, message, c.first_ts));
        }
        if Some(c.seq) == self.seq_none {
            return;
        }
        let expected = self.expected_after(prev);
        let mut t = self.start(c.seq, session, c.first_ts, c.content);
        if let Some(e) = expected.filter(|e| *e != c.seq) {
            t.violate(
                "increment",
                format!("序号应为 {e}（seqRule.step: increment），实际为 {}", c.seq),
            );
        }
        let triggers = self.cfg.accept_triggers();
        let mut accept_at = triggers.contains(&AcceptTrigger::SeqChange).then_some(ts);
        if active == Some(true) {
            if let Some(rise) = self.rise_ts.filter(|r| *r >= c.first_ts) {
                t.phase("activeRise", rise);
                if triggers.contains(&AcceptTrigger::ActiveRise) {
                    accept_at = Some(accept_at.map_or(rise, |a| a.min(rise)));
                }
            }
        }
        if let Some(at) = accept_at {
            t.accept(at);
        }
        if ack == c.seq {
            match self.cfg.ack_clear {
                AckClear::OnCollision => t.collision = true,
                AckClear::None => t.violate(
                    "collision",
                    format!(
                        "新序号与 {} 相同，应答方无法表明已应答（可配置 ackClear: onCollision）",
                        self.cfg.ack
                    ),
                ),
            }
        }
        self.current = Some(t);
    }

    #[allow(clippy::too_many_arguments)]
    fn track(
        &mut self,
        seq: i64,
        ack: i64,
        prev_ack: Option<i64>,
        active: Option<bool>,
        content: Option<&[Option<PlcValue>]>,
        v: &View,
        violated: &[String],
        out: &mut Vec<Output>,
    ) {
        let ts = v.frame.ts;
        if let Some(late) = self.late {
            if ack == late && prev_ack != Some(ack) {
                out.push(log(
                    Level::Warn,
                    None,
                    format!(
                        "{}：超时之后才应答（{} = {late}）",
                        self.key(late),
                        self.cfg.ack
                    ),
                ));
                self.late = None;
            } else if seq != late {
                self.late = None;
            }
        }
        let Some(mut t) = self.current.take() else {
            return;
        };
        if let Some(content) = content.filter(|c| t.request != *c) {
            let changed: Vec<&str> = self
                .cfg
                .request
                .iter()
                .zip(t.request.iter().zip(content))
                .filter(|(_, (a, b))| a != b)
                .map(|(n, _)| n.as_str())
                .collect();
            t.violate(
                "request",
                format!("请求字段 {} 在发布序号之后改变", changed.join("、")),
            );
        }
        if t.collision && Some(ack) == self.ack_none {
            t.collision = false;
            t.phase("ackCleared", ts);
        }
        let published = t.start_ts;
        if ack == t.seq && !t.collision {
            t.phase("acked", ts);
            t.response = v.fields(&self.cfg.response);
            if self.cfg.respond_after == RespondAfter::ActiveFall && active == Some(true) {
                t.violate(
                    "early",
                    format!(
                        "在 {} 回落之前应答（respondAfter: activeFall）",
                        self.cfg.active.as_deref().unwrap_or("active")
                    ),
                );
            }
            if !t.accepted {
                t.violate("unaccepted", "还没有确认收到就应答".into());
            }
            for c in violated {
                t.violate("constraint", format!("应答时违反约束 {c}"));
            }
            let took = show_ms(ts - published);
            out.push(self.finish(t, outcome::COMPLETED, format!("{took} 完成"), ts));
            return;
        }
        if prev_ack != Some(ack) && Some(ack) != self.ack_none && ack != t.seq {
            t.violate(
                "ack",
                format!("{} 写成了 {ack}，不是当前序号 {}", self.cfg.ack, t.seq),
            );
        }
        if let Some(limit) = self.cfg.timeouts.accept {
            if !t.accepted && ts - published > limit.0.as_millis() as i64 {
                t.violate(
                    "acceptTimeout",
                    format!(
                        "发布后 {} 内没有确认收到",
                        show_ms(limit.0.as_millis() as i64)
                    ),
                );
            }
        }
        if let (Some(limit), Some(true), Some(rise)) =
            (self.cfg.timeouts.active_max, active, self.rise_ts)
        {
            let limit = limit.0.as_millis() as i64;
            if t.has("activeRise") && ts - rise > limit {
                t.violate(
                    "activeMax",
                    format!(
                        "{} 保持为 1 超过 {}",
                        self.cfg.active.as_deref().unwrap_or("active"),
                        show_ms(limit)
                    ),
                );
            }
        }
        if let Some(limit) = self.cfg.timeouts.response {
            let limit = limit.0.as_millis() as i64;
            if ts - published > limit {
                let mut message = format!(
                    "等待 {}=={} 超时（{}），{} 停在 {}",
                    self.cfg.ack,
                    t.seq,
                    show_ms(limit),
                    self.cfg.ack,
                    ack
                );
                if let (Some(a), Some(fall)) = (&self.cfg.active, self.fall_ts) {
                    if t.has("activeFall") {
                        message += &format!("；{a} 回落后 {} 内没有应答", show_ms(ts - fall));
                    }
                }
                self.late = Some(t.seq);
                out.push(self.finish(t, outcome::TIMEOUT, message, ts));
                return;
            }
        }
        self.current = Some(t);
    }

    fn status(&self) -> ChannelStatus {
        ChannelStatus::Request {
            name: self.name.clone(),
            seq: self.seq,
            ack: self.ack,
            active: self.active,
            in_flight: self.in_flight().map(Box::new),
            last: self.last.clone().map(Box::new),
            counts: self.counts.clone(),
        }
    }
}

struct Beat {
    signal: String,
    point_id: String,
    timeout: i64,
    value: Option<i64>,
    last_change: Option<i64>,
    alive: bool,
}

impl Beat {
    fn new(signal: &str, point_id: String, timeout: i64) -> Self {
        Self {
            signal: signal.into(),
            point_id,
            timeout,
            value: None,
            last_change: None,
            alive: false,
        }
    }

    fn reset(&mut self) {
        self.value = None;
        self.last_change = None;
        self.alive = false;
    }

    fn observe(&mut self, side: &str, v: &View, out: &mut Vec<Output>) {
        let ts = v.frame.ts;
        let Some(value) = v.int(&self.signal) else {
            return;
        };
        let Some(old) = self.value.replace(value) else {
            self.last_change = Some(ts);
            self.alive = true;
            return;
        };
        let at = Some((self.point_id.as_str(), self.signal.as_str()));
        if old != value {
            self.last_change = Some(ts);
            if !self.alive {
                self.alive = true;
                out.push(log(
                    Level::Info,
                    at,
                    format!("{side}心跳 {} 恢复变化", self.signal),
                ));
            }
        } else if self.alive && self.last_change.is_some_and(|t| ts - t > self.timeout) {
            self.alive = false;
            out.push(log(
                Level::Warn,
                at,
                format!(
                    "{side}心跳 {} 已 {} 没有变化（停在 {value}）",
                    self.signal,
                    show_ms(self.timeout)
                ),
            ));
        }
    }

    fn status(&self) -> BeatStatus {
        BeatStatus {
            signal: self.signal.clone(),
            value: self.value,
            last_change: self.last_change,
            timeout_ms: self.timeout as u64,
            alive: self.alive,
        }
    }
}

struct HeartbeatWatch {
    name: String,
    plc: Option<Beat>,
    pc: Option<Beat>,
}

struct VersionSide {
    signal: String,
    point_id: String,
    value: Option<i64>,
}

struct VersionWatch {
    name: String,
    expected: i64,
    plc: Option<VersionSide>,
    pc: Option<VersionSide>,
}

impl VersionWatch {
    fn observe(&mut self, v: &View, out: &mut Vec<Output>) {
        for (side, s) in [("PLC", &mut self.plc), ("上位机", &mut self.pc)] {
            let Some(s) = s else { continue };
            let Some(value) = v.int(&s.signal) else {
                continue;
            };
            let old = s.value.replace(value);
            if old == Some(value) {
                continue;
            }
            let at = Some((s.point_id.as_str(), s.signal.as_str()));
            if value != self.expected {
                out.push(log(
                    Level::Warn,
                    at,
                    format!(
                        "{side}协议版本 {} = {value}，约定为 {}",
                        s.signal, self.expected
                    ),
                ));
            } else if old.is_some() {
                out.push(log(
                    Level::Info,
                    at,
                    format!("{side}协议版本 {} 与约定一致", s.signal),
                ));
            }
        }
    }

    fn side_status(&self, s: &Option<VersionSide>) -> Option<VersionStatus> {
        s.as_ref().map(|s| VersionStatus {
            signal: s.signal.clone(),
            value: s.value,
            ok: s.value == Some(self.expected),
        })
    }
}

struct HoldWatch {
    name: String,
    signals: Vec<String>,
    values: Vec<Option<PlcValue>>,
}

struct StateWatch {
    name: String,
    cfg: StateChannel,
    point_id: String,
    names: Option<crate::schema::EnumNames>,
    value: Option<i64>,
}

impl StateWatch {
    fn name_of(&self, v: i64) -> Option<&str> {
        self.names.as_ref().and_then(|n| n.name_of(v))
    }

    fn observe(&mut self, v: &View, out: &mut Vec<Output>) {
        let Some(value) = v.int(&self.cfg.signal) else {
            return;
        };
        let Some(old) = self.value.replace(value) else {
            return;
        };
        if old == value {
            return;
        }
        let at = Some((self.point_id.as_str(), self.cfg.signal.as_str()));
        let (Some(from), Some(to)) = (self.name_of(old), self.name_of(value)) else {
            out.push(log(
                Level::Warn,
                at,
                format!(
                    "{}：{} 从 {old} 变为 {value}，不在枚举里",
                    self.name, self.cfg.signal
                ),
            ));
            return;
        };
        if from == to {
            return;
        }
        let allowed = self
            .cfg
            .transitions
            .get(from)
            .is_some_and(|next| next.iter().any(|n| n == to));
        if !allowed {
            out.push(log(
                Level::Warn,
                at,
                format!("{}：非法状态转换 {from} → {to}", self.name),
            ));
        }
    }
}

enum Watch {
    Request(Box<RequestWatch>),
    Heartbeat(HeartbeatWatch),
    Version(VersionWatch),
    Hold(HoldWatch),
    State(StateWatch),
}

struct ConstraintWatch {
    constraint: Constraint,
    false_reads: u32,
}

/// 旁观者的状态机。按轮询顺序喂入 [`Observation`]，产生交互记录和日志；不访问 PLC。
pub struct Monitor {
    interface: String,
    version: i64,
    ids: HashMap<String, String>,
    session: Option<u64>,
    connected: bool,
    last_poll: Option<i64>,
    channels: Vec<Watch>,
    constraints: Vec<ConstraintWatch>,
}

impl Monitor {
    /// 由约定创建。约定有错误时返回检查报告。
    pub fn new(contract: &Contract) -> Result<Self, Report> {
        let report = contract.check();
        if report.has_errors() {
            return Err(report);
        }
        let ids: HashMap<String, String> = contract
            .signals
            .iter()
            .map(|(name, _)| (name.to_string(), contract.point_id(name)))
            .collect();
        let poll_ms = contract.connection.poll_interval_ms as i64;
        let channels = contract
            .channels
            .iter()
            .map(|(name, ch)| match ch {
                Channel::Request(r) => {
                    Watch::Request(Box::new(RequestWatch::new(name, r, contract)))
                }
                Channel::Heartbeat(HeartbeatChannel { plc, pc }) => {
                    Watch::Heartbeat(HeartbeatWatch {
                        name: name.into(),
                        plc: plc.as_ref().map(|b| {
                            Beat::new(
                                &b.signal,
                                ids[&b.signal].clone(),
                                b.timeout.0.as_millis() as i64,
                            )
                        }),
                        pc: pc.as_ref().map(|b| {
                            let period = b.period.0.as_millis() as i64;
                            Beat::new(
                                &b.signal,
                                ids[&b.signal].clone(),
                                (period * 3).max(period + poll_ms * 2),
                            )
                        }),
                    })
                }
                Channel::Version(VersionChannel { plc, pc }) => {
                    let side = |s: &Option<String>| {
                        s.as_ref().map(|s| VersionSide {
                            signal: s.clone(),
                            point_id: ids[s].clone(),
                            value: None,
                        })
                    };
                    Watch::Version(VersionWatch {
                        name: name.into(),
                        expected: contract.version,
                        plc: side(plc),
                        pc: side(pc),
                    })
                }
                Channel::Hold(HoldChannel { signals, .. }) => Watch::Hold(HoldWatch {
                    name: name.into(),
                    signals: signals.clone(),
                    values: vec![None; signals.len()],
                }),
                Channel::State(s) => Watch::State(StateWatch {
                    name: name.into(),
                    cfg: s.clone(),
                    point_id: ids[&s.signal].clone(),
                    names: contract
                        .signals
                        .get(&s.signal)
                        .and_then(|sig| sig.enum_names.clone()),
                    value: None,
                }),
            })
            .collect();
        let constraints = contract
            .constraints
            .iter()
            .filter_map(|text| Constraint::compile(text, contract).ok())
            .map(|constraint| ConstraintWatch {
                constraint,
                false_reads: 0,
            })
            .collect();
        Ok(Self {
            interface: contract.interface.clone(),
            version: contract.version,
            ids,
            session: None,
            connected: false,
            last_poll: None,
            channels,
            constraints,
        })
    }

    pub fn observe(&mut self, observation: &Observation) -> Vec<Output> {
        let mut out = Vec::new();
        match observation {
            Observation::Poll(frame) => {
                if self.connected && self.session != Some(frame.session) {
                    if let Some(old) = self.session {
                        self.link_down(old, frame.ts, &mut out);
                    }
                }
                self.connected = true;
                self.session = Some(frame.session);
                self.last_poll = Some(frame.ts);
                self.poll(frame, &mut out);
            }
            Observation::LinkDown { session, ts } => {
                if self.connected {
                    self.link_down(*session, *ts, &mut out);
                }
            }
        }
        out
    }

    fn link_down(&mut self, session: u64, ts: i64, out: &mut Vec<Output>) {
        self.connected = false;
        for ch in &mut self.channels {
            match ch {
                Watch::Request(r) => r.link_down(session, ts, out),
                Watch::Heartbeat(h) => h
                    .plc
                    .iter_mut()
                    .chain(h.pc.iter_mut())
                    .for_each(Beat::reset),
                Watch::Version(v) => {
                    for s in v.plc.iter_mut().chain(v.pc.iter_mut()) {
                        s.value = None;
                    }
                }
                Watch::Hold(h) => h.values.iter_mut().for_each(|v| *v = None),
                Watch::State(s) => s.value = None,
            }
        }
        for c in &mut self.constraints {
            c.false_reads = 0;
        }
    }

    fn poll(&mut self, frame: &PollFrame, out: &mut Vec<Output>) {
        let v = View {
            frame,
            ids: &self.ids,
        };
        let value_of = |s: &str| v.get(s).cloned();
        let mut violated = Vec::new();
        for c in &mut self.constraints {
            match c.constraint.eval(&value_of) {
                Ok(false) => {
                    violated.push(c.constraint.text.clone());
                    c.false_reads += 1;
                    if c.false_reads == 2 {
                        out.push(log(
                            Level::Warn,
                            None,
                            format!("违反约束 {}", c.constraint.text),
                        ));
                    }
                }
                Ok(true) => {
                    if c.false_reads >= 2 {
                        out.push(log(
                            Level::Info,
                            None,
                            format!("约束 {} 恢复成立", c.constraint.text),
                        ));
                    }
                    c.false_reads = 0;
                }
                Err(_) => {}
            }
        }
        for ch in &mut self.channels {
            match ch {
                Watch::Request(r) => r.observe(&v, &violated, out),
                Watch::Heartbeat(h) => {
                    if let Some(b) = &mut h.plc {
                        b.observe("PLC ", &v, out);
                    }
                    if let Some(b) = &mut h.pc {
                        b.observe("上位机", &v, out);
                    }
                }
                Watch::Version(w) => w.observe(&v, out),
                Watch::Hold(h) => {
                    for (s, slot) in h.signals.iter().zip(h.values.iter_mut()) {
                        if let Some(value) = v.get(s) {
                            *slot = Some(value.clone());
                        }
                    }
                }
                Watch::State(s) => s.observe(&v, out),
            }
        }
    }

    pub fn status(&self) -> MonitorStatus {
        let mut reasons = Vec::new();
        if !self.connected {
            reasons.push("未连接 PLC".to_string());
        }
        let channels: Vec<ChannelStatus> = self
            .channels
            .iter()
            .map(|ch| match ch {
                Watch::Request(r) => r.status(),
                Watch::Heartbeat(h) => ChannelStatus::Heartbeat {
                    name: h.name.clone(),
                    plc: h.plc.as_ref().map(Beat::status),
                    pc: h.pc.as_ref().map(Beat::status),
                },
                Watch::Version(w) => ChannelStatus::Version {
                    name: w.name.clone(),
                    plc: w.side_status(&w.plc),
                    pc: w.side_status(&w.pc),
                },
                Watch::Hold(h) => ChannelStatus::Hold {
                    name: h.name.clone(),
                    values: h
                        .signals
                        .iter()
                        .cloned()
                        .zip(h.values.iter().cloned())
                        .collect(),
                },
                Watch::State(s) => ChannelStatus::State {
                    name: s.name.clone(),
                    value: s.value,
                    state: s.value.and_then(|v| s.name_of(v)).map(str::to_string),
                },
            })
            .collect();
        if self.connected {
            for ch in &channels {
                match ch {
                    ChannelStatus::Heartbeat { plc, pc, .. } => {
                        for b in plc.iter().chain(pc.iter()).filter(|b| !b.alive) {
                            reasons.push(format!("心跳 {} 没有在变化", b.signal));
                        }
                    }
                    ChannelStatus::Version { plc, pc, .. } => {
                        for s in plc.iter().chain(pc.iter()).filter(|s| !s.ok) {
                            reasons.push(match s.value {
                                Some(v) => {
                                    format!("版本 {} = {v}，约定为 {}", s.signal, self.version)
                                }
                                None => format!("还没有读到版本 {}", s.signal),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        MonitorStatus {
            interface: self.interface.clone(),
            version: self.version,
            ready: reasons.is_empty(),
            reasons,
            session: self.session,
            connected: self.connected,
            last_poll: self.last_poll,
            channels,
            violated_constraints: self
                .constraints
                .iter()
                .filter(|c| c.false_reads >= 2)
                .map(|c| c.constraint.text.clone())
                .collect(),
        }
    }
}

/// 交互记录的关联上下文，如宿主的 `cycle_id`，写进 [`TransactionRecord::context`]。
pub type Correlate = Arc<dyn Fn(&TransactionRecord) -> Option<String> + Send + Sync>;

/// 挂在引擎上的旁观者：注册轮询观察者，把交互记录和日志写进引擎的日志库。
pub struct ContractWatch {
    monitor: Arc<Mutex<Monitor>>,
    correlate: Arc<Mutex<Option<Correlate>>>,
    id: ObserverId,
}

impl ContractWatch {
    pub fn attach(engine: &PlcEngine, contract: &Contract) -> Result<Self, Report> {
        let monitor = Arc::new(Mutex::new(Monitor::new(contract)?));
        let correlate: Arc<Mutex<Option<Correlate>>> = Arc::default();
        let logbook = engine.logbook().clone();
        let (m, c) = (monitor.clone(), correlate.clone());
        let id = engine.add_observer(Arc::new(move |o: &Observation| {
            let outputs = m.lock().unwrap().observe(o);
            if outputs.is_empty() {
                return;
            }
            let correlate = c.lock().unwrap().clone();
            for output in outputs {
                match output {
                    Output::Transaction(mut t) => {
                        if let Some(f) = &correlate {
                            t.context = f(&t);
                        }
                        logbook.record_transaction(t);
                    }
                    Output::Log(entry) => logbook.log(entry),
                }
            }
        }));
        Ok(Self {
            monitor,
            correlate,
            id,
        })
    }

    /// 设置交互记录的关联上下文。
    pub fn set_correlation(&self, correlate: Option<Correlate>) {
        *self.correlate.lock().unwrap() = correlate;
    }

    pub fn status(&self) -> MonitorStatus {
        self.monitor.lock().unwrap().status()
    }

    /// 从引擎上摘下。不摘下时旁观者随引擎一直运行。
    pub fn detach(self, engine: &PlcEngine) {
        engine.remove_observer(self.id);
    }
}
