use ly_plc::PlcValue;
use ly_plc_contract::{expr, Contract, Severity};

const BASE: &str = r#"
interface: demo
version: 3
connection: { protocol: s7, host: 127.0.0.1, port: 102 }
layout: { plc: { db: 10 }, pc: { db: 20 } }
signals:
  reqSeq:  { type: u16, writer: plc, offset: DBW0, none: 0 }
  recipe:  { type: u16, writer: plc, offset: DBW2 }
  busy:    { type: bool, writer: plc, offset: DBX4.0 }
  ackSeq:  { type: u16, writer: pc, offset: DBW0, none: 0 }
  result:  { type: u16, writer: pc, offset: DBW2, enum: { 0: none, 1: ok, 2..=9: ng } }
  label:   { type: string, len: 10, writer: pc, offset: DBB4.10 }
  plcBeat: { type: i16, writer: plc, offset: DBW6 }
  pcBeat:  { type: i16, writer: pc, offset: DBW20 }
channels:
  inspect:
    pattern: request
    initiator: plc
    seq: reqSeq
    request: [recipe]
    response: [result]
    ack: ackSeq
    timeouts: { response: 3s }
  beat:
    pattern: heartbeat
    plc: { signal: plcBeat, timeout: 2s }
    pc: { signal: pcBeat, period: 500ms }
"#;

fn errors(yaml: &str) -> Vec<(String, String)> {
    let contract = Contract::from_yaml(yaml).unwrap_or_else(|e| panic!("{e}"));
    contract
        .check()
        .diagnostics
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| (d.at, d.message))
        .collect()
}

fn with(replace: &[(&str, &str)]) -> String {
    let mut s = BASE.to_string();
    for (from, to) in replace {
        assert!(s.contains(from), "BASE 里没有「{from}」");
        s = s.replacen(from, to, 1);
    }
    s
}

fn has(errors: &[(String, String)], at: &str, needle: &str) -> bool {
    errors.iter().any(|(a, m)| a == at && m.contains(needle))
}

#[test]
fn base_contract_is_clean() {
    let report = Contract::from_yaml(BASE).unwrap().check();
    assert!(report.diagnostics.is_empty(), "{report}");
    let config = Contract::from_yaml(BASE).unwrap().plc_config().unwrap();
    assert_eq!(config.points[0].address, "DB10.DBW0");
    assert_eq!(config.points[3].address, "DB20.DBW0");
    assert_eq!(config.heartbeat.point_id.as_deref(), Some("pcBeat"));
    assert!(!config.points[7].log_changes, "心跳信号默认不记值变化");
}

#[test]
fn channel_roles_must_match_the_writer() {
    let e = errors(&with(&[
        ("seq: reqSeq", "seq: ackSeq"),
        ("ack: ackSeq", "ack: reqSeq"),
    ]));
    assert!(has(&e, "channels.inspect.seq", "由 pc 写"), "{e:?}");
    assert!(has(&e, "channels.inspect.ack", "由 plc 写"), "{e:?}");
    let e = errors(&with(&[("response: [result]", "response: [recipe]")]));
    assert!(has(&e, "channels.inspect.response", "由 plc 写"), "{e:?}");
}

#[test]
fn a_signal_belongs_to_one_channel() {
    let e = errors(&with(&[("signal: pcBeat", "signal: ackSeq")]));
    assert!(
        has(&e, "channels.beat.pc", "已被通道「inspect」占用"),
        "{e:?}"
    );
}

#[test]
fn active_options_require_an_active_signal() {
    let e = errors(&with(&[(
        "ack: ackSeq",
        "ack: ackSeq\n    accept: activeRise\n    respondAfter: activeFall",
    )]));
    assert!(has(&e, "channels.inspect.accept", "active"), "{e:?}");
    assert!(has(&e, "channels.inspect.respondAfter", "active"), "{e:?}");
    let e = errors(&with(&[("ack: ackSeq", "ack: ackSeq\n    active: recipe")]));
    assert!(has(&e, "channels.inspect.active", "bool"), "{e:?}");
    assert!(has(&e, "channels.inspect.active", "出现了多次"), "{e:?}");
}

#[test]
fn ack_clear_needs_the_none_value() {
    let e = errors(&with(&[
        ("ack: ackSeq", "ack: ackSeq\n    ackClear: onCollision"),
        (
            "ackSeq:  { type: u16, writer: pc, offset: DBW0, none: 0 }",
            "ackSeq:  { type: u16, writer: pc, offset: DBW0 }",
        ),
    ]));
    assert!(has(&e, "channels.inspect.ackClear", "none"), "{e:?}");
}

