use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use ly_plc::protocol::Unit;
use ly_plc::{resolve, DataType, Location, ProtocolKind};

use crate::expr;
use crate::schema::{
    AcceptTrigger, AckClear, Channel, Contract, EnumNames, IntRange, Millis, RequestChannel,
    RespondAfter, SeqStep, Side, Signal,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    /// 出问题的位置，如 `signals.partSeq.enum`、`channels.part.ack`。
    pub at: String,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub diagnostics: Vec<Diagnostic>,
}

impl Report {
    pub fn has_errors(&self) -> bool {
        self.errors().next().is_some()
    }

    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for d in &self.diagnostics {
            let level = match d.severity {
                Severity::Error => "错误",
                Severity::Warning => "警告",
            };
            writeln!(f, "{level} {}: {}", d.at, d.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for Report {}

/// 整数类型的取值范围；非整数类型为 `None`。
pub(crate) fn int_bounds(t: DataType) -> Option<IntRange> {
    let (lo, hi) = match t {
        DataType::U8 => (0, u8::MAX as i64),
        DataType::I8 => (i8::MIN as i64, i8::MAX as i64),
        DataType::U16 => (0, u16::MAX as i64),
        DataType::I16 => (i16::MIN as i64, i16::MAX as i64),
        DataType::U32 => (0, u32::MAX as i64),
        DataType::I32 => (i32::MIN as i64, i32::MAX as i64),
        _ => return None,
    };
    Some(IntRange { lo, hi })
}

/// 信号、通道、枚举名：标识符，且不能是表达式关键字 `true` / `false`。
pub(crate) fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(s, "true" | "false")
}

const NAME_RULE: &str = "只能包含字母、数字、下划线，不能以数字开头，也不能是 true / false";

/// `len` 的取值范围与对应的区域字节数（S7：STRING 另含 2 字节头，200 SMART 字符串另含 1 字节）。
fn sized(t: DataType) -> Option<(IntRange, u32)> {
    match t {
        DataType::String => Some((IntRange { lo: 1, hi: 254 }, 2)),
        DataType::SmartString => Some((IntRange { lo: 1, hi: 254 }, 1)),
        DataType::Bytes => Some((IntRange { lo: 1, hi: 256 }, 0)),
        _ => None,
    }
}

/// 序号的有效取值：声明的 `range`（缺省为类型范围），去掉 `none`。
fn seq_domain(s: &Signal) -> Option<IntRange> {
    s.range.or(int_bounds(s.data_type))
}

struct Placed<'a> {
    name: &'a str,
    writer: Side,
    loc: Location,
}

struct Checker<'a> {
    c: &'a Contract,
    report: Report,
    placed: Vec<Placed<'a>>,
    /// 被 request / heartbeat 通道占用的信号 → 占用它的通道。
    owned: HashMap<&'a str, &'a str>,
}

impl<'a> Checker<'a> {
    fn push(&mut self, severity: Severity, at: impl Into<String>, message: impl Into<String>) {
        self.report.diagnostics.push(Diagnostic {
            severity,
            at: at.into(),
            message: message.into(),
        });
    }

    fn error(&mut self, at: impl Into<String>, message: impl Into<String>) {
        self.push(Severity::Error, at, message);
    }

