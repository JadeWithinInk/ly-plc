//! 工具层对着模拟器引擎：一个请求通道完成一次交互后，各只读工具的输出。

use std::sync::Arc;
use std::time::{Duration, Instant};

use ly_plc::{
    Access, Actor, Category, EventSink, Level, LogEntry, LogQuery, Logbook, PlcEngine,
    TransactionQuery,
};
use ly_plc_contract::{Contract, ContractWatch};
use ly_plc_tools::{Effect, PlcHost, PlcTools, Target, ToolError};
use serde_json::{json, Value};

const DEMO: &str = r#"
interface: demo
version: 1
connection: { protocol: simulator, pollIntervalMs: 20 }
signals:
  seq: { type: u16, writer: plc, address: HR0, none: 0 }
  code: { type: u16, writer: plc, address: HR1, label: 型号 }
  ack: { type: u16, writer: pc, address: HR10, none: 0 }
  result: { type: u16, writer: pc, address: HR11, enum: { 0: none, 1: ok, 2: ng } }
  spare: { type: u16, writer: pc, address: HR20, poll: false }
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

struct Host {
    engine: Arc<PlcEngine>,
    contract: Option<Arc<Contract>>,
    watch: Option<Arc<ContractWatch>>,
}

impl PlcHost for Host {
    fn engine(&self) -> Arc<PlcEngine> {
        self.engine.clone()
    }
    fn contract(&self) -> Option<Arc<Contract>> {
        self.contract.clone()
    }
    fn watch(&self) -> Option<Arc<ContractWatch>> {
        self.watch.clone()
    }
    fn target(&self) -> Target {
        Target::Sim
    }
}

struct Rig {
    tools: PlcTools<Host>,
    db: std::path::PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.db);
    }
}

