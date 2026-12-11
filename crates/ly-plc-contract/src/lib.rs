//! PC–PLC 接口约定：从 YAML 读入、静态检查、生成 ly-plc 的点位配置。设计见仓库
//! `docs/design/ai-assisted-plc.md` 第 5 节。

mod check;
pub mod expr;
mod generate;
pub mod monitor;
mod schema;

use std::path::Path;

use ly_plc::PlcConfig;

pub use check::{Diagnostic, Report, Severity};
pub use monitor::{ContractWatch, Monitor, MonitorStatus};
pub use schema::*;

impl Contract {
    /// 解析 YAML。语法错误、未知字段、缺少必填字段在这里报；语义检查用 [`check`](Self::check)。
    pub fn from_yaml(text: &str) -> Result<Self, String> {
        serde_saphyr::from_str(text).map_err(|e| e.to_string())
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("读取约定文件 {} 失败：{e}", path.display()))?;
        Self::from_yaml(&text)
    }

    /// 静态检查：写入方、地址、类型、通道角色、约束表达式，以及生成的点位配置能否通过 `PlcConfig::validate`。
    pub fn check(&self) -> Report {
        check::check(self)
    }

    /// 检查通过后生成点位配置；有错误时返回检查报告。
    pub fn plc_config(&self) -> Result<PlcConfig, Report> {
        let report = self.check();
        if report.has_errors() {
            return Err(report);
        }
        Ok(generate::plc_config(self))
    }

    /// 信号的完整地址：显式地址，或数据区加偏移（如 `DB4.DBD8`）。信号不存在或缺地址时为 `None`。
    pub fn signal_address(&self, signal: &str) -> Option<String> {
        check::signal_address(self, self.signals.get(signal)?)
    }

    /// 信号对应的点位 ID（按 `points.id` 模板）。
    pub fn point_id(&self, signal: &str) -> String {
        generate::point_id(self, signal)
    }
}
