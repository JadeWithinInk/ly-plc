//! 检查约定文件并打印生成的点位配置：
//! `cargo run -p ly-plc-contract --example contract -- contracts/gluesight-v9.yaml`

use std::path::Path;
use std::process::ExitCode;

use ly_plc_contract::Contract;

fn main() -> ExitCode {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("用法: contract <约定文件.yaml>");
        return ExitCode::FAILURE;
    };
    let contract = match Contract::load(Path::new(&path)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let report = contract.check();
    eprint!("{report}");
    match contract.plc_config() {
        Ok(config) => {
            println!("{}", serde_json::to_string_pretty(&config).unwrap());
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::FAILURE,
    }
}
