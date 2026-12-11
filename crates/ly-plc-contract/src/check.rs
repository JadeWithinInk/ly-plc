use std::collections::HashMap;
use std::fmt;

use ly_plc::{resolve, DataType, Location, ProtocolKind};

use crate::expr;
use crate::schema::{
    AcceptTrigger, AckClear, Channel, Contract, IntRange, RespondAfter, Side, Signal,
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

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn region_len(t: DataType, len: u32) -> Option<u32> {
    match t {
        DataType::String => Some(len + 2),
        DataType::SmartString => Some(len + 1),
        DataType::Bytes => Some(len),
        _ => None,
    }
}

struct Checker<'a> {
    c: &'a Contract,
    report: Report,
    locations: Vec<(&'a str, Location)>,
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
                self.error(&at, "信号名只能包含字母、数字、下划线，且不能以数字开头");
            }
            self.signal_values(&at, s);
            self.signal_location(&at, name, s);
        }
        let locs = std::mem::take(&mut self.locations);
        for (i, (a, la)) in locs.iter().enumerate() {
            for (b, lb) in &locs[i + 1..] {
                if overlaps(la, lb) {
                    self.error(format!("signals.{b}"), format!("地址与信号「{a}」重叠"));
                }
            }
        }
    }

    fn signal_values(&mut self, at: &str, s: &Signal) {
        let bounds = int_bounds(s.data_type);
        let sized = matches!(
            s.data_type,
            DataType::String | DataType::SmartString | DataType::Bytes
        );
        match (sized, s.len) {
            (true, None) => self.error(at, "string / smartString / bytes 需要写 len"),
            (false, Some(_)) => self.error(
                format!("{at}.len"),
                "只有 string / smartString / bytes 能写 len",
            ),
            _ => {}
        }
        if let Some(names) = &s.enum_names {
            let at = format!("{at}.enum");
            if bounds.is_none() {
                self.error(&at, "只有整数类型能写枚举");
            }
            let b = bounds.unwrap_or(IntRange {
                lo: i64::MIN,
                hi: i64::MAX,
            });
            for (i, (r, n)) in names.0.iter().enumerate() {
                if r.lo > r.hi {
                    self.error(&at, format!("区间 {r} 下限大于上限"));
                } else if !(b.contains(r.lo) && b.contains(r.hi)) {
                    self.error(&at, format!("取值 {r} 超出类型范围 {b}"));
                }
                if !is_ident(n) {
                    self.error(&at, format!("枚举名「{n}」只能包含字母、数字、下划线"));
                }
                for (r2, _) in &names.0[..i] {
                    if r.overlaps(r2) {
                        self.error(&at, format!("取值 {r} 与 {r2} 重叠"));
                    }
                }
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
        if let Some(expected) = s.len.and_then(|n| region_len(s.data_type, n)) {
            if loc.len != expected {
                self.error(
                    format!("{at}.len"),
                    format!("len 与地址「{address}」不一致"),
                );
            }
        }
        self.locations.push((name, loc));
    }

    fn signal(&mut self, at: &str, name: &str) -> Option<&'a Signal> {
        let found = self.c.signals.get(name);
        if found.is_none() {
            self.error(at, format!("信号「{name}」不存在"));
        }
        found
    }

    fn writer_is(&mut self, at: &str, name: &str, side: Side) -> Option<&'a Signal> {
        let s = self.signal(at, name)?;
        if s.writer != side {
            self.error(
                at,
                format!("信号「{name}」由 {} 写，这里需要由 {side} 写", s.writer),
            );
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

    fn channels(&mut self) {
        let c = self.c;
        let mut pc_beats = 0;
        for (name, ch) in c.channels.iter() {
            let at = format!("channels.{name}");
            if !is_ident(name) {
                self.error(&at, "通道名只能包含字母、数字、下划线，且不能以数字开头");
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
                        if b.timeout.0.is_zero() {
                            self.error(&at, "timeout 必须大于 0");
                        }
                        self.own(&at, name, &b.signal);
                    }
                    if let Some(b) = &h.pc {
                        pc_beats += 1;
                        let at = format!("{at}.pc");
                        if let Some(s) = self.writer_is(&at, &b.signal, Side::Pc) {
                            self.integer(&at, &b.signal, s);
                        }
                        if b.period.0.is_zero() {
                            self.error(&at, "period 必须大于 0");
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
                        if let Some(s) = self.writer_is(&at, signal, side) {
                            match int_bounds(s.data_type) {
                                Some(b) if !b.contains(c.version) => self.error(
                                    &at,
                                    format!("版本号 {} 超出信号「{signal}」的类型范围", c.version),
                                ),
                                Some(_) => {}
                                None => self.integer(&at, signal, s),
                            }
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
    }

    fn request(&mut self, at: &str, name: &'a str, r: &'a crate::schema::RequestChannel) {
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
        if let (Some(s), Some(a)) = (seq, ack) {
            if s.data_type != a.data_type {
                self.error(format!("{at}.ack"), "ack 与 seq 的类型必须相同");
            }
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
        if let Some(accept_ack) = &r.accept_ack {
            let at = format!("{at}.acceptAck");
            if let (Some(s), Some(q)) = (self.writer_is(&at, accept_ack, resp), seq) {
                if s.data_type != q.data_type {
                    self.error(&at, "acceptAck 与 seq 的类型必须相同");
                }
            }
            self.own(&at, name, accept_ack);
        }
        if r.stable_reads == 0 {
            self.error(format!("{at}.stableReads"), "至少为 1");
        }
        if let Some(s) = seq {
            let at = format!("{at}.seqRule");
            for (what, v) in [("start", r.seq_rule.start), ("wrapTo", r.seq_rule.wrap_to)] {
                if int_bounds(s.data_type).is_some_and(|b| !b.contains(v))
                    || s.range.is_some_and(|b| !b.contains(v))
                {
                    self.error(&at, format!("{what} = {v} 超出 seq 的取值范围"));
                }
                if s.none == Some(v) {
                    self.error(&at, format!("{what} 不能等于 seq 的 none"));
                }
            }
        }
        if r.ack_clear == AckClear::OnCollision && ack.is_some_and(|a| a.none.is_none()) {
            self.error(
                format!("{at}.ackClear"),
                format!("onCollision 需要信号「{}」写明 none", r.ack),
            );
        }
        if r.timeouts.response.is_none() {
            self.warn(format!("{at}.timeouts.response"), "应答期限待定");
        }
    }

    fn constraints(&mut self) {
        for (i, text) in self.c.constraints.iter().enumerate() {
            let at = format!("constraints[{i}]");
            match expr::parse(text).and_then(|e| expr::bind(&e, self.c)) {
                Ok(_) => {}
                Err(e) => self.error(at, format!("「{text}」：{e}")),
            }
        }
    }
}

fn overlaps(a: &Location, b: &Location) -> bool {
    if a.area != b.area {
        return false;
    }
    let bytes = a.start < b.start + b.len.max(1) && b.start < a.start + a.len.max(1);
    match (a.bit, b.bit) {
        (Some(x), Some(y)) => a.start == b.start && x == y,
        _ => bytes,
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
        locations: Vec::new(),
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
