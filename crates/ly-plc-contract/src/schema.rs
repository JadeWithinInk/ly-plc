use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use ly_plc::{ConnectionConfig, DataType, WordOrder};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::Deserialize;

/// 接口约定：一个 PLC 连接上 PC 与 PLC 之间的全部信号与交互。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Contract {
    pub interface: String,
    pub version: i64,
    #[serde(default)]
    pub description: Option<String>,
    /// 缺省的部署参数，格式与点位配置的 `connection` 相同；未知字段报错。
    #[serde(default, deserialize_with = "strict_connection")]
    pub connection: ConnectionConfig,
    #[serde(default)]
    pub layout: Layout,
    #[serde(default)]
    pub points: PointOptions,
    pub signals: OrderedMap<Signal>,
    #[serde(default)]
    pub channels: OrderedMap<Channel>,
    #[serde(default)]
    pub constraints: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Side {
    Plc,
    Pc,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::Plc => Side::Pc,
            Side::Pc => Side::Plc,
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Side::Plc => "plc",
            Side::Pc => "pc",
        })
    }
}

/// 按写入方划分的数据区，供 `offset` 形式的信号使用。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Layout {
    pub plc: Option<Area>,
    pub pc: Option<Area>,
}

impl Layout {
    pub fn area(&self, side: Side) -> Option<&Area> {
        match side {
            Side::Plc => self.plc.as_ref(),
            Side::Pc => self.pc.as_ref(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Area {
    pub db: u16,
}

/// 生成点位配置的选项。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PointOptions {
    /// 点位 ID 模板，`{signal}` 替换为信号名。
    pub id: String,
}

impl Default for PointOptions {
    fn default() -> Self {
        Self {
            id: "{signal}".into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Signal {
    #[serde(rename = "type")]
    pub data_type: DataType,
    pub writer: Side,
    /// 绝对地址，如 `DB4.DBW0`。
    #[serde(default)]
    pub address: Option<String>,
    /// 相对写入方数据区（`layout`）的地址，如 `DBW0`。
    #[serde(default)]
    pub offset: Option<String>,
    /// `string` / `smartString` 的最大字符数，`bytes` 的字节数。
    #[serde(default)]
    pub len: Option<u32>,
    #[serde(default)]
    pub word_order: Option<WordOrder>,
    #[serde(default, rename = "enum")]
    pub enum_names: Option<EnumNames>,
    #[serde(default)]
    pub range: Option<IntRange>,
    /// 表示「空」的取值，如序号的 0。
    #[serde(default)]
    pub none: Option<i64>,
    #[serde(default)]
    pub unit: Option<String>,
    /// 生成点位的名称，缺省为信号名。
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "yes")]
    pub poll: bool,
    /// 是否记录值变化日志；缺省时心跳信号为 `false`，其余为 `true`。
    #[serde(default)]
    pub log: Option<bool>,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "pattern", rename_all = "camelCase")]
pub enum Channel {
    Request(RequestChannel),
    Heartbeat(HeartbeatChannel),
    Version(VersionChannel),
    Hold(HoldChannel),
    State(StateChannel),
}

impl Channel {
    pub fn pattern(&self) -> &'static str {
        match self {
            Channel::Request(_) => "request",
            Channel::Heartbeat(_) => "heartbeat",
            Channel::Version(_) => "version",
            Channel::Hold(_) => "hold",
            Channel::State(_) => "state",
        }
    }
}

/// 带序号的请求 / 应答，见设计文档 5.4。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestChannel {
    pub initiator: Side,
    pub seq: String,
    #[serde(default)]
    pub seq_rule: SeqRule,
    #[serde(default)]
    pub request: Vec<String>,
    #[serde(default)]
    pub active: Option<String>,
    #[serde(default)]
    pub accept: Option<Accept>,
    #[serde(default = "one")]
    pub stable_reads: u32,
    #[serde(default)]
    pub accept_ack: Option<String>,
    #[serde(default)]
    pub respond_after: RespondAfter,
    #[serde(default)]
    pub response: Vec<String>,
    pub ack: String,
    #[serde(default)]
    pub ack_clear: AckClear,
    #[serde(default)]
    pub on_seq_change_while_active: SeqChangeWhileActive,
    #[serde(default)]
    pub verify_writes: bool,
    #[serde(default)]
    pub decline: Decline,
    #[serde(default)]
    pub timeouts: RequestTimeouts,
    #[serde(default)]
    pub description: Option<String>,
}

fn one() -> u32 {
    1
}

impl RequestChannel {
    /// 何时算收到：未配置时有 `active` 为「序号变化或电平上升」，否则为「序号变化」。
    pub fn accept_triggers(&self) -> Vec<AcceptTrigger> {
        match &self.accept {
            Some(a) => a.0.clone(),
            None if self.active.is_some() => {
                vec![AcceptTrigger::SeqChange, AcceptTrigger::ActiveRise]
            }
            None => vec![AcceptTrigger::SeqChange],
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SeqRule {
    #[serde(default = "one_i64")]
    pub start: i64,
    #[serde(default = "one_i64")]
    pub wrap_to: i64,
    #[serde(default)]
    pub step: SeqStep,
}

fn one_i64() -> i64 {
    1
}

impl Default for SeqRule {
    fn default() -> Self {
        Self {
            start: 1,
            wrap_to: 1,
            step: SeqStep::Any,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SeqStep {
    /// 只看是否变化。
    #[default]
    Any,
    /// 每次加一，到上限后回到 `wrapTo`。
    Increment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptTrigger {
    SeqChange,
    ActiveRise,
}

/// `seqChange`、`activeRise`，或用 `|` 连接表示任一。
#[derive(Clone, Debug)]
pub struct Accept(pub Vec<AcceptTrigger>);

impl<'de> Deserialize<'de> for Accept {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        let mut triggers = Vec::new();
        for part in text.split('|').map(str::trim) {
            let t = match part {
                "seqChange" => AcceptTrigger::SeqChange,
                "activeRise" => AcceptTrigger::ActiveRise,
                other => {
                    return Err(de::Error::custom(format!(
                        "accept 只能是 seqChange、activeRise 或用 | 连接，收到「{other}」"
                    )))
                }
            };
            if !triggers.contains(&t) {
                triggers.push(t);
            }
        }
        Ok(Accept(triggers))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RespondAfter {
    #[default]
    Accept,
    ActiveFall,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AckClear {
    #[default]
    None,
    /// 新请求到达时 ack 恰好等于新序号，应答方先把 ack 写成 `none`。
    OnCollision,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SeqChangeWhileActive {
    /// 本次记为丢失，不应答。
    #[default]
    Lost,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Decline {
    /// 应答方可以不应答，由发起方超时处理。
    #[default]
    Allowed,
    Forbidden,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestTimeouts {
    /// 应答期限；`~` 表示待定。
    #[serde(default)]
    pub response: Option<Millis>,
    #[serde(default)]
    pub active_max: Option<Millis>,
    #[serde(default)]
    pub accept: Option<Millis>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HeartbeatChannel {
    #[serde(default)]
    pub plc: Option<PlcBeat>,
    #[serde(default)]
    pub pc: Option<PcBeat>,
}

/// PLC 的心跳：超过 `timeout` 不变化判为失联。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlcBeat {
    pub signal: String,
    pub timeout: Millis,
}

/// PC 的心跳：由引擎每 `period` 翻转一次。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PcBeat {
    pub signal: String,
    pub period: Millis,
}

/// 双方各写一个接口版本号，连接后校验等于 `version`。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionChannel {
    #[serde(default)]
    pub plc: Option<String>,
    #[serde(default)]
    pub pc: Option<String>,
}

/// 由 `by` 一方持续保持的输出，被改动就重写。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HoldChannel {
    #[serde(default = "pc_side")]
    pub by: Side,
    pub signals: Vec<String>,
}

fn pc_side() -> Side {
    Side::Pc
}

/// 枚举状态字与合法的状态转换。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StateChannel {
    pub signal: String,
    #[serde(default)]
    pub transitions: OrderedMap<Vec<String>>,
}

/// 保持 YAML 中声明顺序的映射；键重复时报错。
#[derive(Clone, Debug)]
pub struct OrderedMap<T>(pub Vec<(String, T)>);

impl<T> Default for OrderedMap<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> OrderedMap<T> {
    pub fn get(&self, key: &str) -> Option<&T> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &T)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OrderedMap<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
            type Value = OrderedMap<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("映射")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut items: Vec<(String, T)> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if items.iter().any(|(k, _)| *k == key) {
                        return Err(de::Error::custom(format!("键「{key}」重复")));
                    }
                    items.push((key, map.next_value()?));
                }
                Ok(OrderedMap(items))
            }
        }
        d.deserialize_map(V(PhantomData))
    }
}

/// 整数闭区间，写成 `a..=b`；单个值写成整数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntRange {
    pub lo: i64,
    pub hi: i64,
}

impl IntRange {
    pub fn contains(&self, v: i64) -> bool {
        self.lo <= v && v <= self.hi
    }

    pub fn overlaps(&self, other: &IntRange) -> bool {
        self.lo <= other.hi && other.lo <= self.hi
    }

    fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if let Some((lo, hi)) = text.split_once("..=") {
            let p = |s: &str| {
                s.trim()
                    .parse::<i64>()
                    .map_err(|_| format!("无法识别的区间「{text}」，应写成 a..=b"))
            };
            Ok(IntRange {
                lo: p(lo)?,
                hi: p(hi)?,
            })
        } else {
            let v = text
                .parse::<i64>()
                .map_err(|_| format!("无法识别的取值「{text}」，应为整数或 a..=b"))?;
            Ok(IntRange { lo: v, hi: v })
        }
    }
}

impl fmt::Display for IntRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.lo == self.hi {
            write!(f, "{}", self.lo)
        } else {
            write!(f, "{}..={}", self.lo, self.hi)
        }
    }
}

