use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct PythonServer {
    script: &'static str,
    pub port: u16,
    child: Option<Child>,
}

impl PythonServer {
    pub fn start(script: &'static str) -> Self {
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut server = Self {
            script,
            port,
            child: None,
        };
        server.spawn();
        server
    }

    pub fn spawn(&mut self) {
        let python = std::env::var_os("LY_PLC_TEST_PYTHON")
            .or_else(|| std::env::var_os("LY_PLC_S7_PYTHON"))
            .expect("请设置 LY_PLC_TEST_PYTHON 为测试用 Python 的绝对路径");
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools")
            .join(self.script);
        let child = Command::new(python)
            .arg(script)
            .args(["--host", "127.0.0.1", "--port", &self.port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|e| panic!("启动 {} 失败: {e}", self.script));
        let child = self.child.insert(child);
        let addr = (Ipv4Addr::LOCALHOST, self.port).into();
        let started = Instant::now();
        while TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_err() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("{} 启动时退出: {status}", self.script);
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "{} 未在 {addr} 启动",
                self.script
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for PythonServer {
    fn drop(&mut self) {
        self.kill();
    }
}
