use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::event::{EventSink, PlcEvent};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Copy)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

#[derive(Clone, Copy)]
pub enum Category {
    Connection,
    Value,
    Write,
    Edge,
    Error,
    Config,
    /// 对照接口约定发现的问题（违反约束、非法状态转换等），由上层的约定旁观者写入。
    Contract,
}

impl Category {
    fn as_str(self) -> &'static str {
        match self {
            Category::Connection => "connection",
            Category::Value => "value",
            Category::Write => "write",
            Category::Edge => "edge",
            Category::Error => "error",
            Category::Config => "config",
            Category::Contract => "contract",
        }
    }
}

/// 操作来源，记在日志的 `actor` 列，写成 `app`、`user`、`agent:<客户端>`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    /// 上位机程序自身的逻辑。
    App,
    /// 操作员在界面上的操作。
    User,
    /// AI 客户端，带客户端名，如 `Actor::Agent("claude-code".into())`。
    Agent(String),
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Actor::App => f.write_str("app"),
            Actor::User => f.write_str("user"),
            Actor::Agent(client) => write!(f, "agent:{client}"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub id: i64,
    pub ts: i64,
    pub level: String,
    pub category: String,
    pub point_id: Option<String>,
    pub point_name: Option<String>,
    pub message: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    /// 关联上下文：设置了日志关联点位（[`PlcEngine::set_log_context`](crate::PlcEngine::set_log_context)）时为
    /// 记录这条日志时该点位的值，形如 `requestSeq=12`。
    pub context: Option<String>,
    /// 操作来源（[`Actor`] 的文本形式）。经 [`PlcEngine::with_actor`](crate::PlcEngine::with_actor) 发起的写入才有。
    pub actor: Option<String>,
}

impl LogEntry {
    pub fn new(level: Level, category: Category, message: impl Into<String>) -> Self {
        Self::at(now_ms(), level, category, message)
    }

    pub(crate) fn at(
        ts: i64,
        level: Level,
        category: Category,
        message: impl Into<String>,
    ) -> Self {
        Self {
            id: 0,
            ts,
            level: level.as_str().into(),
            category: category.as_str().into(),
            point_id: None,
            point_name: None,
            message: message.into(),
            old_value: None,
            new_value: None,
            context: None,
            actor: None,
        }
    }

    pub fn point(mut self, id: &str, name: &str) -> Self {
        self.point_id = Some(id.into());
        self.point_name = Some(name.into());
        self
    }

    pub fn values(mut self, old: Option<String>, new: Option<String>) -> Self {
        self.old_value = old;
        self.new_value = new;
        self
    }