struct IntRangeVisitor;

impl Visitor<'_> for IntRangeVisitor {
    type Value = IntRange;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("整数或 a..=b")
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<IntRange, E> {
        Ok(IntRange { lo: v, hi: v })
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<IntRange, E> {
        let v = i64::try_from(v).map_err(|_| E::custom("取值超出 i64"))?;
        Ok(IntRange { lo: v, hi: v })
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<IntRange, E> {
        IntRange::parse(v).map_err(E::custom)
    }
}

impl<'de> Deserialize<'de> for IntRange {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(IntRangeVisitor)
    }
}

/// 枚举取值到名字，键为整数或 `a..=b`，保持声明顺序。
#[derive(Clone, Debug, Default)]
pub struct EnumNames(pub Vec<(IntRange, String)>);

impl EnumNames {
    pub fn name_of(&self, v: i64) -> Option<&str> {
        self.0
            .iter()
            .find(|(r, _)| r.contains(v))
            .map(|(_, n)| n.as_str())
    }

    pub fn ranges_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = IntRange> + 'a {
        self.0
            .iter()
            .filter(move |(_, n)| n == name)
            .map(|(r, _)| *r)
    }

    pub fn has_name(&self, name: &str) -> bool {
        self.0.iter().any(|(_, n)| n == name)
    }
}

