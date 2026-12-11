//! 边界情况与 PR #7 审查发现的问题。

use ly_plc::PlcValue;
use ly_plc_contract::{expr, Contract, Severity};

fn errors(yaml: &str) -> Vec<(String, String)> {
    Contract::from_yaml(yaml)
        .unwrap_or_else(|e| panic!("{e}"))
        .check()
        .diagnostics
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| (d.at, d.message))
        .collect()
}

fn has(errors: &[(String, String)], at: &str, needle: &str) -> bool {
    errors.iter().any(|(a, m)| a == at && m.contains(needle))
}

/// 一个 S7 请求通道，`{seq}` / `{ack}` / `{extra}` 由用例替换。
fn request(seq: &str, ack: &str, extra: &str) -> String {
    format!(
        r#"
interface: demo
version: 1
connection: {{ protocol: s7, host: 127.0.0.1, port: 102 }}
signals:
  seq: {{ type: u16, writer: plc, address: DB1.DBW0, {seq} }}
  ack: {{ type: u16, writer: pc, address: DB2.DBW0, {ack} }}
channels:
  r:
    pattern: request
    initiator: plc
    seq: seq
    ack: ack
    timeouts: {{ response: 1s }}
{extra}"#
    )
}

fn signals(protocol: &str, signals: &str) -> String {
    format!(
        "interface: demo\nversion: 1\nconnection: {{ protocol: {protocol}, host: 127.0.0.1 }}\nsignals:\n{signals}"
    )
}

// ---- 溢出不 panic ----

#[test]
fn huge_durations_are_parse_errors() {
    let yaml =
        request("none: 0", "none: 0", "").replace("response: 1s", "response: 18446744073709552s");
    let e = Contract::from_yaml(&yaml).unwrap_err();
    assert!(e.contains("过大"), "{e}");
}

#[test]
fn huge_string_lengths_are_reported() {
    let e = errors(&signals(
        "s7",
        "  s: { type: string, len: 4294967295, writer: plc, address: DB1.DBB4.1 }\n",
    ));
    assert!(has(&e, "signals.s.len", "1..=254"), "{e:?}");
}

// ---- 序号与哨兵 ----

#[test]
fn ack_none_must_not_be_a_valid_sequence_number() {
    let e = errors(&request("range: 1..=10, none: 0", "none: 5", ""));
    assert!(has(&e, "channels.r.ack", "也是有效序号"), "{e:?}");
    assert!(errors(&request("range: 1..=10, none: 0", "none: 0", "")).is_empty());
}

#[test]
fn ack_range_must_cover_the_sequence_numbers() {
    let e = errors(&request(
        "range: 1..=10, none: 0",
        "range: 0..=5, none: 0",
        "",
    ));
    assert!(has(&e, "channels.r.ack", "装不下"), "{e:?}");
}

#[test]
fn accept_ack_follows_the_same_rules() {
    let yaml = request("none: 0", "none: 0", "")
        .replace(
            "channels:",
            "  got: { type: u16, writer: pc, address: DB2.DBW2, none: 7 }\nchannels:",
        )
        .replace("ack: ack\n", "ack: ack\n    acceptAck: got\n");
    let e = errors(&yaml);
    assert!(has(&e, "channels.r.acceptAck", "也是有效序号"), "{e:?}");
}

#[test]
fn incrementing_sequences_must_not_pass_through_none() {
    let e = errors(
        &request("range: 1..=10, none: 5", "none: 0", "")
            .replace("seq: seq\n", "seq: seq\n    seqRule: { step: increment }\n"),
    );
    assert!(has(&e, "channels.r.seqRule", "递增会经过"), "{e:?}");
}

// ---- 地址冲突 ----

#[test]
fn word_register_bits_written_by_different_sides_conflict() {
    let e = errors(&signals(
        "modbusTcp",
        "  a: { type: bool, writer: plc, address: HR0.0 }\n  b: { type: bool, writer: pc, address: HR0.1 }\n",
    ));
    assert!(has(&e, "signals.b", "读改写"), "{e:?}");
    let e = errors(&signals(
        "mc",
        "  a: { type: bool, writer: plc, address: D100.0 }\n  b: { type: bool, writer: pc, address: D100.1 }\n",
    ));
    assert!(has(&e, "signals.b", "读改写"), "{e:?}");
}