    pub fn actor(mut self, actor: &Actor) -> Self {
        self.actor = Some(actor.to_string());
        self
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LogQuery {
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub levels: Vec<String>,
    pub categories: Vec<String>,
    pub point_id: Option<String>,
    /// 按关联上下文精确匹配，如 `requestSeq=12`。
    pub context: Option<String>,
    /// 按操作来源精确匹配，如 `agent:claude-code`；`agent` 匹配全部 AI 客户端（`agent:` 开头，区分大小写）。
    /// `None` 或空串不筛选。
    pub actor: Option<String>,
    pub keyword: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// 一次交互（如带序号的请求/应答）的记录，写在 `plc_transaction` 表。
///
/// 库不解释各字段的含义，由上层（如 `ly-plc-contract` 的旁观者）填写。交互由（`channel`、`seq`、`start_ts`）唯一确定，
/// 序号会回绕、会随 PLC 重启重置。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionRecord {
    /// 写入后由日志库分配，写入时忽略。
    pub id: i64,
    pub channel: String,
    pub seq: Option<i64>,
    /// 连接轮次，见 [`PollFrame::session`](crate::PollFrame::session)。
    pub session: u64,
    pub start_ts: i64,
    pub end_ts: Option<i64>,
    /// 结果，如 `completed`、`timeout`、`lost`。
    pub outcome: String,
    /// 结论或出错说明。
    pub message: String,
    /// 各阶段及其时间，按发生先后排列。
    pub phases: Vec<TransactionPhase>,
    pub request: serde_json::Map<String, serde_json::Value>,
    pub response: serde_json::Map<String, serde_json::Value>,
    /// 关联上下文，如宿主的 `cycle_id`。
    pub context: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransactionPhase {
    pub name: String,
    pub ts: i64,
}

impl TransactionRecord {
    /// 交互 ID：`{channel}#{seq}`，没有序号时只有通道名。
    pub fn key(&self) -> String {
        match self.seq {
            Some(seq) => format!("{}#{seq}", self.channel),
            None => self.channel.clone(),
        }
    }

    pub fn phase(&self, name: &str) -> Option<i64> {
        self.phases.iter().find(|p| p.name == name).map(|p| p.ts)
    }
}

/// 交互记录查询，结果按开始时间从新到旧。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct TransactionQuery {
    /// 开始时间不早于。
    pub start: Option<i64>,
    /// 开始时间不晚于。
    pub end: Option<i64>,
    pub channel: Option<String>,
    pub seq: Option<i64>,
    /// 按关联上下文精确匹配。
    pub context: Option<String>,
    /// 只看这些结果，空表示全部。
    pub outcomes: Vec<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Serialize)]
pub struct TransactionPage {
    pub total: i64,
    pub items: Vec<TransactionRecord>,
}

#[derive(Serialize)]
pub struct LogPage {
    pub total: i64,
    pub items: Vec<LogEntry>,
}

#[derive(Serialize)]
pub struct HistorySample {
    pub ts: i64,
    pub value: Option<String>,
}

enum Record {
    Log(LogEntry),
    Transaction(TransactionRecord),
}

pub struct Logbook {
    tx: Sender<Record>,
    reader: Mutex<Connection>,
    retention_days: Arc<AtomicU32>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS plc_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts INTEGER NOT NULL,
    level TEXT NOT NULL,
    category TEXT NOT NULL,
    point_id TEXT,
    point_name TEXT,
    message TEXT NOT NULL,
    old_value TEXT,
    new_value TEXT,
    context TEXT,
    actor TEXT
);
CREATE INDEX IF NOT EXISTS idx_plc_log_ts ON plc_log(ts);
CREATE INDEX IF NOT EXISTS idx_plc_log_point ON plc_log(point_id, ts);
CREATE TABLE IF NOT EXISTS plc_transaction (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel TEXT NOT NULL,
    seq INTEGER,
    session INTEGER NOT NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER,
    outcome TEXT NOT NULL,
    message TEXT NOT NULL,
    phases TEXT NOT NULL,
    request TEXT NOT NULL,
    response TEXT NOT NULL,
    context TEXT
);
CREATE INDEX IF NOT EXISTS idx_plc_transaction_start ON plc_transaction(start_ts);
CREATE INDEX IF NOT EXISTS idx_plc_transaction_key ON plc_transaction(channel, seq, start_ts);
CREATE INDEX IF NOT EXISTS idx_plc_transaction_outcome ON plc_transaction(outcome, start_ts);
";

/// 建表，旧库缺列时补上空列（0.3 及以前没有 context，0.4 及以前没有 actor），旧记录为空。
/// 在写事务里查列和补列，多个进程同时打开旧库时不会重复补列。
fn init_schema(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(SCHEMA)?;
    for column in ["context", "actor"] {
        let present = tx
            .prepare("SELECT 1 FROM pragma_table_info('plc_log') WHERE name = ?1")?
            .exists([column])?;
        if !present {
            tx.execute_batch(&format!("ALTER TABLE plc_log ADD COLUMN {column} TEXT;"))?;
        }
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_plc_log_context ON plc_log(context, ts);
         CREATE INDEX IF NOT EXISTS idx_plc_log_actor ON plc_log(actor, ts);",
    )?;
    tx.commit()
}

const COLUMNS: &str =
    "id, ts, level, category, point_id, point_name, message, old_value, new_value, context, actor";

fn open_conn(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
    Ok(conn)
}

fn row_to_entry(row: &rusqlite::Row) -> rusqlite::Result<LogEntry> {
    Ok(LogEntry {
        id: row.get(0)?,
        ts: row.get(1)?,
        level: row.get(2)?,
        category: row.get(3)?,
        point_id: row.get(4)?,
        point_name: row.get(5)?,
        message: row.get(6)?,
        old_value: row.get(7)?,
        new_value: row.get(8)?,
        context: row.get(9)?,
        actor: row.get(10)?,
    })
}

fn json_column<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row,
    i: usize,
) -> rusqlite::Result<T> {
    let text: String = row.get(i)?;
    serde_json::from_str(&text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn row_to_transaction(row: &rusqlite::Row) -> rusqlite::Result<TransactionRecord> {
    Ok(TransactionRecord {
        id: row.get(0)?,
        channel: row.get(1)?,
        seq: row.get(2)?,
        session: row.get::<_, i64>(3)? as u64,
        start_ts: row.get(4)?,
        end_ts: row.get(5)?,
        outcome: row.get(6)?,
        message: row.get(7)?,
        phases: json_column(row, 8)?,
        request: json_column(row, 9)?,
        response: json_column(row, 10)?,
        context: row.get(11)?,
    })
}

impl Logbook {
    pub fn open(path: &Path, sink: EventSink, retention_days: u32) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
        }
        let mut writer = open_conn(path).map_err(|e| format!("打开日志库失败: {e}"))?;
        init_schema(&mut writer).map_err(|e| format!("初始化日志库失败: {e}"))?;
        let reader = open_conn(path).map_err(|e| format!("打开日志库失败: {e}"))?;
        let retention = Arc::new(AtomicU32::new(retention_days));
        let (tx, rx) = mpsc::channel();
        let r = retention.clone();
        std::thread::Builder::new()
            .name("plc-log".into())
            .spawn(move || writer_loop(writer, rx, sink, r))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            reader: Mutex::new(reader),
            retention_days: retention,
        })
    }

    pub fn log(&self, entry: LogEntry) {
        let _ = self.tx.send(Record::Log(entry));
    }

    /// 写入一条交互记录（异步，与日志同一个写入线程）。
    pub fn record_transaction(&self, record: TransactionRecord) {
        let _ = self.tx.send(Record::Transaction(record));
    }

    pub fn query_transactions(&self, q: &TransactionQuery) -> Result<TransactionPage, String> {
        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<SqlValue> = Vec::new();
        if let Some(s) = q.start {
            clauses.push("start_ts >= ?".into());
            args.push(SqlValue::Integer(s));
        }
        if let Some(e) = q.end {
            clauses.push("start_ts <= ?".into());
            args.push(SqlValue::Integer(e));
        }
        if let Some(c) = q.channel.as_ref().filter(|s| !s.is_empty()) {
            clauses.push("channel = ?".into());
            args.push(SqlValue::Text(c.clone()));
        }
        if let Some(seq) = q.seq {
            clauses.push("seq = ?".into());
            args.push(SqlValue::Integer(seq));
        }
        if let Some(c) = q.context.as_ref().filter(|s| !s.is_empty()) {
            clauses.push("context = ?".into());
            args.push(SqlValue::Text(c.clone()));
        }
        if !q.outcomes.is_empty() {
            clauses.push(format!(
                "outcome IN ({})",
                vec!["?"; q.outcomes.len()].join(",")
            ));
            args.extend(q.outcomes.iter().map(|v| SqlValue::Text(v.clone())));
        }
        let filter = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let limit = q.limit.unwrap_or(50).clamp(1, 1000) as i64;
        let offset = q.offset.unwrap_or(0) as i64;

        let conn = self.reader.lock().unwrap();
        let total: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM plc_transaction {filter}"),
                params_from_iter(args.iter()),
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        args.push(SqlValue::Integer(limit));
        args.push(SqlValue::Integer(offset));
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, channel, seq, session, start_ts, end_ts, outcome, message, phases, request, response, context \
                 FROM plc_transaction {filter} ORDER BY start_ts DESC, id DESC LIMIT ? OFFSET ?"
            ))
            .map_err(|e| e.to_string())?;
        let items = stmt
            .query_map(params_from_iter(args.iter()), row_to_transaction)
            .map_err(|e| e.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?;
        Ok(TransactionPage { total, items })
    }

    pub fn set_retention(&self, days: u32) {
        self.retention_days.store(days, Ordering::Relaxed);
    }

    pub fn query(&self, q: &LogQuery) -> Result<LogPage, String> {
        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<SqlValue> = Vec::new();
        if let Some(s) = q.start {
            clauses.push("ts >= ?".into());
            args.push(SqlValue::Integer(s));
        }
        if let Some(e) = q.end {
            clauses.push("ts <= ?".into());
            args.push(SqlValue::Integer(e));
        }
        for (column, list) in [("level", &q.levels), ("category", &q.categories)] {
            if !list.is_empty() {
                clauses.push(format!("{column} IN ({})", vec!["?"; list.len()].join(",")));
                args.extend(list.iter().map(|v| SqlValue::Text(v.clone())));
            }
        }
        if let Some(p) = q.point_id.as_ref().filter(|s| !s.is_empty()) {
            clauses.push("point_id = ?".into());
            args.push(SqlValue::Text(p.clone()));
        }
        if let Some(c) = q.context.as_ref().filter(|s| !s.is_empty()) {
            clauses.push("context = ?".into());
            args.push(SqlValue::Text(c.clone()));
        }
        match q.actor.as_deref().filter(|s| !s.is_empty()) {
            Some("agent") => clauses.push("actor GLOB 'agent:*'".into()),
            Some(a) => {
                clauses.push("actor = ?".into());
                args.push(SqlValue::Text(a.into()));
            }
            None => {}
        }
        if let Some(k) = q
            .keyword
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            clauses.push("(message LIKE ? OR point_name LIKE ? OR context LIKE ?)".into());
            let pattern = format!("%{k}%");
            args.push(SqlValue::Text(pattern.clone()));
            args.push(SqlValue::Text(pattern.clone()));
            args.push(SqlValue::Text(pattern));
        }
        let filter = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let limit = q.limit.unwrap_or(200).clamp(1, 1000) as i64;
        let offset = q.offset.unwrap_or(0) as i64;

        let conn = self.reader.lock().unwrap();
        let total: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM plc_log {filter}"),
                params_from_iter(args.iter()),
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        args.push(SqlValue::Integer(limit));
        args.push(SqlValue::Integer(offset));
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM plc_log {filter} ORDER BY ts DESC, id DESC LIMIT ? OFFSET ?"
            ))
            .map_err(|e| e.to_string())?;
        let items = stmt
            .query_map(params_from_iter(args.iter()), row_to_entry)
            .map_err(|e| e.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?;
        Ok(LogPage { total, items })
    }

    pub fn point_history(
        &self,
        point_id: &str,
        start: i64,
        end: i64,
    ) -> Result<Vec<HistorySample>, String> {
        let conn = self.reader.lock().unwrap();
        let mut samples = Vec::new();
        let baseline = conn.query_row(
            "SELECT new_value FROM plc_log WHERE point_id = ?1 AND category = 'value' AND ts < ?2 ORDER BY ts DESC, id DESC LIMIT 1",
            params![point_id, start],
            |r| r.get::<_, Option<String>>(0),
        );
        if let Ok(value) = baseline {
            samples.push(HistorySample { ts: start, value });
        }
        let mut stmt = conn
            .prepare(
                "SELECT ts, new_value FROM plc_log WHERE point_id = ?1 AND category = 'value' AND ts BETWEEN ?2 AND ?3 ORDER BY ts ASC, id ASC LIMIT 20000",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![point_id, start, end], |r| {
                Ok(HistorySample {
                    ts: r.get(0)?,
                    value: r.get(1)?,
                })
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            samples.push(row.map_err(|e| e.to_string())?);
        }
        Ok(samples)
    }
}