#[test]
fn seq_rule_stays_inside_the_seq_range() {
    let e = errors(&with(&[(
        "seq: reqSeq",
        "seq: reqSeq\n    seqRule: { start: 0, wrapTo: 70000 }",
    )]));
    assert!(
        has(&e, "channels.inspect.seqRule", "wrapTo = 70000"),
        "{e:?}"
    );
    let e = errors(&with(&[(
        "reqSeq:  { type: u16, writer: plc, offset: DBW0, none: 0 }",
        "reqSeq:  { type: u16, writer: plc, offset: DBW0, none: 1 }",
    )]));
    assert!(has(&e, "channels.inspect.seqRule", "none"), "{e:?}");
}

#[test]
fn overlapping_addresses_are_rejected() {
    let e = errors(&with(&[("offset: DBW2 }", "offset: DBW1 }")]));
    assert!(has(&e, "signals.recipe", "重叠"), "{e:?}");
    let e = errors(&with(&[("offset: DBX4.0", "offset: DBX0.3")]));
    assert!(has(&e, "signals.busy", "重叠"), "{e:?}");
}

#[test]
fn bits_in_the_same_byte_do_not_overlap() {
    let yaml = with(&[(
        "  plcBeat:",
        "  busy2:   { type: bool, writer: plc, offset: DBX4.1 }\n  plcBeat:",
    )]);
    assert!(errors(&yaml).is_empty(), "{:?}", errors(&yaml));
}

#[test]
fn string_length_must_match_the_address() {
    let e = errors(&with(&[("len: 10,", "len: 12,")]));
    assert!(has(&e, "signals.label.len", "不一致"), "{e:?}");
    let e = errors(&with(&[("len: 10, ", "")]));
    assert!(has(&e, "signals.label", "需要写 len"), "{e:?}");
}

#[test]
fn offset_needs_a_layout_area() {
    let e = errors(&with(&[(
        "layout: { plc: { db: 10 }, pc: { db: 20 } }",
        "layout: { plc: { db: 10 } }",
    )]));
    assert!(has(&e, "signals.ackSeq.offset", "layout.pc"), "{e:?}");
}

#[test]
fn pc_written_signals_need_a_writable_area() {
    let yaml = r#"
interface: demo
version: 1
connection: { protocol: modbusTcp, host: 127.0.0.1 }
signals:
  out: { type: u16, writer: pc, address: IR0 }
"#;
    assert!(
        has(&errors(yaml), "signals.out", "只读"),
        "{:?}",
        errors(yaml)
    );
}

#[test]
fn enums_are_checked() {
    let e = errors(&with(&[("2..=9: ng", "2..=9: ng, 5: bad, 70000: huge")]));
    assert!(has(&e, "signals.result.enum", "重叠"), "{e:?}");
    assert!(has(&e, "signals.result.enum", "超出类型范围"), "{e:?}");
    let e = errors(&with(&[(
        "type: bool, writer: plc, offset: DBX4.0",
        "type: bool, writer: plc, offset: DBX4.0, enum: { 0: off }",
    )]));
    assert!(has(&e, "signals.busy.enum", "整数"), "{e:?}");
    let e = errors(&with(&[(
        "type: bool, writer: plc, offset: DBX4.0",
        "type: bool, writer: plc, offset: DBX4.0, enum: { 0: off }, none: 0",
    )]));
    assert!(
        has(&e, "signals.busy.none", "整数"),
        "非整数写枚举后仍检查 none：{e:?}"
    );
}

#[test]
fn version_must_fit_the_version_signals() {
    let yaml = with(&[
        ("version: 3", "version: 300"),
        ("  beat:", "  version:\n    pattern: version\n    pc: label\n  ver:\n    pattern: version\n    plc: recipeVer\n  beat:"),
        ("  plcBeat:", "  recipeVer: { type: u8, writer: plc, offset: DBB10 }\n  plcBeat:"),
    ]);
    let e = errors(&yaml);
    assert!(has(&e, "channels.version.pc", "整数"), "{e:?}");
    assert!(has(&e, "channels.ver.plc", "版本号 300"), "{e:?}");
}

#[test]
fn state_transitions_use_enum_names() {
    let yaml = with(&[(
        "  beat:",
        "  status:\n    pattern: state\n    signal: result\n    transitions: { none: [ok, broken] }\n  beat:",
    )]);
    assert!(has(&errors(&yaml), "channels.status.transitions", "broken"));
}

