//! 旁观者：用协议 9 的约定逐轮喂入合成的读数，检查交互记录、日志与状态。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ly_plc::{
    Access, EventSink, LogQuery, Logbook, Observation, PlcEngine, PlcValue, PointValue, PollFrame,
    ProtocolKind, TransactionQuery, TransactionRecord,
};
use ly_plc_contract::monitor::{outcome, ChannelStatus, Output};
use ly_plc_contract::{Contract, ContractWatch, Monitor};
use serde_json::json;

const V9: &str = include_str!("../../../contracts/gluesight-v9.yaml");

struct Rig {
    contract: Contract,
    monitor: Monitor,
    values: HashMap<String, PlcValue>,
    session: u64,
    ts: i64,
    polls: u64,
    out: Vec<Output>,
}

impl Rig {
    fn new(yaml: &str) -> Self {
        let contract = Contract::from_yaml(yaml).unwrap();
        let monitor = Monitor::new(&contract).unwrap();
        let mut values = HashMap::new();
        for (name, v) in [
            ("plcVersion", 9),
            ("plcHeartbeat", 0),
            ("partSeq", 0),
            ("productCode", 0),
            ("pcVersion", 9),
            ("pcHeartbeat", 0),
            ("pcMode", 0),
            ("resultSeq", 0),
            ("resultCode", 0),
            ("faultCode", 0),
        ] {
            values.insert(name.to_string(), PlcValue::Int(v));
        }
        values.insert("inspecting".into(), PlcValue::Bool(false));
        values.insert("sn".into(), PlcValue::Text(String::new()));
        values.insert("snEcho".into(), PlcValue::Text(String::new()));
        let mut rig = Self {
            contract,
            monitor,
            values,
            session: 1,
            ts: 1_000_000,
            polls: 0,
            out: Vec::new(),
        };
        rig.poll();
        rig
    }

    fn v9() -> Self {
        Self::new(V9)
    }

    fn set(&mut self, signal: &str, value: serde_json::Value) -> &mut Self {
        let v = match value {
            serde_json::Value::Bool(b) => PlcValue::Bool(b),
            serde_json::Value::String(s) => PlcValue::Text(s),
            other => PlcValue::Int(other.as_i64().unwrap()),
        };
        self.values.insert(signal.into(), v);
        self
    }

    /// 一轮轮询，间隔 50ms；顺带让双方心跳变化。
    fn poll(&mut self) -> &mut Self {
        self.ts += 50;
        self.polls += 1;
        let beat = PlcValue::Int((self.polls % 100) as i64);
        self.values.insert("plcHeartbeat".into(), beat.clone());
        self.values.insert("pcHeartbeat".into(), beat);
        let values = self
            .values
            .iter()
            .map(|(name, v)| {
                (
                    self.contract.point_id(name),
                    PointValue {
                        value: Some(v.clone()),
                        error: None,
                        ts: self.ts,
                    },
                )
            })
            .collect();
        let frame = PollFrame {
            session: self.session,
            poll_count: self.polls,
            ts: self.ts,
            values,
        };
        self.out
            .extend(self.monitor.observe(&Observation::Poll(frame)));
        self
    }

    fn polls(&mut self, n: usize) -> &mut Self {
        for _ in 0..n {
            self.poll();
        }
        self
    }

    fn link_down(&mut self) -> &mut Self {
        self.ts += 10;
        self.out
            .extend(self.monitor.observe(&Observation::LinkDown {
                session: self.session,
                ts: self.ts,
            }));
        self.session += 1;
        self
    }