async fn rig(with_contract: bool, name: &str) -> Rig {
    let contract = Contract::from_yaml(DEMO).unwrap();
    let mut config = contract.plc_config().unwrap();
    for p in &mut config.points {
        p.access = Access::ReadWrite;
    }
    let db = std::env::temp_dir().join(format!("ly-plc-tools-{name}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&db);
    let sink: EventSink = Arc::new(|_| {});
    let logbook = Arc::new(Logbook::open(&db, sink.clone(), 0).unwrap());
    let engine = Arc::new(PlcEngine::new(config, logbook, sink));
    let watch = with_contract.then(|| Arc::new(ContractWatch::attach(&engine, &contract).unwrap()));
    engine.connect().await;
    wait(|| engine.status().poll_count >= 2).await;
    Rig {
        tools: PlcTools::new(Host {
            engine,
            contract: with_contract.then(|| Arc::new(contract)),
            watch,
        }),
        db,
    }
}

async fn wait(mut cond: impl FnMut() -> bool) {
    let started = Instant::now();
    while !cond() {
        assert!(started.elapsed() < Duration::from_secs(5), "timed out");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

impl Rig {
    fn engine(&self) -> Arc<PlcEngine> {
        self.tools.host().engine()
    }

    async fn call(&self, name: &str, args: Value) -> Value {
        let out = self
            .tools
            .call(name, args, &Actor::Agent("test".into()))
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.text());
        out.content
    }

    /// PLC 发布 job#1（code=4），PC 应答 result=ok。
    async fn job(&self) {
        let e = self.engine();
        e.write_point("code", &json!(4)).await.unwrap();
        e.write_point("seq", &json!(1)).await.unwrap();
        e.poll_now().await.unwrap();
        e.write_point("result", &json!(1)).await.unwrap();
        e.poll_now().await.unwrap();
        e.write_point("ack", &json!(1)).await.unwrap();
        e.poll_now().await.unwrap();
        let logbook = e.logbook().clone();
        wait(|| {
            logbook
                .query_transactions(&TransactionQuery::default())
                .unwrap()
                .total
                == 1
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn specs_are_read_only_with_object_schemas_and_strict_args() {
    let rig = rig(true, "specs").await;
    let specs = rig.tools.specs();
    let names: Vec<&str> = specs.iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        [
            "plc_status",
            "plc_contract",
            "plc_read",
            "plc_trace",
            "plc_transactions",
            "plc_logs"
        ]
    );
    for s in &specs {
        assert_eq!(s.effect, Effect::ReadOnly);
        assert_eq!(s.input_schema["type"], "object", "{}", s.name);
        assert_eq!(s.annotations(), json!({ "readOnlyHint": true }));
    }
    let read = &specs[2].input_schema;
    assert_eq!(read["additionalProperties"], false);
    assert!(read["properties"]["signals"].is_object());

    let actor = Actor::Agent("test".into());
    assert!(matches!(
        rig.tools
            .call("plc_read", json!({ "signal": "seq" }), &actor)
            .await,
        Err(ToolError::InvalidArgs(_))
    ));
    assert!(matches!(
        rig.tools.call("plc_read", json!({ "signals": ["nope"] }), &actor).await,
        Err(ToolError::InvalidArgs(m)) if m.contains("nope")
    ));
    assert_eq!(
        rig.tools.call("plc_write", json!({}), &actor).await,
        Err(ToolError::UnknownTool("plc_write".into()))
    );
    assert!(rig.tools.handles("plc_trace") && !rig.tools.handles("teach_run"));
    assert!(rig
        .tools
        .call("plc_status", Value::Null, &actor)
        .await
        .is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_contract_and_read() {
    let rig = rig(true, "read").await;
    rig.job().await;

    let status = rig.call("plc_status", json!({})).await;
    assert_eq!(status["target"], "sim");
    assert_eq!(status["link"]["state"], "connected");
    assert_eq!(status["contract"]["interface"], "demo");
    assert_eq!(status["monitor"]["ready"], true);
    let job = &status["monitor"]["channels"][0];
    assert_eq!(job["name"], "job");
    assert_eq!(job["last"]["outcome"], "completed");
    assert_eq!(job["counts"]["completed"], 1);

    let contract = rig.call("plc_contract", json!({})).await;
    let result = contract["signals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "result")
        .unwrap();
    assert_eq!(result["address"], "HR11");
    assert_eq!(result["writer"], "pc");
    assert_eq!(result["enum"]["ok"], "1");
    assert_eq!(contract["channels"][0]["pattern"], "request");
    assert_eq!(contract["channels"][0]["timeoutsMs"]["response"], 5000);
    assert!(contract["channels"][0].get("active").is_none());

    let read = rig
        .call("plc_read", json!({ "signals": ["result", "seq", "spare"] }))
        .await;
    let items = read["items"].as_array().unwrap();
    assert_eq!(items[0]["value"], 1);
    assert_eq!(items[0]["name"], "ok");
    assert_eq!(items[1]["value"], 1);
    assert_eq!(items[2]["value"], Value::Null);
    assert!(items[2]["note"].as_str().unwrap().contains("now"));

    rig.engine().write_point("spare", &json!(42)).await.unwrap();
    let now = rig
        .call("plc_read", json!({ "signals": ["spare"], "now": true }))
        .await;
    assert_eq!(now["items"][0]["value"], 42);
    let all = rig.call("plc_read", json!({})).await;
    assert_eq!(all["items"].as_array().unwrap().len(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transactions_trace_and_logs() {
    let rig = rig(true, "trace").await;
    rig.job().await;

    let page = rig
        .call("plc_transactions", json!({ "channel": "job" }))
        .await;
    assert_eq!(page["total"], 1);
    let t = &page["items"][0];
    assert_eq!(t["key"], "job#1");
    assert_eq!(t["outcome"], "completed");
    assert_eq!(t["names"]["result"], "ok");
    assert!(t["durationMs"].as_i64().unwrap() >= 0);
    let none = rig
        .call("plc_transactions", json!({ "outcomes": ["timeout"] }))
        .await;
    assert_eq!(none["total"], 0);

    let trace = rig
        .call("plc_trace", json!({ "transaction": "job#1" }))
        .await;
    assert_eq!(trace["transaction"]["key"], "job#1");
    let texts: Vec<&str> = trace["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    let pos = |needle: &str| {
        texts
            .iter()
            .position(|t| t.contains(needle))
            .unwrap_or_else(|| panic!("{needle} not in {texts:#?}"))
    };
    assert!(pos("seq 0 → 1") < pos("result 0(none) → 1(ok)"));
    assert!(pos("result 0(none) → 1(ok)") < pos("ack 0 → 1"));
    assert!(pos("ack 0 → 1") <= pos("job#1 acked"));
    assert_eq!(
        trace["events"][pos("ack 0 → 1")]["ts"],
        trace["events"][pos("job#1 acked")]["ts"]
    );
    assert!(pos("ack 写入 1") < pos("ack 0 → 1"));
    assert!(texts.iter().all(|t| !t.starts_with("spare")), "{texts:#?}");
    let latest = rig.call("plc_trace", json!({ "transaction": "job" })).await;
    assert_eq!(latest["transaction"]["seq"], 1);

    let actor = Actor::Agent("test".into());
    let missing = rig
        .tools
        .call("plc_trace", json!({ "transaction": "job#9" }), &actor)
        .await
        .unwrap();
    assert!(missing.is_error);
    assert_eq!(missing.content["kind"], "notFound");

    let window = rig.call("plc_trace", json!({ "signals": ["code"] })).await;
    let texts: Vec<&str> = window["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert!(
        texts.iter().any(|t| t.starts_with("code 0 → 4")),
        "{texts:#?}"
    );
    assert!(texts.iter().all(|t| !t.starts_with("seq ")), "{texts:#?}");

    let logs = rig
        .call(
            "plc_logs",
            json!({ "signal": "ack", "categories": ["write"] }),
        )
        .await;
    assert_eq!(logs["total"], 1);
    assert_eq!(logs["items"][0]["signal"], "ack");
    assert!(logs["items"][0]["time"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_contract_tools_fall_back_to_point_ids() {
    let rig = rig(false, "bare").await;
    let actor = Actor::Agent("test".into());
    let out = rig
        .tools
        .call("plc_contract", json!({}), &actor)
        .await
        .unwrap();
    assert!(out.is_error);
    assert_eq!(out.content["kind"], "noContract");
    let status = rig.call("plc_status", json!({})).await;
    assert_eq!(status["monitor"], Value::Null);
    let read = rig.call("plc_read", json!({ "signals": ["code"] })).await;
    assert_eq!(read["items"][0]["pointId"], "code");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trace_prefers_the_latest_occurrence_and_keeps_relevant_events_under_noise() {
    let rig = rig(true, "trace-latest").await;
    rig.job().await;
    let e = rig.engine();
    e.write_point("seq", &json!(2)).await.unwrap();
    e.poll_now().await.unwrap();

    let latest = rig.call("plc_trace", json!({ "transaction": "job" })).await;
    assert_eq!(
        latest["transaction"]["seq"], 2,
        "in-flight job#2 is newer than stored job#1"
    );
    assert_eq!(latest["transaction"]["outcome"], "inFlight");

    let actor = Actor::Agent("test".into());
    let none = rig
        .tools
        .call(
            "plc_trace",
            json!({ "transaction": "job#2", "end": 0 }),
            &actor,
        )
        .await
        .unwrap();
    assert_eq!(
        none.content["kind"], "notFound",
        "time filter applies to in-flight too"
    );

    // 窗口内大量无关点位的日志，不能把交互相关的事件挤掉。
    let t = e
        .logbook()
        .query_transactions(&TransactionQuery::default())
        .unwrap()
        .items
        .pop()
        .unwrap();
    for i in 0..1100 {
        let mut entry = LogEntry::new(Level::Info, Category::Value, format!("noise {i}"))
            .point("spare", "spare");
        // 比交互里的事件都新：只按时间取最新 1000 条会把它们全挤掉。
        entry.ts = t.end_ts.unwrap() + 500;
        e.logbook().log(entry);
    }
    let logbook = e.logbook().clone();
    wait(|| {
        logbook
            .query(&LogQuery {
                point_id: Some("spare".into()),
                ..LogQuery::default()
            })
            .unwrap()
            .total
            >= 1100
    })
    .await;
    let trace = rig
        .call("plc_trace", json!({ "transaction": "job#1" }))
        .await;
    let texts: Vec<&str> = trace["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert!(
        texts.iter().any(|t| t.starts_with("ack 0 → 1")),
        "{texts:#?}"
    );
    assert!(texts.iter().all(|t| !t.contains("noise")));

    let window = rig
        .call(
            "plc_trace",
            json!({ "start": t.start_ts - 10, "end": t.start_ts + 5000, "signals": ["code"] }),
        )
        .await;
    let texts: Vec<&str> = window["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert!(
        texts.contains(&"job#1 acked"),
        "window trace carries phases: {texts:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_ids_and_windows_are_argument_errors() {
    let rig = rig(true, "args").await;
    let actor = Actor::Agent("test".into());
    for args in [
        json!({ "transaction": "#1" }),
        json!({ "transaction": "job#x" }),
        json!({ "transaction": "nope#1" }),
        json!({ "start": 10, "end": 5 }),
    ] {
        assert!(
            matches!(
                rig.tools.call("plc_trace", args.clone(), &actor).await,
                Err(ToolError::InvalidArgs(_))
            ),
            "{args}"
        );
    }
    assert!(matches!(
        rig.tools
            .call("plc_transactions", json!({ "start": 10, "end": 5 }), &actor)
            .await,
        Err(ToolError::InvalidArgs(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reading_everything_offline_is_an_error_with_the_link_kind() {
    let rig = rig(true, "offline").await;
    rig.engine().disconnect().await;
    let out = rig
        .tools
        .call(
            "plc_read",
            json!({ "signals": ["seq", "code"], "now": true }),
            &Actor::Agent("test".into()),
        )
        .await
        .unwrap();
    assert!(out.is_error, "{}", out.text());
    assert_eq!(out.content["kind"], "offline");
    assert_eq!(out.content["items"].as_array().unwrap().len(), 2);
}
