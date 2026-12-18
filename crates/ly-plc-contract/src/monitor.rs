//! 旁观者：只读，对照约定逐轮检查双方的读数，把每次 `request` 交互记成一条交互记录，
//! 把心跳、版本、状态字和约束的问题记成日志。设计见仓库 `docs/design/ai-assisted-plc.md` 第 6 节。
//!
//! 只按轮询读数推进，所有时间取 [`PollFrame::ts`]。两轮读数之间发生的先后无法分辨：同一轮里同时看到的变化，
//! 按对被观察方有利的顺序解释（例如同一轮看到电平回落和回显，不算回落前应答）。

use std::collections::{BTreeMap, HashMap, VecDeque};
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
    AcceptTrigger, AckClear, Channel, Contract, Decline, EnumNames, HeartbeatChannel, HoldChannel,
    IntRange, RequestChannel, RespondAfter, SeqStep, StateChannel, VersionChannel,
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
    /// 没有应答，发起方已发布下一个序号（或同一序号再次置位 `active`）。
    pub const SKIPPED: &str = "skipped";
    /// 链路中断或序号复位，交互没有结束。
    pub const INTERRUPTED: &str = "interrupted";
}

/// 每个请求通道最多暂存多少条尚未用上的关联上下文。
const MAX_CONTEXTS: usize = 256;

/// 旁观者产生的输出：交互记录与日志，由调用方写入日志库。日志的时间是对应轮询的时间。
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
    /// 连着 PLC、写了的各侧版本一致、心跳都确认在变化。
    pub ready: bool,
    /// 不就绪的原因。
    pub reasons: Vec<String>,
    pub session: Option<u64>,
    pub connected: bool,
    pub last_poll: Option<i64>,
    pub channels: Vec<ChannelStatus>,
    /// 当前不成立的约束：与应答字段无关的连续两轮不成立；与应答字段有关的在最近一次应答时不成立。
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