fn purge(conn: &Connection, days: u32) {
    if days == 0 {
        return;
    }
    let cutoff = now_ms() - days as i64 * 86_400_000;
    let _ = conn.execute("DELETE FROM plc_log WHERE ts < ?1", params![cutoff]);
    let _ = conn.execute(
        "DELETE FROM plc_transaction WHERE start_ts < ?1",
        params![cutoff],
    );
}

/// 交互记录与日志分开提交，一边写入失败不会连累另一边。
fn insert_transactions(
    conn: &mut Connection,
    transactions: &[TransactionRecord],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO plc_transaction (channel, seq, session, start_ts, end_ts, outcome, message, phases, request, response, context) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        for t in transactions {
            stmt.execute(params![
                t.channel,
                t.seq,
                t.session as i64,
                t.start_ts,
                t.end_ts,
                t.outcome,
                t.message,
                json(&t.phases),
                json(&t.request),
                json(&t.response),
                t.context
            ])?;
        }
    }
    tx.commit()
}

fn insert_batch(conn: &mut Connection, batch: &mut [LogEntry]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO plc_log (ts, level, category, point_id, point_name, message, old_value, new_value, context, actor) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for e in batch.iter_mut() {
            stmt.execute(params![
                e.ts,
                e.level,
                e.category,
                e.point_id,
                e.point_name,
                e.message,
                e.old_value,
                e.new_value,
                e.context,
                e.actor
            ])?;
            e.id = tx.last_insert_rowid();
        }
    }
    tx.commit()
}

fn json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn writer_loop(
    mut conn: Connection,
    rx: Receiver<Record>,
    sink: EventSink,
    retention: Arc<AtomicU32>,
) {
    let mut last_purge: Option<Instant> = None;
    loop {
        if last_purge.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
            purge(&conn, retention.load(Ordering::Relaxed));
            last_purge = Some(Instant::now());
        }
        let first = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(e) => e,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut batch = Vec::new();
        let mut transactions = Vec::new();
        let mut next = Some(first);
        while let Some(record) = next {
            match record {
                Record::Log(e) => batch.push(e),
                Record::Transaction(t) => transactions.push(t),
            }
            next = if batch.len() + transactions.len() < 500 {
                rx.try_recv().ok()
            } else {
                None
            };
        }
        if !transactions.is_empty() {
            if let Err(e) = insert_transactions(&mut conn, &transactions) {
                eprintln!("PLC 交互记录写入失败: {e}");
            }
        }
        if !batch.is_empty() {
            match insert_batch(&mut conn, &mut batch) {
                Ok(()) => sink(PlcEvent::Logs(batch)),
                Err(e) => eprintln!("PLC 日志写入失败: {e}"),
            }
        }
    }
}
