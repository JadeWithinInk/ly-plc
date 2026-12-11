use ly_plc::{Access, EdgeMode, HeartbeatConfig, PlcConfig, PlcPoint};

use crate::check::signal_address;
use crate::schema::{Channel, Contract, Side};

pub(crate) fn point_id(c: &Contract, signal: &str) -> String {
    c.points.id.replace("{signal}", signal)
}

/// 由约定生成点位配置。调用方需先确认 [`Contract::check`](crate::Contract::check) 没有错误，
/// 否则缺地址的信号会被跳过。
pub(crate) fn plc_config(c: &Contract) -> PlcConfig {
    let beats: Vec<&str> = c
        .channels
        .iter()
        .filter_map(|(_, ch)| match ch {
            Channel::Heartbeat(h) => Some(h),
            _ => None,
        })
        .flat_map(|h| {
            h.plc
                .iter()
                .map(|b| b.signal.as_str())
                .chain(h.pc.iter().map(|b| b.signal.as_str()))
        })
        .collect();
    let points = c
        .signals
        .iter()
        .filter_map(|(name, s)| {
            Some(PlcPoint {
                id: point_id(c, name),
                name: s.label.clone().unwrap_or_else(|| name.to_string()),
                address: signal_address(c, s)?,
                data_type: s.data_type,
                word_order: s.word_order,
                access: match s.writer {
                    Side::Pc => Access::ReadWrite,
                    Side::Plc => Access::Read,
                },
                edge: EdgeMode::None,
                log_changes: s.log.unwrap_or(!beats.contains(&name)),
                poll: s.poll,
                tags: vec![name.to_string()],
                description: s.description.clone().unwrap_or_default(),
            })
        })
        .collect();
    let heartbeat = c
        .channels
        .iter()
        .find_map(|(_, ch)| match ch {
            Channel::Heartbeat(h) => h.pc.as_ref(),
            _ => None,
        })
        .map(|b| HeartbeatConfig {
            point_id: Some(point_id(c, &b.signal)),
            interval_ms: b.period.0.as_millis() as u64,
        })
        .unwrap_or_default();
    PlcConfig {
        connection: c.connection.clone(),
        points,
        heartbeat,
        ..PlcConfig::default()
    }
}