    fn warn(&mut self, at: impl Into<String>, message: impl Into<String>) {
        self.push(Severity::Warning, at, message);
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.c.connection.poll_interval_ms)
    }

    fn contract(&mut self) {
        if self.c.interface.trim().is_empty() {
            self.error("interface", "接口名不能为空");
        }
        if !self.c.points.id.contains("{signal}") {
            self.error(
                "points.id",
                "点位 ID 模板必须包含 {signal}，否则各信号的 ID 相同",
            );
        }
    }

    fn signals(&mut self) {
        let c = self.c;
        for (name, s) in c.signals.iter() {
            let at = format!("signals.{name}");
            if !is_ident(name) {
                self.error(&at, format!("信号名{NAME_RULE}"));
            }
            self.signal_values(&at, s);
            self.signal_location(&at, name, s);
        }
        let placed = std::mem::take(&mut self.placed);
        for (i, a) in placed.iter().enumerate() {
            for b in &placed[i + 1..] {
                if let Some(problem) = conflict(a, b) {
                    self.error(format!("signals.{}", b.name), problem);
                }
            }
        }
    }

    fn signal_values(&mut self, at: &str, s: &Signal) {
        let bounds = int_bounds(s.data_type);
        match (sized(s.data_type), s.len) {
            (Some(_), None) => self.error(at, "string / smartString / bytes 需要写 len"),
            (Some((range, _)), Some(n)) if !range.contains(n as i64) => {
                self.error(format!("{at}.len"), format!("len 需在 {range} 之间"))
            }
            (None, Some(_)) => self.error(
                format!("{at}.len"),
                "只有 string / smartString / bytes 能写 len",
            ),
            _ => {}
        }
        if let Some(names) = &s.enum_names {
            let at = format!("{at}.enum");
            match bounds {
                None => self.error(&at, "只有整数类型能写枚举"),
                Some(b) => self.enum_names(&at, b, names),
            }
        }
        if let Some(r) = s.range {
            match bounds {
                None => self.error(format!("{at}.range"), "只有整数类型能写 range"),
                Some(_) if r.lo > r.hi => self.error(format!("{at}.range"), "下限大于上限"),
                Some(b) if !(b.contains(r.lo) && b.contains(r.hi)) => {
                    self.error(format!("{at}.range"), format!("超出类型范围 {b}"))
                }
                _ => {}
            }
        }
        if let Some(v) = s.none {
            match bounds {
                None => self.error(format!("{at}.none"), "只有整数类型能写 none"),
                Some(b) if !b.contains(v) => {
                    self.error(format!("{at}.none"), format!("超出类型范围 {b}"))
                }
                _ => {}
            }
        }
    }

    fn enum_names(&mut self, at: &str, b: IntRange, names: &EnumNames) {
        if names.0.is_empty() {
            self.error(at, "枚举至少要有一个取值");
        }
        for (i, (r, n)) in names.0.iter().enumerate() {
            if r.lo > r.hi {
                self.error(at, format!("区间 {r} 下限大于上限"));
            } else if !(b.contains(r.lo) && b.contains(r.hi)) {
                self.error(at, format!("取值 {r} 超出类型范围 {b}"));
            }
            if !is_ident(n) {
                self.error(at, format!("枚举名「{n}」{NAME_RULE}"));
            }
            for (r2, _) in &names.0[..i] {
                if r.overlaps(r2) {
                    self.error(at, format!("取值 {r} 与 {r2} 重叠"));
                }
            }
        }
    }

    fn signal_location(&mut self, at: &str, name: &'a str, s: &Signal) {
        if s.address.is_some() && s.offset.is_some() {
            self.error(at, "address 与 offset 只能写一个");
            return;
        }
        if s.address.is_none() && s.offset.is_none() {
            self.error(at, "缺少 address 或 offset（自动布局尚未支持）");
            return;
        }
        if s.offset.is_some() {
            if self.c.connection.protocol != ProtocolKind::S7 {
                self.error(format!("{at}.offset"), "offset 只用于 S7");
                return;
            }
            if self.c.layout.area(s.writer).is_none() {
                self.error(
                    format!("{at}.offset"),
                    format!("写 offset 需要 layout.{} 指定数据区", s.writer),
                );
                return;
            }
        }
        let Some(address) = signal_address(self.c, s) else {
            return;
        };
        let loc = match resolve(&self.c.connection, &address, s.data_type) {
            Ok(loc) => loc,
            Err(e) => {
                self.error(at, format!("地址「{address}」：{e}"));
                return;
            }
        };
        if s.writer == Side::Pc && !loc.writable {
            self.error(at, format!("由 PC 写，但地址「{address}」所在区域只读"));
        }
        if let (Some((range, header)), Some(n)) = (sized(s.data_type), s.len) {
            if range.contains(n as i64) && loc.len != n + header {
                self.error(
                    format!("{at}.len"),
                    format!("len 与地址「{address}」不一致"),
                );
            }
        }
        self.placed.push(Placed {
            name,
            writer: s.writer,
            loc,
        });
    }

    fn signal(&mut self, at: &str, name: &str) -> Option<&'a Signal> {
        let found = self.c.signals.get(name);
        if found.is_none() {
            self.error(at, format!("信号「{name}」不存在"));
        }
        found
    }

    /// 通道用到的信号：必须存在、由 `side` 写、参与轮询（旁观者依赖周期读数）。
    fn writer_is(&mut self, at: &str, name: &str, side: Side) -> Option<&'a Signal> {
        let s = self.signal(at, name)?;
        if s.writer != side {
            self.error(
                at,
                format!("信号「{name}」由 {} 写，这里需要由 {side} 写", s.writer),
            );
        }
        if !s.poll {
            self.error(at, format!("信号「{name}」被通道使用，不能设 poll: false"));
        }
        Some(s)
    }

    fn integer(&mut self, at: &str, name: &str, s: &Signal) {
        if int_bounds(s.data_type).is_none() {
            self.error(at, format!("信号「{name}」需要是整数类型"));
        }
    }

    fn own(&mut self, at: &str, channel: &'a str, signal: &'a str) {
        match self.owned.insert(signal, channel) {
            Some(prev) if prev != channel => {
                self.error(at, format!("信号「{signal}」已被通道「{prev}」占用"))
            }
            Some(_) => self.error(at, format!("信号「{signal}」在本通道中出现了多次")),
            None => {}
        }
    }

    fn positive(&mut self, at: &str, what: &str, d: Option<Millis>) {
        if d.is_some_and(|d| d.0.is_zero()) {
            self.error(at, format!("{what} 必须大于 0"));
        }
    }

    fn channels(&mut self) {
        let c = self.c;
        let mut pc_beats = 0;
        let mut holds = Vec::new();
        for (name, ch) in c.channels.iter() {
            let at = format!("channels.{name}");
            if !is_ident(name) {
                self.error(&at, format!("通道名{NAME_RULE}"));
            }
            match ch {
                Channel::Request(r) => self.request(&at, name, r),
                Channel::Heartbeat(h) => {
                    if h.plc.is_none() && h.pc.is_none() {
                        self.error(&at, "plc 与 pc 至少写一个");
                    }
                    if let Some(b) = &h.plc {
                        let at = format!("{at}.plc");
                        if let Some(s) = self.writer_is(&at, &b.signal, Side::Plc) {
                            self.integer(&at, &b.signal, s);
                        }
                        if b.timeout.0 <= self.poll_interval() {
                            self.error(&at, "timeout 必须大于轮询周期，否则来不及读到变化");
                        }
                        self.own(&at, name, &b.signal);
                    }
                    if let Some(b) = &h.pc {
                        pc_beats += 1;
                        let at = format!("{at}.pc");
                        if let Some(s) = self.writer_is(&at, &b.signal, Side::Pc) {
                            self.integer(&at, &b.signal, s);
                        }
                        if b.period.0 < self.poll_interval() {
                            self.error(
                                &at,
                                "period 不能小于轮询周期（引擎在每轮轮询时才检查是否翻转）",
                            );
                        }
                        self.own(&at, name, &b.signal);
                    }
                }
                Channel::Version(v) => {
                    if v.plc.is_none() && v.pc.is_none() {
                        self.error(&at, "plc 与 pc 至少写一个");
                    }
                    for (side, signal) in [(Side::Plc, &v.plc), (Side::Pc, &v.pc)] {
                        let Some(signal) = signal else { continue };
                        let at = format!("{at}.{side}");
                        let Some(s) = self.writer_is(&at, signal, side) else {
                            continue;
                        };
                        match seq_domain(s) {
                            Some(b) if !b.contains(c.version) => self.error(
                                &at,
                                format!("版本号 {} 超出信号「{signal}」的取值范围 {b}", c.version),
                            ),
                            Some(_) => {}
                            None => self.integer(&at, signal, s),
                        }
                    }
                }
                Channel::Hold(h) => {
                    if h.signals.is_empty() {
                        self.error(&at, "signals 不能为空");
                    }
                    for signal in &h.signals {
                        self.writer_is(&format!("{at}.signals"), signal, h.by);
                    }
                    holds.push((at, &h.signals));
                }
                Channel::State(st) => {
                    let Some(s) = self.signal(&format!("{at}.signal"), &st.signal) else {
                        continue;
                    };
                    let Some(names) = &s.enum_names else {
                        self.error(
                            format!("{at}.signal"),
                            format!("信号「{}」需要有枚举", st.signal),
                        );
                        continue;
                    };
                    if !s.poll {
                        self.error(
                            format!("{at}.signal"),
                            format!("信号「{}」被通道使用，不能设 poll: false", st.signal),
                        );
                    }
                    for (from, targets) in st.transitions.iter() {
                        for state in std::iter::once(from).chain(targets.iter().map(String::as_str))
                        {
                            if !names.has_name(state) {
                                self.error(
                                    format!("{at}.transitions"),
                                    format!("「{state}」不是信号「{}」的枚举名", st.signal),
                                );
                            }
                        }
                    }
                }
            }
        }
        if pc_beats > 1 {
            self.error("channels", "PC 侧心跳只能有一个（引擎只支持一个心跳点位）");
        }
        // hold 会重写信号，不能碰 request / heartbeat 负责写的信号；与 version 共用、被 state 观察不受限。
        for (at, signals) in holds {
            for signal in signals {
                if let Some(owner) = self.owned.get(signal.as_str()) {
                    let owner = owner.to_string();
                    self.error(
                        format!("{at}.signals"),
                        format!("信号「{signal}」由通道「{owner}」负责写，hold 不能重写它"),
                    );
                }
            }
        }
    }

    fn request(&mut self, at: &str, name: &'a str, r: &'a RequestChannel) {
        let init = r.initiator;
        let resp = init.other();
        let seq = self.writer_is(&format!("{at}.seq"), &r.seq, init);
        let ack = self.writer_is(&format!("{at}.ack"), &r.ack, resp);
        if let Some(s) = seq {
            self.integer(&format!("{at}.seq"), &r.seq, s);
        }
        if let Some(s) = ack {
            self.integer(&format!("{at}.ack"), &r.ack, s);
        }
        self.own(&format!("{at}.seq"), name, &r.seq);
        self.own(&format!("{at}.ack"), name, &r.ack);
        for f in &r.request {
            self.writer_is(&format!("{at}.request"), f, init);
            self.own(&format!("{at}.request"), name, f);
        }
        for f in &r.response {
            self.writer_is(&format!("{at}.response"), f, resp);
            self.own(&format!("{at}.response"), name, f);
        }
        if let Some(active) = &r.active {
            let at = format!("{at}.active");
            if let Some(s) = self.writer_is(&at, active, init) {
                if s.data_type != DataType::Bool {
                    self.error(&at, format!("信号「{active}」需要是 bool"));
                }
            }
            self.own(&at, name, active);
        } else {
            if r.accept_triggers().contains(&AcceptTrigger::ActiveRise) {
                self.error(format!("{at}.accept"), "activeRise 需要配置 active");
            }
            if r.respond_after == RespondAfter::ActiveFall {
                self.error(format!("{at}.respondAfter"), "activeFall 需要配置 active");
            }
            if r.timeouts.active_max.is_some() {
                self.error(
                    format!("{at}.timeouts.activeMax"),
                    "activeMax 需要配置 active",
                );
            }
        }
        let accept_ack = r.accept_ack.as_ref().and_then(|a| {
            let at = format!("{at}.acceptAck");
            let s = self.writer_is(&at, a, resp);
            self.own(&at, name, a);
            s.map(|s| (a.as_str(), s))
        });
        if r.stable_reads == 0 {
            self.error(format!("{at}.stableReads"), "至少为 1");
        }
        if let Some(s) = seq {
            self.seq_rule(&format!("{at}.seqRule"), r, s);
            let echoes = [
                Some(("ack", r.ack.as_str(), ack)),
                accept_ack.map(|(n, s)| ("acceptAck", n, Some(s))),
            ];
            for (role, signal, echo) in echoes.into_iter().flatten() {
                if let Some(e) = echo {
                    self.echo(&format!("{at}.{role}"), role, signal, e, &r.seq, s);
                }
            }
        }
        if r.ack_clear == AckClear::OnCollision && ack.is_some_and(|a| a.none.is_none()) {
            self.error(
                format!("{at}.ackClear"),
                format!("onCollision 需要信号「{}」写明 none", r.ack),
            );
        }
        let t = &r.timeouts;
        self.positive(&format!("{at}.timeouts.response"), "response", t.response);
        self.positive(
            &format!("{at}.timeouts.activeMax"),
            "activeMax",
            t.active_max,
        );
        self.positive(&format!("{at}.timeouts.accept"), "accept", t.accept);
        if t.response.is_none() {
            self.warn(format!("{at}.timeouts.response"), "应答期限待定");
        }
    }

    fn seq_rule(&mut self, at: &str, r: &RequestChannel, s: &Signal) {
        let Some(domain) = seq_domain(s) else { return };
        for (what, v) in [("start", r.seq_rule.start), ("wrapTo", r.seq_rule.wrap_to)] {
            if !domain.contains(v) {
                self.error(at, format!("{what} = {v} 超出 seq 的取值范围 {domain}"));
            }
            if s.none == Some(v) {
                self.error(at, format!("{what} 不能等于 seq 的 none"));
            }
        }
        if r.seq_rule.step == SeqStep::Increment {
            let lo = r.seq_rule.start.min(r.seq_rule.wrap_to);
            if s.none.is_some_and(|n| lo <= n && n <= domain.hi) {
                self.error(
                    at,
                    format!(
                        "递增会经过 seq 的 none（{}），把 none 放到 {lo}..={} 之外",
                        s.none.unwrap(),
                        domain.hi
                    ),
                );
            }
        }
    }

    /// 回显序号的信号（ack / acceptAck）：类型与 seq 相同，范围能装下全部有效序号，`none` 不是有效序号。
    fn echo(&mut self, at: &str, role: &str, name: &str, e: &Signal, seq_name: &str, seq: &Signal) {
        if e.data_type != seq.data_type {
            self.error(at, format!("{role} 与 seq 的类型必须相同"));
            return;
        }
        let (Some(domain), Some(echo_domain)) = (seq_domain(seq), seq_domain(e)) else {
            return;
        };
        if !(echo_domain.contains(domain.lo) && echo_domain.contains(domain.hi)) {
            self.error(
                at,
                format!("信号「{name}」的取值范围 {echo_domain} 装不下「{seq_name}」的全部序号 {domain}"),
            );
        }
        if let Some(n) = e.none {
            if domain.contains(n) && seq.none != Some(n) {
                self.error(
                    at,
                    format!("信号「{name}」的 none（{n}）也是有效序号，清除后无法与应答区分"),
                );
            }
        }
    }

    fn constraints(&mut self) {
        for (i, text) in self.c.constraints.iter().enumerate() {
            let at = format!("constraints[{i}]");
            if let Err(e) = expr::parse(text).and_then(|e| expr::bind(&e, self.c)) {
                self.error(at, format!("「{text}」：{e}"));
            }
        }
    }
}