/// 心跳状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BeatState {
    /// 读到了值，但还没见到变化。
    Unverified,
    Alive,
    /// 超过期限没有变化。
    Stopped,
    /// 读不到。
    Unreadable,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BeatStatus {
    pub signal: String,
    pub value: Option<i64>,
    pub last_change: Option<i64>,
    pub timeout_ms: u64,
    pub state: BeatState,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionStatus {
    pub signal: String,
    /// 最近一轮的读数；读不到时为空。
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

/// 时长的简短写法：`850ms`、`3.2s`、`20.0min`。
pub fn show_ms(ms: i64) -> String {
    if ms.abs() < 1000 {
        format!("{ms}ms")
    } else if ms.abs() < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{:.1}min", ms as f64 / 60_000.0)
    }
}

fn log(level: Level, ts: i64, signal: Option<(&str, &str)>, message: String) -> Output {
    let mut entry = LogEntry::new(level, Category::Contract, message);
    entry.ts = ts;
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
    /// 撞号：ack 等于本序号，要先清成 `none` 再回显才算应答。
    collision: bool,
    joined: bool,
    /// 电平回落后改变的请求字段：可能是发起方在预写下一件，交互结束时才算作违规。
    pending_change: Option<String>,
    violations: Vec<String>,
    notes: Vec<String>,
    reported: Vec<&'static str>,
}

impl Txn {
    fn phase(&mut self, name: &str, ts: i64) {
        if !self.has(name) {
            self.phases.push(TransactionPhase {
                name: name.into(),
                ts,
            });
        }
    }

    fn phase_ts(&self, name: &str) -> Option<i64> {
        self.phases.iter().find(|p| p.name == name).map(|p| p.ts)
    }

    fn has(&self, name: &str) -> bool {
        self.phase_ts(name).is_some()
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

    /// `active` 为本次交互置过 1 且还没有回落。
    fn active_high(&self) -> bool {
        self.has("activeRise") && !self.has("activeFall")
    }
}

/// 尚未确认的新请求：序号变化，或同一序号再次置位 `active`，要连续 `stableReads` 轮一致才确认。
struct Candidate {
    seq: i64,
    content: Vec<Option<PlcValue>>,
    first_ts: i64,
    reads: u32,
    /// 由同一序号的电平上升触发。
    by_rise: bool,
    /// 首次读到新序号时 `active` 仍为 1（上一轮和这一轮都是 1）。
    while_active: bool,
    rise_ts: Option<i64>,
    /// 候选期间 ack 等于新序号。
    collided: bool,
    cleared_ts: Option<i64>,
}

struct RequestWatch {
    name: String,
    cfg: RequestChannel,
    triggers: Vec<AcceptTrigger>,
    seq_none: Option<i64>,
    ack_none: Option<i64>,
    seq_domain: Option<IntRange>,
    /// 与本通道应答字段有关的约束：下标与原文。
    constraints: Vec<(usize, String)>,
    baseline: bool,
    seq: Option<i64>,
    ack: Option<i64>,
    active: Option<bool>,
    last_ts: Option<i64>,
    candidate: Option<Candidate>,
    current: Option<Txn>,
    last: Option<TransactionRecord>,
    /// 超时结束、尚未等到应答的序号：之后回显时记一条迟到日志。
    late: Option<i64>,
    /// 本轮回显完成的交互 ID。
    acked_now: Option<String>,
    contexts: VecDeque<(i64, String)>,
    counts: BTreeMap<String, u64>,
}

impl RequestWatch {
    fn new(
        name: &str,
        cfg: &RequestChannel,
        c: &Contract,
        constraints: Vec<(usize, String)>,
    ) -> Self {
        let seq = c.signals.get(&cfg.seq);
        Self {
            name: name.into(),
            cfg: cfg.clone(),
            triggers: cfg.accept_triggers(),
            seq_none: seq.and_then(|s| s.none),
            ack_none: c.signals.get(&cfg.ack).and_then(|s| s.none),
            seq_domain: seq.and_then(seq_domain),
            constraints,
            baseline: false,
            seq: None,
            ack: None,
            active: None,
            last_ts: None,
            candidate: None,
            current: None,
            last: None,
            late: None,
            acked_now: None,
            contexts: VecDeque::new(),
            counts: BTreeMap::new(),
        }
    }

    fn active_name(&self) -> &str {
        self.cfg.active.as_deref().unwrap_or("active")
    }

    fn key(&self, seq: i64) -> String {
        format!("{}#{seq}", self.name)
    }

    fn correlate(&mut self, seq: i64, context: String) {
        self.contexts.retain(|(s, _)| *s != seq);
        self.contexts.push_back((seq, context));
        while self.contexts.len() > MAX_CONTEXTS {
            self.contexts.pop_front();
        }
    }

    fn context_of(&self, seq: i64) -> Option<String> {
        self.contexts
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, c)| c.clone())
    }

    fn start(&self, seq: i64, session: u64, ts: i64, content: Vec<Option<PlcValue>>) -> Txn {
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
            pending_change: None,
            violations: Vec::new(),
            notes: Vec::new(),
            reported: Vec::new(),
        }
    }

    fn record(
        &self,
        t: &Txn,
        outcome: &str,
        message: String,
        end_ts: Option<i64>,
    ) -> TransactionRecord {
        let mut parts = vec![format!("{}：{message}", self.key(t.seq))];
        if t.joined {
            parts.push("旁观开始时已在进行，发布时间不准".into());
        }
        parts.extend(t.violations.iter().cloned());
        parts.extend(t.notes.iter().cloned());
        let mut phases = t.phases.clone();
        phases.sort_by_key(|p| p.ts);
        TransactionRecord {
            id: 0,
            channel: self.name.clone(),
            seq: Some(t.seq),
            session: t.session,
            start_ts: t.start_ts,
            end_ts,
            outcome: outcome.into(),
            message: parts.join("；"),
            phases,
            request: to_map(&self.cfg.request, &t.request),
            response: to_map(&self.cfg.response, &t.response),
            context: self.context_of(t.seq),
        }
    }

    fn finish(&mut self, mut t: Txn, outcome: &str, message: String, end_ts: i64) -> Output {
        if matches!(outcome, outcome::COMPLETED | outcome::TIMEOUT) {
            if let Some(changed) = t.pending_change.take() {
                t.violate("request", format!("请求字段 {changed} 在发布序号之后改变"));
            }
        }
        let outcome = if outcome == outcome::COMPLETED && !t.violations.is_empty() {
            outcome::VIOLATION
        } else {
            outcome
        };
        let record = self.record(&t, outcome, message, Some(end_ts));
        self.contexts.retain(|(s, _)| *s != t.seq);
        *self.counts.entry(outcome.into()).or_default() += 1;
        self.last = Some(record.clone());
        Output::Transaction(record)
    }

    fn in_flight(&self) -> Option<TransactionRecord> {
        let t = self.current.as_ref()?;
        let message = t.violations.join("；");
        let mut record = self.record(t, "inFlight", String::new(), None);
        record.message = message;
        record.response = Map::new();
        Some(record)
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
        self.baseline = false;
        self.candidate = None;
        self.late = None;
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

    /// 旁观开始（含重连后）的第一轮：已发布、还没有应答的序号按进行中的交互接着看。
    fn begin(
        &mut self,
        seq: i64,
        ack: i64,
        active: Option<bool>,
        content: Vec<Option<PlcValue>>,
        v: &View,
    ) {
        let ts = v.frame.ts;
        self.baseline = true;
        self.seq = Some(seq);
        self.ack = Some(ack);
        self.active = active;
        if Some(seq) == self.seq_none || self.current.is_some() {
            return;
        }
        // ack 等于序号且电平仍为 1：按约定只能在回落后应答，所以这是撞号的新一件，不是已应答的旧件。
        let collided = ack == seq
            && active == Some(true)
            && self.cfg.respond_after == RespondAfter::ActiveFall
            && self.cfg.ack_clear == AckClear::OnCollision;
        if ack != seq || collided {
            let mut t = self.start(seq, v.frame.session, ts, content);
            t.joined = true;
            t.accepted = true;
            t.collision = collided;
            if active == Some(true) {
                t.phase("activeRise", ts);
            }
            self.current = Some(t);
        }
    }

    fn observe(&mut self, v: &View, violated: &[bool], out: &mut Vec<Output>) {
        self.acked_now = None;
        let ts = v.frame.ts;
        let readings = (|| {
            let seq = v.int(&self.cfg.seq)?;
            let ack = v.int(&self.cfg.ack)?;
            let active = match &self.cfg.active {
                Some(a) => Some(v.bool(a)?),
                None => None,
            };
            Some((seq, ack, active))
        })();
        let Some((seq, ack, active)) = readings else {
            // 读不到关键信号：去抖要重新数。
            self.candidate = None;
            return;
        };
        let content = v.fields(&self.cfg.request);
        if !self.baseline {
            self.begin(seq, ack, active, content, v);
            self.last_ts = Some(ts);
            return;
        }

        let prev_active = std::mem::replace(&mut self.active, active);
        let rose = prev_active == Some(false) && active == Some(true);
        let fell = prev_active == Some(true) && active == Some(false);
        let prev_ack = self.ack.replace(ack);

        let by_seq = Some(seq) != self.seq;
        let by_rise = !by_seq
            && rose
            && self.triggers.contains(&AcceptTrigger::ActiveRise)
            && self.current.as_ref().is_none_or(|t| t.has("activeRise"));
        let mut candidate = self
            .candidate
            .take()
            .filter(|c| c.seq == seq && (!c.by_rise || (!by_seq && active == Some(true))));
        if candidate.is_none() && (by_seq || by_rise) {
            candidate = Some(Candidate {
                seq,
                content: content.clone(),
                first_ts: ts,
                reads: 0,
                by_rise,
                while_active: by_seq && prev_active == Some(true) && active == Some(true),
                rise_ts: None,
                collided: false,
                cleared_ts: None,
            });
        }
        if let Some(c) = candidate.as_mut() {
            if c.content == content {
                c.reads += 1;
            } else {
                c.content = content.clone();
                c.reads = 1;
            }
            if rose {
                c.rise_ts.get_or_insert(ts);
            }
            if ack == c.seq {
                c.collided = true;
            } else if c.collided && Some(ack) == self.ack_none && c.cleared_ts.is_none() {
                c.cleared_ts = Some(ts);
            }
        }

        // 候选期间：回落属于进行中的交互，上升属于候选。
        if let Some(t) = self.current.as_mut() {
            if fell && t.has("activeRise") {
                t.phase("activeFall", ts);
            }
            if rose && candidate.is_none() && !t.has("activeRise") {
                t.phase("activeRise", ts);
                if self.triggers.contains(&AcceptTrigger::ActiveRise) {
                    t.accept(ts);
                }
            }
        }
        let check_fields = candidate.is_none().then_some(content.as_slice());
        self.track(seq, ack, prev_ack, active, check_fields, v, violated, out);

        match candidate {
            Some(c) if c.reads >= self.cfg.stable_reads.max(1) => {
                self.confirm(c, ack, active, v.frame.session, ts, out)
            }
            c => self.candidate = c,
        }
        self.last_ts = Some(ts);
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
        if let Some(mut old) = self.current.take() {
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
                        self.active_name(),
                        c.seq
                    ),
                )
            } else {
                let next = if c.by_rise {
                    format!("{} 再次置 1", self.active_name())
                } else {
                    format!("发起方已发布序号 {}", c.seq)
                };
                (
                    outcome::SKIPPED,
                    format!(
                        "没有应答（{} 停在 {}），{next}",
                        self.cfg.ack,
                        self.ack.map_or("--".into(), |a| a.to_string()),
                    ),
                )
            };
            if outcome == outcome::SKIPPED && self.cfg.decline == Decline::Forbidden {
                old.violate("decline", "约定不允许跳过（decline: forbidden）".into());
            }
            out.push(self.finish(old, outcome, message, c.first_ts));
        }
        if Some(c.seq) == self.seq_none {
            return;
        }
        let mut t = self.start(c.seq, session, c.first_ts, c.content);
        if !c.by_rise {
            if let Some(e) = self.expected_after(prev).filter(|e| *e != c.seq) {
                t.violate(
                    "increment",
                    format!("序号应为 {e}（seqRule.step: increment），实际为 {}", c.seq),
                );
            }
        }
        let rise = if c.by_rise {
            Some(c.first_ts)
        } else {
            c.rise_ts
        };
        if let (Some(rise), Some(true)) = (rise, active) {
            t.phase("activeRise", rise);
        }
        let accepted = (!c.by_rise && self.triggers.contains(&AcceptTrigger::SeqChange))
            || (t.has("activeRise") && self.triggers.contains(&AcceptTrigger::ActiveRise));
        if accepted {
            t.accept(ts);
        }
        if c.collided {
            match (self.cfg.ack_clear, c.cleared_ts) {
                (_, Some(cleared)) => t.phase("ackCleared", cleared),
                (AckClear::OnCollision, None) => t.collision = ack == c.seq,
                (AckClear::None, None) => t.violate(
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
        violated: &[bool],
        out: &mut Vec<Output>,
    ) {
        let ts = v.frame.ts;
        if let Some(late) = self.late {
            if ack == late && prev_ack != Some(ack) {
                out.push(log(
                    Level::Warn,
                    ts,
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
        if let Some(content) = content {
            if t.request.as_slice() == content {
                t.pending_change = None;
            } else {
                let changed: Vec<&str> = self
                    .cfg
                    .request
                    .iter()
                    .zip(t.request.iter().zip(content))
                    .filter(|(_, (a, b))| a != b)
                    .map(|(n, _)| n.as_str())
                    .collect();
                let changed = changed.join("、");
                if active == Some(true) {
                    t.violate("request", format!("请求字段 {changed} 在发布序号之后改变"));
                } else {
                    t.pending_change = Some(changed);
                }
            }
        }
        if t.collision && Some(ack) == self.ack_none {
            t.collision = false;
            t.phase("ackCleared", ts);
        }
        let published = t.start_ts;
        let response_limit = self.cfg.timeouts.response.map(|l| l.0.as_millis() as i64);
        if ack == t.seq && !t.collision {
            t.phase("acked", ts);
            t.response = v.fields(&self.cfg.response);
            if self.cfg.respond_after == RespondAfter::ActiveFall && t.active_high() {
                t.violate(
                    "early",
                    format!(
                        "在 {} 回落之前应答（respondAfter: activeFall）",
                        self.active_name()
                    ),
                );
            }
            if !t.accepted {
                t.violate("unaccepted", "还没有确认收到就应答".into());
            }
            let broken: Vec<&str> = self
                .constraints
                .iter()
                .filter(|(i, _)| violated.get(*i) == Some(&true))
                .map(|(_, text)| text.as_str())
                .collect();
            if !broken.is_empty() {
                t.violate(
                    "constraint",
                    format!("应答时违反约束 {}", broken.join("、")),
                );
            }
            if let Some(limit) = response_limit.filter(|l| ts - published > *l) {
                t.notes.push(format!(
                    "回显发生在应答期限 {} 前后的同一个轮询间隔内（读到时已超出 {}），无法确定是否超时",
                    show_ms(limit),
                    show_ms(ts - published - limit)
                ));
            }
            let message = format!("{} 完成", show_ms(ts - published));
            let key = self.key(t.seq);
            out.push(self.finish(t, outcome::COMPLETED, message, ts));
            self.acked_now = Some(key);
            return;
        }
        if prev_ack != Some(ack) && Some(ack) != self.ack_none && ack != t.seq {
            t.violate(
                "ack",
                format!("{} 写成了 {ack}，不是当前序号 {}", self.cfg.ack, t.seq),
            );
        }
        // 期限只在本轮之前的读数也已超出时才算违反：本轮看到的变化可能发生在期限之前。
        let prev_ts = self.last_ts.unwrap_or(ts);
        if let Some(limit) = self.cfg.timeouts.accept {
            let limit = limit.0.as_millis() as i64;
            if !t.accepted && prev_ts - published > limit {
                t.violate(
                    "acceptTimeout",
                    format!("发布后 {} 内没有确认收到", show_ms(limit)),
                );
            }
        }
        if let (Some(limit), Some(rise)) = (self.cfg.timeouts.active_max, t.phase_ts("activeRise"))
        {
            let limit = limit.0.as_millis() as i64;
            let held_until = if t.has("activeFall") {
                None
            } else {
                Some(prev_ts)
            };
            if held_until.is_some_and(|h| h - rise > limit) {
                t.violate(
                    "activeMax",
                    format!("{} 保持为 1 超过 {}", self.active_name(), show_ms(limit)),
                );
            }
        }
        if let Some(limit) = response_limit {
            if ts - published > limit {
                let mut message = format!(
                    "等待 {}=={} 超时（{}），{} 停在 {}",
                    self.cfg.ack,
                    t.seq,
                    show_ms(limit),
                    self.cfg.ack,
                    ack
                );
                if let Some(fall) = t.phase_ts("activeFall") {
                    message += &format!(
                        "；{} 回落后 {} 内没有应答",
                        self.active_name(),
                        show_ms(ts - fall)
                    );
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
    state: Option<BeatState>,
}

impl Beat {
    fn new(signal: &str, point_id: String, timeout: i64) -> Self {
        Self {
            signal: signal.into(),
            point_id,
            timeout,
            value: None,
            last_change: None,
            state: None,
        }
    }

    fn reset(&mut self) {
        self.value = None;
        self.last_change = None;
        self.state = None;
    }

    fn observe(&mut self, side: &str, v: &View, out: &mut Vec<Output>) {
        let ts = v.frame.ts;
        let Some(value) = v.int(&self.signal) else {
            // 读不到时重新开始确认：恢复后要再看到变化才算在跳。
            self.value = None;
            self.state = Some(BeatState::Unreadable);
            return;
        };
        let at = Some((self.point_id.as_str(), self.signal.as_str()));
        let Some(old) = self.value.replace(value) else {
            self.last_change = Some(ts);
            if self.state != Some(BeatState::Stopped) {
                self.state = Some(BeatState::Unverified);
            }
            return;
        };
        if old != value {
            self.last_change = Some(ts);
            if self.state == Some(BeatState::Stopped) {
                out.push(log(
                    Level::Info,
                    ts,
                    at,
                    format!("{side}心跳 {} 恢复变化", self.signal),
                ));
            }
            self.state = Some(BeatState::Alive);
        } else if self.state != Some(BeatState::Stopped)
            && self.last_change.is_some_and(|t| ts - t > self.timeout)
        {
            self.state = Some(BeatState::Stopped);
            out.push(log(
                Level::Warn,
                ts,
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
            state: self.state.unwrap_or(BeatState::Unverified),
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
    /// 最近一次记过日志的读数，避免读失败后恢复时重复记。
    logged: Option<i64>,
}

struct VersionWatch {
    name: String,
    expected: i64,
    plc: Option<VersionSide>,
    pc: Option<VersionSide>,
}

impl VersionWatch {
    fn observe(&mut self, v: &View, out: &mut Vec<Output>) {
        let ts = v.frame.ts;
        for (side, s) in [("PLC ", &mut self.plc), ("上位机", &mut self.pc)] {
            let Some(s) = s else { continue };
            s.value = v.int(&s.signal);
            let Some(value) = s.value else { continue };
            let old = s.logged.replace(value);
            if old == Some(value) {
                continue;
            }
            let at = Some((s.point_id.as_str(), s.signal.as_str()));
            if value != self.expected {
                out.push(log(
                    Level::Warn,
                    ts,
                    at,
                    format!(
                        "{side}协议版本 {} = {value}，约定为 {}",
                        s.signal, self.expected
                    ),
                ));
            } else if old.is_some() {
                out.push(log(
                    Level::Info,
                    ts,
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
    names: Option<EnumNames>,
    value: Option<i64>,
}

impl StateWatch {
    fn name_of(&self, v: i64) -> Option<&str> {
        self.names.as_ref().and_then(|n| n.name_of(v))
    }

    fn observe(&mut self, v: &View, out: &mut Vec<Output>) {
        let ts = v.frame.ts;
        let Some(value) = v.int(&self.cfg.signal) else {
            return;
        };
        let old = self.value.replace(value);
        if old == Some(value) {
            return;
        }
        let at = Some((self.point_id.as_str(), self.cfg.signal.as_str()));
        let Some(to) = self.name_of(value) else {
            out.push(log(
                Level::Warn,
                ts,
                at,
                format!("{}：{} = {value}，不在枚举里", self.name, self.cfg.signal),
            ));
            return;
        };
        let Some(from) = old.and_then(|o| self.name_of(o)) else {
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
                ts,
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
    /// 引用了某个请求通道的应答字段：只在回显时判断（写入应答的过程中可能暂时不成立）。
    on_answer: bool,
    false_reads: u32,
    /// 最近一次回显时不成立。
    answered_false: bool,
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
        let compiled: Vec<Constraint> = contract
            .constraints
            .iter()
            .filter_map(|text| Constraint::compile(text, contract).ok())
            .collect();
        let answers: Vec<&String> = contract
            .channels
            .iter()
            .filter_map(|(_, ch)| match ch {
                Channel::Request(r) => Some(r.response.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        let constraints: Vec<ConstraintWatch> = compiled
            .into_iter()
            .map(|constraint| ConstraintWatch {
                on_answer: constraint
                    .expr
                    .signals()
                    .iter()
                    .any(|s| answers.iter().any(|a| a == s)),
                constraint,
                false_reads: 0,
                answered_false: false,
            })
            .collect();
        let poll_ms = contract.connection.poll_interval_ms as i64;
        let channels = contract
            .channels
            .iter()
            .map(|(name, ch)| match ch {
                Channel::Request(r) => {
                    let related = constraints
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| {
                            c.on_answer
                                && c.constraint
                                    .expr
                                    .signals()
                                    .iter()
                                    .any(|s| r.response.iter().any(|f| f == s))
                        })
                        .map(|(i, c)| (i, c.constraint.text.clone()))
                        .collect();
                    Watch::Request(Box::new(RequestWatch::new(name, r, contract, related)))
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
                            logged: None,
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

    /// 把宿主的关联上下文（如 `cycle_id`）关联到交互 `channel#seq`，写进它的 [`TransactionRecord::context`]。
    /// 在交互结束之前调用；同一序号再次关联时覆盖。通道不是 `request` 通道时返回 `false`。
    pub fn correlate(&mut self, channel: &str, seq: i64, context: impl Into<String>) -> bool {
        for ch in &mut self.channels {
            if let Watch::Request(r) = ch {
                if r.name == channel {
                    r.correlate(seq, context.into());
                    return true;
                }
            }
        }
        false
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
                        s.logged = None;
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
        let ts = frame.ts;
        let v = View {
            frame,
            ids: &self.ids,
        };
        let value_of = |s: &str| v.get(s).cloned();
        let mut violated = Vec::with_capacity(self.constraints.len());
        for c in &mut self.constraints {
            let result = c.constraint.eval(&value_of);
            violated.push(result == Ok(false));
            if c.on_answer {
                continue;
            }
            match result {
                Ok(false) => {
                    c.false_reads += 1;
                    if c.false_reads == 2 {
                        out.push(log(
                            Level::Warn,
                            ts,
                            None,
                            format!("违反约束 {}", c.constraint.text),
                        ));
                    }
                }
                Ok(true) => {
                    if c.false_reads >= 2 {
                        out.push(log(
                            Level::Info,
                            ts,
                            None,
                            format!("约束 {} 恢复成立", c.constraint.text),
                        ));
                    }
                    c.false_reads = 0;
                }
                // 读不到值：还没报出来的连续计数中断；已经报了的等它恢复成立再记。
                Err(_) if c.false_reads < 2 => c.false_reads = 0,
                Err(_) => {}
            }
        }
        for ch in &mut self.channels {
            match ch {
                Watch::Request(r) => {
                    r.observe(&v, &violated, out);
                    if let Some(key) = r.acked_now.clone() {
                        for &(i, _) in &r.constraints {
                            let c = &mut self.constraints[i];
                            c.answered_false = violated[i];
                            if violated[i] {
                                out.push(log(
                                    Level::Warn,
                                    ts,
                                    None,
                                    format!("{key}：应答时违反约束 {}", c.constraint.text),
                                ));
                            }
                        }
                    }
                }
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
                        *slot = v.get(s).cloned();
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
                        for b in plc.iter().chain(pc.iter()) {
                            let why = match b.state {
                                BeatState::Alive => continue,
                                BeatState::Unverified => "还没有确认在变化",
                                BeatState::Stopped => "没有在变化",
                                BeatState::Unreadable => "读不到",
                            };
                            reasons.push(format!("心跳 {} {why}", b.signal));
                        }
                    }
                    ChannelStatus::Version { plc, pc, .. } => {
                        for s in plc.iter().chain(pc.iter()).filter(|s| !s.ok) {
                            reasons.push(match s.value {
                                Some(v) => {
                                    format!("版本 {} = {v}，约定为 {}", s.signal, self.version)
                                }
                                None => format!("读不到版本 {}", s.signal),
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
                .filter(|c| {
                    if c.on_answer {
                        c.answered_false
                    } else {
                        c.false_reads >= 2
                    }
                })
                .map(|c| c.constraint.text.clone())
                .collect(),
        }
    }
}

/// 挂在引擎上的旁观者：注册轮询观察者，把交互记录和日志写进引擎的日志库。
///
/// 观察者在引擎持有驱动锁时运行，只做内存里的状态推进和投递日志，不调用宿主代码。
pub struct ContractWatch {
    monitor: Arc<Mutex<Monitor>>,
    id: ObserverId,
}

impl ContractWatch {
    pub fn attach(engine: &PlcEngine, contract: &Contract) -> Result<Self, Report> {
        let monitor = Arc::new(Mutex::new(Monitor::new(contract)?));
        let logbook = engine.logbook().clone();
        let m = monitor.clone();
        let id = engine.add_observer(Arc::new(move |o: &Observation| {
            let outputs = m.lock().unwrap().observe(o);
            for output in outputs {
                match output {
                    Output::Transaction(t) => logbook.record_transaction(t),
                    Output::Log(entry) => logbook.log(entry),
                }
            }
        }));
        Ok(Self { monitor, id })
    }

    /// 见 [`Monitor::correlate`]。
    pub fn correlate(&self, channel: &str, seq: i64, context: impl Into<String>) -> bool {
        self.monitor
            .lock()
            .unwrap()
            .correlate(channel, seq, context)
    }

    pub fn status(&self) -> MonitorStatus {
        self.monitor.lock().unwrap().status()
    }

    /// 从引擎上摘下。不摘下时旁观者随引擎一直运行。
    pub fn detach(self, engine: &PlcEngine) {
        engine.remove_observer(self.id);
    }
}