#[test]
fn only_one_pc_heartbeat() {
    let yaml = with(&[(
        "  beat:",
        "  beat2:\n    pattern: heartbeat\n    pc: { signal: label, period: 1s }\n  beat:",
    )]);
    let e = errors(&yaml);
    assert!(has(&e, "channels", "PC 侧心跳只能有一个"), "{e:?}");
}

#[test]
fn point_id_template_needs_the_signal_name() {
    let e = errors(&with(&[("layout:", "points: { id: fixed }\nlayout:")]));
    assert!(has(&e, "points.id", "{signal}"), "{e:?}");
}

#[test]
fn generated_config_goes_through_plc_config_validate() {
    let e = errors(&with(&[("port: 102 }", "port: 102, pollIntervalMs: 5 }")]));
    assert!(has(&e, "points", "轮询周期"), "{e:?}");
}

#[test]
fn parse_errors_name_the_problem() {
    let e = Contract::from_yaml(&with(&[(
        "initiator: plc",
        "initiator: plc\n    retries: 3",
    )]))
    .unwrap_err();
    assert!(e.contains("retries"), "{e}");
    let e = Contract::from_yaml(&with(&[(
        "  busy:",
        "  recipe: { type: u8, writer: plc, offset: DBB30 }\n  busy:",
    )]))
    .unwrap_err();
    assert!(e.contains("duplicate") && e.contains("line 9"), "{e}");
    let e = Contract::from_yaml(&with(&[("timeout: 2s", "timeout: 2days")])).unwrap_err();
    assert!(e.contains("单位"), "{e}");
}

#[test]
fn constraints_are_bound_against_the_signals() {
    let cases = [
        ("result == ok || ackSeq == 0", None),
        ("!busy && label == 'A1'", None),
        ("result == oops", Some("不是信号名")),
        ("result < ok", Some("只能用 == 或 !=")),
        ("label == 3", Some("类型不同")),
        ("recipe", Some("不是布尔值")),
        ("(busy", Some("右括号")),
        ("result == ok ok", Some("多余")),
    ];
    for (text, problem) in cases {
        let yaml = with(&[(
            "channels:",
            &format!("constraints: [\"{text}\"]\nchannels:"),
        )]);
        let e = errors(&yaml);
        match problem {
            None => assert!(e.is_empty(), "{text}: {e:?}"),
            Some(p) => assert!(has(&e, "constraints[0]", p), "{text}: {e:?}"),
        }
    }
}

#[test]
fn a_name_that_is_both_signal_and_enum_is_ambiguous() {
    let yaml = with(&[
        ("1: ok,", "1: ok, 10: busy,"),
        ("2..=9: ng", "2..=9: ng"),
        ("channels:", "constraints: [\"result == busy\"]\nchannels:"),
    ]);
    assert!(has(&errors(&yaml), "constraints[0]", "歧义"));
}

#[test]
fn bound_constraints_evaluate_against_values() {
    let contract = Contract::from_yaml(BASE).unwrap();
    let bound = expr::bind(
        &expr::parse("(result == ng && ackSeq >= 2) || !busy").unwrap(),
        &contract,
    )
    .unwrap();
    let eval = |result: i64, ack: i64, busy: bool| {
        bound
            .eval(&|name| match name {
                "result" => Some(PlcValue::Int(result)),
                "ackSeq" => Some(PlcValue::Int(ack)),
                "busy" => Some(PlcValue::Bool(busy)),
                _ => None,
            })
            .unwrap()
    };
    assert!(eval(5, 2, true), "5 落在 ng 的 2..=9 里");
    assert!(!eval(1, 2, true));
    assert!(!eval(5, 1, true));
    assert!(eval(1, 0, false));
    let missing = bound.eval(&|_| None).unwrap_err();
    assert!(missing.contains("没有值"), "{missing}");
}

#[test]
fn negative_numbers_and_quotes_parse() {
    let contract = Contract::from_yaml(BASE).unwrap();
    let bound = expr::bind(
        &expr::parse("plcBeat > -3 && label != \"x\"").unwrap(),
        &contract,
    )
    .unwrap();
    let ok = bound
        .eval(&|name| match name {
            "plcBeat" => Some(PlcValue::Int(-2)),
            "label" => Some(PlcValue::Text("y".into())),
            _ => None,
        })
        .unwrap();
    assert!(ok);
}