impl<'de> Deserialize<'de> for EnumNames {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Key(IntRange);
        impl<'de> Deserialize<'de> for Key {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                d.deserialize_any(IntRangeVisitor).map(Key)
            }
        }
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = EnumNames;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("取值到名字的映射")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<EnumNames, A::Error> {
                let mut items = Vec::new();
                while let Some(Key(range)) = map.next_key::<Key>()? {
                    items.push((range, map.next_value::<String>()?));
                }
                Ok(EnumNames(items))
            }
        }
        d.deserialize_map(V)
    }
}

/// 时长：整数为毫秒，或带单位 `ms` / `s` / `min` / `h` 的字符串，如 `500ms`、`3s`、`20min`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Millis(pub Duration);

impl Millis {
    fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let split = text
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len());
        let (num, unit) = text.split_at(split);
        let n: u64 = num
            .parse()
            .map_err(|_| format!("无法识别的时长「{text}」"))?;
        let scale: u64 = match unit.trim() {
            "" | "ms" => 1,
            "s" => 1_000,
            "min" => 60_000,
            "h" => 3_600_000,
            _ => return Err(format!("无法识别的时长单位「{unit}」，可用 ms、s、min、h")),
        };
        let ms = n
            .checked_mul(scale)
            .ok_or_else(|| format!("时长「{text}」过大"))?;
        Ok(Millis(Duration::from_millis(ms)))
    }
}

impl<'de> Deserialize<'de> for Millis {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Millis;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("毫秒数或带单位的时长，如 500ms、3s")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Millis, E> {
                Ok(Millis(Duration::from_millis(v)))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Millis, E> {
                u64::try_from(v)
                    .map(|v| Millis(Duration::from_millis(v)))
                    .map_err(|_| E::custom("时长不能为负"))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Millis, E> {
                Millis::parse(v).map_err(E::custom)
            }
        }
        d.deserialize_any(V)
    }
}

/// 反序列化 `connection`，并拒绝 [`ConnectionConfig`] 及其子配置里没有的字段（核心库读 JSON 时忽略未知字段，
/// 约定里写错键名应当报错）。
fn strict_connection<'de, D: Deserializer<'de>>(d: D) -> Result<ConnectionConfig, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let known = serde_json::to_value(ConnectionConfig::default()).map_err(de::Error::custom)?;
    if let Some(path) = unknown_key(&value, &known, "connection") {
        return Err(de::Error::custom(format!("{path} 不是已知字段")));
    }
    serde_json::from_value(value).map_err(de::Error::custom)
}

fn unknown_key(value: &serde_json::Value, known: &serde_json::Value, path: &str) -> Option<String> {
    let (serde_json::Value::Object(given), serde_json::Value::Object(known)) = (value, known)
    else {
        return None;
    };
    given.iter().find_map(|(key, sub)| {
        let path = format!("{path}.{key}");
        match known.get(key) {
            None => Some(path),
            Some(k) => unknown_key(sub, k, &path),
        }
    })
}