    fn transactions(&self) -> Vec<&TransactionRecord> {
        self.out
            .iter()
            .filter_map(|o| match o {
                Output::Transaction(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    fn only_transaction(&self) -> &TransactionRecord {
        let all = self.transactions();
        assert_eq!(all.len(), 1, "{all:#?}");
        all[0]
    }

    fn logs(&self) -> Vec<String> {
        self.out
            .iter()
            .filter_map(|o| match o {
                Output::Log(e) => Some(e.message.clone()),
                _ => None,
            })
            .collect()
    }

    /// PLC 发布一件：写请求字段与序号，下一轮置在检。
    fn publish(&mut self, seq: i64, sn: &str) -> &mut Self {
        self.set("productCode", json!(3))
            .set("sn", json!(sn))
            .set("partSeq", json!(seq))
            .poll()
            .poll()
            .set("inspecting", json!(true))
            .poll()
    }

    /// PC 应答：先写结果字段，下一轮回显序号。
    fn respond(&mut self, seq: i64, code: i64, sn: &str) -> &mut Self {
        self.set("resultCode", json!(code))
            .set("faultCode", json!(0))
            .set("snEcho", json!(sn))
            .poll()
            .set("resultSeq", json!(seq))
            .poll()
    }

    fn phases(t: &TransactionRecord) -> Vec<&str> {
        t.phases.iter().map(|p| p.name.as_str()).collect()
    }
}

#[test]
fn a_normal_part_is_recorded_with_every_phase() {
    let mut rig = Rig::v9();
    let published = rig.ts + 50;
    rig.publish(1, "SN0001")
        .polls(3)
        .set("inspecting", json!(false))
        .poll()
        .respond(1, 1, "SN0001");
    let t = rig.only_transaction();
    assert_eq!(t.outcome, outcome::COMPLETED, "{t:#?}");
    assert_eq!(t.key(), "part#1");
    assert_eq!(t.start_ts, published);
    assert_eq!(
        Rig::phases(t),
        ["published", "accepted", "activeRise", "activeFall", "acked"]
    );
    assert_eq!(t.phase("accepted"), Some(published + 50), "stableReads: 2");
    assert_eq!(t.request["sn"], "SN0001");
    assert_eq!(t.request["productCode"], 3);
    assert_eq!(t.response["resultCode"], 1);
    assert_eq!(t.response["snEcho"], "SN0001");
    assert!(rig.logs().is_empty(), "{:?}", rig.logs());

    let status = rig.monitor.status();
    assert!(status.ready, "{:?}", status.reasons);
    let part = status
        .channels
        .iter()
        .find_map(|c| match c {
            ChannelStatus::Request {
                name,
                in_flight,
                counts,
                ..
            } if name == "part" => Some((in_flight.is_none(), counts["completed"])),
            _ => None,
        })
        .unwrap();
    assert_eq!(part, (true, 1));
}

#[test]
fn seq_change_while_inspecting_loses_the_part() {
    let mut rig = Rig::v9();
    rig.publish(1, "A").poll().set("partSeq", json!(2)).polls(2);
    let t = rig.only_transaction();
    assert_eq!((t.outcome.as_str(), t.seq), (outcome::LOST, Some(1)));
    assert!(t.message.contains("丢失"), "{}", t.message);
    assert_eq!(
        t.end_ts,
        Some(rig.ts - 50),
        "ends when the new seq first showed up"
    );

    rig.set("inspecting", json!(false))
        .poll()
        .respond(2, 1, "A");
    let last = rig.transactions()[1];
    assert_eq!(
        (last.outcome.as_str(), last.seq),
        (outcome::COMPLETED, Some(2))
    );
}

#[test]
fn next_part_without_an_answer_skips_the_previous_one() {
    let mut rig = Rig::v9();
    rig.publish(1, "A")
        .set("inspecting", json!(false))
        .polls(2)
        .publish(2, "B");
    let t = rig.only_transaction();
    assert_eq!((t.outcome.as_str(), t.seq), (outcome::SKIPPED, Some(1)));
    assert!(t.message.contains("resultSeq 停在 0"), "{}", t.message);
}

#[test]
fn seq_reset_to_none_interrupts_the_part() {
    let mut rig = Rig::v9();
    rig.publish(1, "A")
        .set("inspecting", json!(false))
        .set("partSeq", json!(0))
        .polls(2);
    let t = rig.only_transaction();
    assert_eq!(t.outcome, outcome::INTERRUPTED);
    assert!(t.message.contains("partSeq 复位为 0"), "{}", t.message);
    rig.publish(1, "B")
        .set("inspecting", json!(false))
        .poll()
        .respond(1, 1, "B");
    assert_eq!(rig.transactions()[1].outcome, outcome::COMPLETED);
}

#[test]
fn single_poll_glitch_of_the_seq_is_not_a_request() {
    let mut rig = Rig::v9();
    rig.set("partSeq", json!(5))
        .poll()
        .set("partSeq", json!(0))
        .polls(3);
    assert!(rig.transactions().is_empty());
    assert!(rig.monitor.status().channels.iter().all(|c| !matches!(
        c,
        ChannelStatus::Request {
            in_flight: Some(_),
            ..
        }
    )));
}

#[test]
fn collision_needs_the_ack_cleared_before_it_counts() {
    let mut rig = Rig::v9();
    rig.set("resultSeq", json!(1)).poll();
    rig.publish(1, "A").set("inspecting", json!(false)).polls(2);
    assert!(
        rig.transactions().is_empty(),
        "ack equal to the new seq is stale"
    );
    rig.set("resultSeq", json!(0)).poll().respond(1, 1, "A");
    let t = rig.only_transaction();
    assert_eq!(t.outcome, outcome::COMPLETED, "{t:#?}");
    assert!(Rig::phases(t).contains(&"ackCleared"));
}

#[test]
fn answering_before_inspecting_falls_is_a_violation() {
    let mut rig = Rig::v9();
    rig.publish(1, "A").respond(1, 1, "A");
    let t = rig.only_transaction();
    assert_eq!(t.outcome, outcome::VIOLATION);
    assert!(t.message.contains("回落之前应答"), "{}", t.message);
}

#[test]
fn request_fields_changing_after_publish_are_flagged() {
    let mut rig = Rig::v9();
    rig.publish(1, "A")
        .set("sn", json!("B"))
        .poll()
        .set("inspecting", json!(false))
        .poll()
        .respond(1, 1, "B");
    let t = rig.only_transaction();
    assert_eq!(t.outcome, outcome::VIOLATION);
    assert!(t.message.contains("请求字段 sn"), "{}", t.message);
    assert_eq!(t.request["sn"], "A", "request is what was published");
}

#[test]
fn constraint_broken_at_the_answer_fails_the_part_and_is_logged() {
    let mut rig = Rig::v9();
    rig.publish(1, "A")
        .set("inspecting", json!(false))
        .poll()
        .set("resultCode", json!(1))
        .set("faultCode", json!(5))
        .poll()
        .set("resultSeq", json!(1))
        .poll();
    let t = rig.only_transaction();
    assert_eq!(t.outcome, outcome::VIOLATION);
    assert!(t.message.contains("resultCode == error || faultCode == 0"));
    assert!(rig
        .logs()
        .iter()
        .any(|m| m == "违反约束 resultCode == error || faultCode == 0"));
    assert_eq!(rig.monitor.status().violated_constraints.len(), 1);

    rig.set("resultCode", json!(90)).poll();
    assert!(rig.logs().iter().any(|m| m.contains("恢复成立")));
    assert!(rig.monitor.status().violated_constraints.is_empty());
}

#[test]
fn constraint_false_for_a_single_poll_between_writes_is_not_logged() {
    let mut rig = Rig::v9();
    rig.set("resultCode", json!(90))
        .set("faultCode", json!(5))
        .poll()
        .set("resultCode", json!(1))
        .poll()
        .set("faultCode", json!(0))
        .poll();
    assert!(rig.logs().is_empty(), "{:?}", rig.logs());
}

#[test]
fn link_loss_interrupts_the_part_and_a_pending_one_is_picked_up_after_reconnect() {
    let mut rig = Rig::v9();
    rig.publish(1, "A").link_down();
    let t = rig.only_transaction();
    assert_eq!(t.outcome, outcome::INTERRUPTED);
    assert!(!rig.monitor.status().ready);

    rig.set("inspecting", json!(false))
        .poll()
        .poll()
        .respond(1, 1, "A");
    let t = rig.transactions()[1];
    assert_eq!((t.outcome.as_str(), t.session), (outcome::COMPLETED, 2));
    assert!(t.message.contains("旁观开始时已在进行"), "{}", t.message);
}

#[test]
fn response_timeout_explains_where_it_stopped_and_flags_a_late_answer() {
    let yaml = V9.replace("response: ~ #", "response: 1s #");
    let mut rig = Rig::new(&yaml);
    rig.set("resultSeq", json!(7)).poll();
    rig.publish(8, "A")
        .set("inspecting", json!(false))
        .poll()
        .polls(20);
    let t = rig.only_transaction();
    assert_eq!(t.outcome, outcome::TIMEOUT);
    assert!(
        t.message.starts_with(
            "part#8：等待 resultSeq==8 超时（1.0s），resultSeq 停在 7；inspecting 回落后"
        ),
        "{}",
        t.message
    );
    rig.respond(8, 1, "A");
    assert!(rig
        .logs()
        .iter()
        .any(|m| m.contains("part#8：超时之后才应答")));
    assert_eq!(rig.transactions().len(), 1);
}

#[test]
fn increment_rule_flags_a_jump() {
    let yaml = V9.replace("step: any", "step: increment");
    let mut rig = Rig::new(&yaml);
    rig.publish(1, "A")
        .set("inspecting", json!(false))
        .poll()
        .respond(1, 1, "A")
        .publish(3, "B")
        .set("inspecting", json!(false))
        .poll()
        .respond(3, 1, "B");
    let t = rig.transactions();
    assert_eq!(t[0].outcome, outcome::COMPLETED);
    assert_eq!(t[1].outcome, outcome::VIOLATION);
    assert!(t[1].message.contains("序号应为 2"), "{}", t[1].message);
}

#[test]
fn stopped_heartbeat_and_wrong_version_make_the_contract_not_ready() {
    let mut rig = Rig::v9();
    rig.set("pcVersion", json!(8)).poll();
    assert!(rig
        .logs()
        .contains(&"上位机协议版本 pcVersion = 8，约定为 9".to_string()));
    let status = rig.monitor.status();
    assert!(!status.ready);
    assert_eq!(status.reasons, ["版本 pcVersion = 8，约定为 9"]);

    rig.set("pcVersion", json!(9)).poll();
    assert!(rig.monitor.status().ready);

    // 心跳停在一个值上 3s 以上。
    let frozen = rig.polls;
    for _ in 0..70 {
        rig.polls = frozen;
        rig.poll();
    }
    let logs = rig.logs();
    assert!(
        logs.iter()
            .any(|m| m.starts_with("PLC 心跳 plcHeartbeat 已 3.0s 没有变化")),
        "{logs:?}"
    );
    assert!(rig
        .monitor
        .status()
        .reasons
        .iter()
        .any(|r| r.contains("plcHeartbeat")));
    rig.poll();
    assert!(rig
        .logs()
        .iter()
        .any(|m| m == "PLC 心跳 plcHeartbeat 恢复变化"));
}

#[test]
fn status_serializes_for_tools() {
    let mut rig = Rig::v9();
    rig.publish(1, "A");
    let status = serde_json::to_value(rig.monitor.status()).unwrap();
    let part = status["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "part")
        .unwrap();
    assert_eq!(part["pattern"], "request");
    assert_eq!(part["inFlight"]["seq"], 1);
    assert_eq!(part["inFlight"]["outcome"], "inFlight");
    let mode = status["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "mode")
        .unwrap();
    assert_eq!(mode["values"]["pcMode"], 0);
}

// ---- 挂在引擎上 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_on_an_engine_writes_transactions_to_the_logbook() {
    let yaml = r#"
interface: demo
version: 1
connection: { protocol: simulator, pollIntervalMs: 20 }
signals:
  seq: { type: u16, writer: plc, address: HR0, none: 0 }
  code: { type: u16, writer: plc, address: HR1 }
  ack: { type: u16, writer: pc, address: HR10, none: 0 }
  result: { type: u16, writer: pc, address: HR11 }
channels:
  job:
    pattern: request
    initiator: plc
    seq: seq
    request: [code]
    response: [result]
    ack: ack
    timeouts: { response: 5s }
"#;
    let contract = Contract::from_yaml(yaml).unwrap();
    let mut config = contract.plc_config().unwrap();
    assert_eq!(config.connection.protocol, ProtocolKind::Simulator);
    for p in &mut config.points {
        p.access = Access::ReadWrite;
    }
    let db = std::env::temp_dir().join(format!("ly-plc-contract-watch-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&db);
    let sink: EventSink = Arc::new(|_| {});
    let logbook = Arc::new(Logbook::open(&db, sink.clone(), 0).unwrap());
    let engine = PlcEngine::new(config, logbook.clone(), sink);
    let watch = ContractWatch::attach(&engine, &contract).unwrap();
    watch.set_correlation(Some(Arc::new(|t: &TransactionRecord| {
        Some(format!("cycle-{}", t.seq.unwrap_or(0)))
    })));
    engine.connect().await;
    engine.poll_now().await.ok();
    wait("first poll", || engine.status().poll_count >= 2).await;

    engine.write_point("code", &json!(4)).await.unwrap();
    engine.write_point("seq", &json!(1)).await.unwrap();
    engine.poll_now().await.unwrap();
    engine.write_point("result", &json!(7)).await.unwrap();
    engine.write_point("ack", &json!(1)).await.unwrap();
    engine.poll_now().await.unwrap();

    wait("transaction", || {
        logbook
            .query_transactions(&TransactionQuery::default())
            .unwrap()
            .total
            == 1
    })
    .await;
    let t = &logbook
        .query_transactions(&TransactionQuery::default())
        .unwrap()
        .items[0];
    assert_eq!(
        (t.key().as_str(), t.outcome.as_str(), t.context.as_deref()),
        ("job#1", outcome::COMPLETED, Some("cycle-1"))
    );
    assert_eq!(t.request["code"], 4);
    assert_eq!(t.response["result"], 7);
    assert!(watch.status().connected);

    engine.disconnect().await;
    assert!(!watch.status().connected);
    watch.detach(&engine);
    let contract_logs = logbook
        .query(&LogQuery {
            categories: vec!["contract".into()],
            ..LogQuery::default()
        })
        .unwrap();
    assert_eq!(contract_logs.total, 0);
    drop(engine);
    let _ = std::fs::remove_file(&db);
}

async fn wait(what: &str, mut cond: impl FnMut() -> bool) {
    let started = Instant::now();
    while !cond() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
