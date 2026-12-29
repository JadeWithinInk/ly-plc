mod support;

use std::path::Path;

use ly_plc::{DataType, PlcConfig, PlcError, PlcValue, ProtocolKind};
use serde_json::json;
use support::{point, python::PythonServer, rig};

fn fixture(name: &str, protocol: ProtocolKind, port: u16) -> PlcConfig {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/configs")
        .join(name);
    let mut config =
        PlcConfig::load(&path).unwrap_or_else(|| panic!("无法加载 {}", path.display()));
    assert_eq!(config.connection.protocol, protocol);
    assert_eq!(config.connection.host, "127.0.0.1");
    config.connection.port = port;
    config
}

#[tokio::test]
#[ignore = "需要安装 pymodbus 的 Python"]
async fn modbus_registers_and_bit_writes() {
    let server = PythonServer::start("modbus_server.py");
    let mut config = fixture("modbus.json", ProtocolKind::ModbusTcp, server.port);
    config.points.extend([
        point("lo", "HR30", DataType::U16),
        point("hi", "HR31", DataType::U16),
        point("word", "HR40", DataType::U16),
    ]);
    let rig = rig(config);
    rig.start().await;
    let e = &rig.engine;
    assert_eq!(e.values()["hr20"].value, Some(PlcValue::Float(12.5)));
    assert_eq!(e.read_now("ir5").await, Ok(PlcValue::Int(42)));
    assert!(matches!(
        e.write_point("ir5", &json!(1)).await,
        Err(PlcError::Invalid(_))
    ));
    e.write_point("cdab", &json!(0x1234_5678)).await.unwrap();
    assert_eq!(e.read_now("lo").await, Ok(PlcValue::Int(0x5678)));
    assert_eq!(e.read_now("hi").await, Ok(PlcValue::Int(0x1234)));
    e.write_point("word", &json!(1)).await.unwrap();
    e.write_point("bit", &json!(true)).await.unwrap();
    assert_eq!(e.read_now("word").await, Ok(PlcValue::Int(9)));
    e.disconnect().await;
}

#[tokio::test]
#[ignore = "需要 Python"]
async fn mc_words_and_bit_devices() {
    let server = PythonServer::start("mc_server.py");
    let mut config = fixture("mc.json", ProtocolKind::Mc, server.port);
    config.points.push(point("word", "D120", DataType::U16));
    let rig = rig(config);
    rig.start().await;
    let e = &rig.engine;
    assert_eq!(e.values()["d100"].value, Some(PlcValue::Float(12.5)));
    assert_eq!(e.read_now("x1f").await, Ok(PlcValue::Bool(true)));
    e.write_point("d102", &json!(-100_000)).await.unwrap();
    assert_eq!(e.read_now("d102").await, Ok(PlcValue::Int(-100_000)));
    e.write_point("d120a", &json!(true)).await.unwrap();
    assert_eq!(e.read_now("word").await, Ok(PlcValue::Int(1 << 10)));
    e.write_point("m3", &json!(true)).await.unwrap();
    assert_eq!(e.read_now("m3").await, Ok(PlcValue::Bool(true)));
    e.disconnect().await;
}