/// 两个信号的地址冲突：区域重叠（同一字节的不同 S7 位不算）；或在 Modbus / MC 的同一个字里由不同写入方各写一位——
/// 写位要读出整个字再写回，会覆盖对方在两步之间的更新。
fn conflict(a: &Placed, b: &Placed) -> Option<String> {
    let (la, lb) = (&a.loc, &b.loc);
    if la.area != lb.area {
        return None;
    }
    let bytes = la.start < lb.start + lb.len.max(1) && lb.start < la.start + la.len.max(1);
    match (la.bit, lb.bit) {
        (Some(x), Some(y)) if la.start == lb.start && x == y => {
            Some(format!("地址与信号「{}」重叠", a.name))
        }
        (Some(_), Some(_))
            if la.start == lb.start && la.area.unit == Unit::Word && a.writer != b.writer =>
        {
            Some(format!(
                "与信号「{}」在同一个字里由不同写入方写位，写位会读改写整个字，可能覆盖对方的更新",
                a.name
            ))
        }
        (Some(_), Some(_)) => None,
        _ if bytes => Some(format!("地址与信号「{}」重叠", a.name)),
        _ => None,
    }
}

/// 信号的绝对地址：`address` 原样，`offset` 拼上写入方的数据区。
pub(crate) fn signal_address(c: &Contract, s: &Signal) -> Option<String> {
    if let Some(a) = &s.address {
        return Some(a.trim().to_string());
    }
    let offset = s.offset.as_ref()?;
    let area = c.layout.area(s.writer)?;
    Some(format!("DB{}.{}", area.db, offset.trim()))
}

pub(crate) fn check(c: &Contract) -> Report {
    let mut k = Checker {
        c,
        report: Report::default(),
        placed: Vec::new(),
        owned: HashMap::new(),
    };
    k.contract();
    k.signals();
    k.channels();
    k.constraints();
    if !k.report.has_errors() {
        if let Err(e) = crate::generate::plc_config(c).validate() {
            k.error("points", format!("生成的点位配置未通过校验：{e}"));
        }
    }
    k.report
}