#[test]
fn bits_that_cannot_clobber_each_other_are_fine() {
    for (protocol, a, b) in [
        (
            "modbusTcp",
            "writer: pc, address: HR0.0",
            "writer: pc, address: HR0.1",
        ),
        (
            "s7",
            "writer: plc, address: DB1.DBX0.0",
            "writer: pc, address: DB1.DBX0.1",
        ),
    ] {
        let yaml = signals(
            protocol,
            &format!("  a: {{ type: bool, {a} }}\n  b: {{ type: bool, {b} }}\n"),
        );
        assert!(errors(&yaml).is_empty(), "{protocol}: {:?}", errors(&yaml));
    }
}

#[test]
fn modbus_words_overlap_by_register_count() {
    let ok = signals(
        "modbusTcp",
        "  a: { type: u16, writer: pc, address: HR0 }\n  b: { type: u16, writer: pc, address: HR1 }\n",
    );
    assert!(errors(&ok).is_empty());
    let e = errors(&signals(
        "modbusTcp",
        "  a: { type: u32, writer: pc, address: HR0 }\n  b: { type: u16, writer: pc, address: HR1 }\n",
    ));
    assert!(has(&e, "signals.b", "重叠"), "{e:?}");
}

#[test]
fn s7_aliases_overlap() {
    let e = errors(&signals(
        "s7",
        "  a: { type: u16, writer: plc, address: DB1.DBW0 }\n  b: { type: u8, writer: plc, address: V1 }\n",
    ));
    assert!(has(&e, "signals.b", "重叠"), "V 区就是 DB1：{e:?}");
}

// ---- 通道角色 ----

#[test]
fn hold_cannot_rewrite_signals_owned_by_other_channels() {
    let yaml = request(
        "none: 0",
        "none: 0",
        "  h:\n    pattern: hold\n    signals: [ack]\n",
    );
    let e = errors(&yaml);
    assert!(has(&e, "channels.h.signals", "由通道「r」负责写"), "{e:?}");
}

#[test]
fn channel_signals_must_be_polled() {
    let e = errors(&request("none: 0, poll: false", "none: 0", ""));
    assert!(has(&e, "channels.r.seq", "poll: false"), "{e:?}");
}

#[test]
fn zero_timeouts_are_rejected() {
    let e = errors(&request("none: 0", "none: 0", "").replace("response: 1s", "response: 0ms"));
    assert!(has(&e, "channels.r.timeouts.response", "大于 0"), "{e:?}");
}

#[test]
fn heartbeats_must_fit_the_poll_interval() {
    let yaml = signals(
        "s7",
        "  hb: { type: i16, writer: pc, address: DB2.DBW0 }\n  pb: { type: i16, writer: plc, address: DB1.DBW0 }\nchannels:\n  beat:\n    pattern: heartbeat\n    plc: { signal: pb, timeout: 200ms }\n    pc: { signal: hb, period: 100ms }\n",
    )
    .replace("host: 127.0.0.1", "host: 127.0.0.1, pollIntervalMs: 200");
    let e = errors(&yaml);
    assert!(has(&e, "channels.beat.pc", "轮询周期"), "{e:?}");
    assert!(has(&e, "channels.beat.plc", "轮询周期"), "{e:?}");
}

#[test]
fn version_respects_the_declared_range_and_may_be_one_sided() {
    let base = signals(
        "s7",
        "  v: { type: u8, writer: plc, address: DB1.DBB0, range: 1..=10 }\nchannels:\n  ver: { pattern: version, plc: v }\n",
    );
    assert!(errors(&base).is_empty(), "只写一侧是允许的");
    let e = errors(&base.replace("version: 1", "version: 11"));
    assert!(has(&e, "channels.ver.plc", "1..=10"), "{e:?}");
}

#[test]
fn state_needs_at_least_one_enum_value() {
    let e = errors(&signals(
        "s7",
        "  st: { type: u8, writer: plc, address: DB1.DBB0, enum: {} }\nchannels:\n  s: { pattern: state, signal: st }\n",
    ));
    assert!(has(&e, "signals.st.enum", "至少"), "{e:?}");
}

