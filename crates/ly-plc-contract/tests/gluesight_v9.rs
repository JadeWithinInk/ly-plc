//! `contracts/gluesight-v9.yaml` 生成的点位配置必须与 ly-gluesight `inspection.rs` 的
//! `s7_phase1_config(4, 2)` 完全一致。下面的期望值照该函数逐项抄写，那边改了这里要同步。

use std::path::Path;

use ly_plc::{
    Access, ConnectionConfig, DataType, EdgeMode, HeartbeatConfig, PlcConfig, PlcPoint,
    ProtocolKind, S7Options,
};
use ly_plc_contract::{Channel, Contract, Severity};

fn load() -> Contract {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/gluesight-v9.yaml");
    Contract::load(&path).unwrap()
}

fn s7_phase1_config(plc_db: u16, pc_db: u16) -> PlcConfig {
    use DataType::{Bool, String as Text, I16, I32};
    let input = Access::Read;
    let output = Access::ReadWrite;
    let definitions = [
        ("plcVersion", "PLC 协议版本", "DBW0", I16, input),
        ("plcHeartbeat", "PLC 心跳", "DBW2", I16, input),
        ("inspecting", "在检", "DBX4.0", Bool, input),
        ("partSeq", "件序号", "DBD8", I32, input),
        ("productCode", "型号", "DBW12", I16, input),
        ("sn", "工件 SN", "DBB16.50", Text, input),
        ("pcVersion", "上位机协议版本", "DBW0", I16, output),
        ("pcHeartbeat", "上位机心跳", "DBW2", I16, output),
        ("pcMode", "上位机模式", "DBW6", I16, output),
        ("resultSeq", "结果件序号", "DBD8", I32, output),
        ("resultCode", "结果码", "DBW12", I16, output),
        ("faultCode", "异常码", "DBW14", I16, output),
        ("snEcho", "结果工件 SN", "DBB16.50", Text, output),
    ];
    let points = definitions
        .into_iter()
        .map(|(tag, name, address, data_type, access)| PlcPoint {
            id: format!("p_{tag}"),
            name: name.into(),
            address: format!(
                "DB{}.{address}",
                if access == input { plc_db } else { pc_db }
            ),
            data_type,
            access,
            edge: EdgeMode::None,
            tags: vec![tag.into()],
            log_changes: !matches!(tag, "plcHeartbeat" | "pcHeartbeat"),
            ..PlcPoint::default()
        })
        .collect();
    PlcConfig {
        connection: ConnectionConfig {
            protocol: ProtocolKind::S7,
            host: "192.168.2.10".into(),
            port: 102,
            poll_interval_ms: 50,
            s7: S7Options {
                rack: 0,
                slot: 1,
                local_tsap: None,
                remote_tsap: None,
                pdu_size: 480,
                ..S7Options::default()
            },
            ..ConnectionConfig::default()
        },
        points,
        heartbeat: HeartbeatConfig {
            point_id: Some("p_pcHeartbeat".into()),
            interval_ms: 500,
        },
        auto_connect: false,
        ..PlcConfig::default()
    }
}

#[test]
fn generates_the_same_point_config_as_gluesight() {
    let generated = load().plc_config().unwrap_or_else(|r| panic!("{r}"));
    let expected = s7_phase1_config(4, 2);
    for (g, e) in generated.points.iter().zip(&expected.points) {
        assert_eq!(g, e);
    }
    assert_eq!(generated, expected);
}

#[test]
fn moving_the_data_blocks_follows_the_layout() {
    let mut contract = load();
    contract.layout.plc.as_mut().unwrap().db = 14;
    contract.layout.pc.as_mut().unwrap().db = 12;
    assert_eq!(contract.plc_config().unwrap(), s7_phase1_config(14, 12));
}

#[test]
fn only_the_pending_response_timeout_is_reported() {
    let report = load().check();
    let found: Vec<_> = report
        .diagnostics
        .iter()
        .map(|d| (d.severity, d.at.as_str()))
        .collect();
    assert_eq!(
        found,
        [(Severity::Warning, "channels.part.timeouts.response")],
        "{report}"
    );
}

#[test]
fn request_channel_keeps_the_protocol_9_variants() {
    let contract = load();
    let Some(Channel::Request(part)) = contract.channels.get("part") else {
        panic!("part 通道应为 request");
    };
    assert_eq!(part.stable_reads, 2);
    assert_eq!(part.active.as_deref(), Some("inspecting"));
    assert_eq!(part.accept_triggers().len(), 2);
    assert_eq!(
        part.timeouts.active_max.map(|m| m.0.as_secs()),
        Some(20 * 60)
    );
    let codes = contract.signals.get("resultCode").unwrap();
    let names = codes.enum_names.as_ref().unwrap();
    assert_eq!(names.name_of(12), Some("ng"));
    assert_eq!(names.name_of(15), None);
}
