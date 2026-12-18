use ly_plc::{PlcValue, TransactionRecord};
use ly_plc_contract::{
    AcceptTrigger, AckClear, Channel, Contract, Decline, Millis, RespondAfter, SeqStep, Side,
};
use serde_json::{json, Map, Value};

use crate::time::iso_time;

fn side(s: Side) -> &'static str {
    match s {
        Side::Plc => "plc",
        Side::Pc => "pc",
    }
}

fn ms(m: &Option<Millis>) -> Value {
    json!(m.as_ref().map(|m| m.0.as_millis() as u64))
}

pub(crate) fn contract(c: &Contract) -> Value {
    let signals: Vec<Value> = c
        .signals
        .iter()
        .map(|(name, s)| {
            let mut v = json!({
                "name": name,
                "type": s.data_type,
                "writer": side(s.writer),
                "address": c.signal_address(name),
                "pointId": c.point_id(name),
            });
            let o = v.as_object_mut().unwrap();
            if let Some(l) = &s.label {
                o.insert("label".into(), json!(l));
            }
            if let Some(e) = &s.enum_names {
                o.insert(
                    "enum".into(),
                    e.0.iter()
                        .map(|(r, n)| (n.clone(), json!(r.to_string())))
                        .collect::<Map<_, _>>()
                        .into(),
                );
            }
            if let Some(r) = &s.range {
                o.insert("range".into(), json!(r.to_string()));
            }
            if let Some(n) = s.none {
                o.insert("none".into(), json!(n));
            }
            if let Some(u) = &s.unit {
                o.insert("unit".into(), json!(u));
            }
            if !s.poll {
                o.insert("poll".into(), json!(false));
            }
            if let Some(d) = &s.description {
                o.insert("description".into(), json!(d));
            }
            v
        })
        .collect();
    let channels: Vec<Value> = c
        .channels
        .iter()
        .map(|(name, ch)| {
            let mut v = match ch {
                Channel::Request(r) => json!({
                    "initiator": side(r.initiator),
                    "seq": r.seq,
                    "seqRule": {
                        "start": r.seq_rule.start,
                        "wrapTo": r.seq_rule.wrap_to,
                        "step": match r.seq_rule.step { SeqStep::Any => "any", SeqStep::Increment => "increment" },
                    },
                    "request": r.request,
                    "active": r.active,
                    "accept": r.accept_triggers().iter().map(|t| match t {
                        AcceptTrigger::SeqChange => "seqChange",
                        AcceptTrigger::ActiveRise => "activeRise",
                    }).collect::<Vec<_>>(),
                    "stableReads": r.stable_reads,
                    "acceptAck": r.accept_ack,
                    "respondAfter": match r.respond_after { RespondAfter::Accept => "accept", RespondAfter::ActiveFall => "activeFall" },
                    "response": r.response,
                    "ack": r.ack,
                    "ackClear": match r.ack_clear { AckClear::None => "none", AckClear::OnCollision => "onCollision" },
                    "onSeqChangeWhileActive": "lost",
                    "verifyWrites": r.verify_writes,
                    "decline": match r.decline { Decline::Allowed => "allowed", Decline::Forbidden => "forbidden" },
                    "timeoutsMs": {
                        "response": ms(&r.timeouts.response),
                        "activeMax": ms(&r.timeouts.active_max),
                        "accept": ms(&r.timeouts.accept),
                    },
                    "description": r.description,
                }),
                Channel::Heartbeat(h) => json!({
                    "plc": h.plc.as_ref().map(|b| json!({ "signal": b.signal, "timeoutMs": b.timeout.0.as_millis() as u64 })),
                    "pc": h.pc.as_ref().map(|b| json!({ "signal": b.signal, "periodMs": b.period.0.as_millis() as u64 })),
                }),
                Channel::Version(v) => json!({ "plc": v.plc, "pc": v.pc, "expected": c.version }),
                Channel::Hold(h) => json!({ "by": side(h.by), "signals": h.signals }),
                Channel::State(s) => json!({
                    "signal": s.signal,
                    "transitions": s.transitions.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<Map<_, _>>(),
                }),
            };
            let o = v.as_object_mut().unwrap();
            o.retain(|_, v| !v.is_null());
            o.insert("name".into(), json!(name));
            o.insert("pattern".into(), json!(ch.pattern()));
            v
        })
        .collect();
    json!({
        "interface": c.interface,
        "version": c.version,
        "description": c.description,
        "pollIntervalMs": c.connection.poll_interval_ms,
        "signals": signals,
        "channels": channels,
        "constraints": c.constraints,
    })
}

pub(crate) fn enum_name(c: &Contract, signal: &str, v: &PlcValue) -> Option<String> {
    let PlcValue::Int(i) = v else { return None };
    c.signals
        .get(signal)?
        .enum_names
        .as_ref()?
        .name_of(*i)
        .map(str::to_string)
}

pub(crate) fn enum_name_text(c: &Contract, signal: &str, text: &str) -> Option<String> {
    enum_name(c, signal, &PlcValue::Int(text.trim().parse().ok()?))
}

/// 交互记录加上交互 ID、耗时、可读时间，以及请求和应答里枚举值的名字。
pub(crate) fn transaction(t: &TransactionRecord, c: Option<&Contract>) -> Value {
    let mut v = serde_json::to_value(t).unwrap_or_default();
    let o = v.as_object_mut().unwrap();
    o.insert("key".into(), json!(t.key()));
    o.insert("startTime".into(), json!(iso_time(t.start_ts)));
    if let Some(end) = t.end_ts {
        o.insert("durationMs".into(), json!(end - t.start_ts));
    }
    if let Some(c) = c {
        let names: Map<String, Value> = t
            .request
            .iter()
            .chain(t.response.iter())
            .filter_map(|(k, v)| {
                let name = enum_name(c, k, &PlcValue::Int(v.as_i64()?))?;
                Some((k.clone(), json!(name)))
            })
            .collect();
        if !names.is_empty() {
            o.insert("names".into(), Value::Object(names));
        }
    }
    v
}