// ---- 解析 ----

#[test]
fn misspelled_connection_fields_are_parse_errors() {
    for (field, path) in [
        ("pollIntervallMs: 1", "connection.pollIntervallMs"),
        ("s7: { pduSzie: 1 }", "connection.s7.pduSzie"),
    ] {
        let yaml = signals("s7", "  a: { type: u8, writer: plc, address: DB1.DBB0 }\n")
            .replace("host: 127.0.0.1", &format!("host: 127.0.0.1, {field}"));
        let e = Contract::from_yaml(&yaml).unwrap_err();
        assert!(e.contains(path), "{e}");
    }
}

#[test]
fn true_and_false_are_reserved() {
    let e = errors(&signals(
        "s7",
        "  true: { type: bool, writer: plc, address: DB1.DBX0.0 }\n  m: { type: u8, writer: plc, address: DB1.DBB1, enum: { 0: false } }\n",
    ));
    assert!(has(&e, "signals.true", "true / false"), "{e:?}");
    assert!(has(&e, "signals.m.enum", "true / false"), "{e:?}");
}

// ---- 表达式 ----

fn demo() -> Contract {
    Contract::from_yaml(&signals(
        "s7",
        "  code: { type: i16, writer: pc, address: DB2.DBW0, enum: { 0: none, 2..=9: ng } }\n  busy: { type: bool, writer: plc, address: DB1.DBX0.0 }\n  speed: { type: f32, writer: plc, address: DB1.DBD2 }\n",
    ))
    .unwrap()
}

fn eval(text: &str, value_of: &dyn Fn(&str) -> Option<PlcValue>) -> Result<bool, String> {
    expr::bind(&expr::parse(text)?, &demo())?.eval(value_of)
}

#[test]
fn integers_compare_exactly() {
    assert_eq!(
        eval("9007199254740992 == 9007199254740993", &|_| None),
        Ok(false)
    );
    assert!(expr::parse("99999999999999999999 == 1")
        .unwrap_err()
        .contains("超出范围"));
}

#[test]
fn readings_of_the_wrong_type_are_errors_not_answers() {
    let nan = |_: &str| Some(PlcValue::Float(f64::NAN));
    assert!(eval("code != ng", &nan).is_err());
    assert!(eval("code != 1", &nan).is_err());
    assert!(eval("speed > 1", &nan).is_err(), "NaN 无法比较");
    let text = |_: &str| Some(PlcValue::Text("x".into()));
    assert!(eval("busy", &text).is_err());
    let int = |_: &str| Some(PlcValue::Int(3));
    assert_eq!(eval("speed > 2.5", &int), Ok(true), "浮点信号可以读成整数");
    assert_eq!(eval("code == ng", &int), Ok(true));
}

#[test]
fn deep_nesting_is_rejected() {
    let bangs = format!("{}busy", "!".repeat(expr::MAX_DEPTH + 1));
    assert!(expr::parse(&bangs).unwrap_err().contains("嵌套"));
    let parens = format!("{}busy{}", "(".repeat(100), ")".repeat(100));
    assert!(expr::parse(&parens).unwrap_err().contains("嵌套"));
    let ok = format!("{}busy", "!".repeat(expr::MAX_DEPTH));
    assert!(expr::parse(&ok).is_ok());
}

#[test]
fn literal_and_operator_boundaries() {
    for (text, ok) in [
        ("speed > -0.5", true),
        ("speed > -.5", false),
        ("speed > 1.", false),
        ("speed > 1.2.3", false),
        ("speed > 1e3", false),
        ("code = 1", false),
        ("code == 1 &", false),
        ("", false),
        ("busy busy", false),
    ] {
        assert_eq!(expr::parse(text).is_ok(), ok, "{text}");
    }
    let busy = |b: bool| move |_: &str| Some(PlcValue::Bool(b));
    assert_eq!(
        eval("!busy == true", &busy(true)),
        Ok(false),
        "!(busy == true)"
    );
    assert_eq!(eval("!busy != true", &busy(true)), Ok(true));
    assert_eq!(
        eval("busy || busy && !busy", &busy(true)),
        Ok(true),
        "&& 优先于 ||"
    );
}
