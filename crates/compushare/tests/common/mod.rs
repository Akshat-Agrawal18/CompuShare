//! Shared helpers for the end-to-end tests: nodes with their own home
//! directory, and captured long-running processes.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

pub const BIN: &str = env!("CARGO_BIN_EXE_compushare");

/// One node: its own `--home` and engine binary.
pub struct Node {
    pub home: tempfile::TempDir,
    pub engine: PathBuf,
}

impl Node {
    pub fn new(engine: &Path) -> Self {
        let n = Self {
            home: tempfile::tempdir().unwrap(),
            engine: engine.to_path_buf(),
        };
        let out = n.run_ok(&["init"]);
        assert!(out.contains("Node key:"), "{out}");
        n
    }

    pub fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.arg("--home")
            .arg(self.home.path())
            .args(args)
            .env("CS_ENGINE_BIN", &self.engine)
            .env(
                "RUST_LOG",
                std::env::var("CS_E2E_LOG").unwrap_or_else(|_| "info,libp2p=warn".into()),
            )
            .stdin(Stdio::null())
            .kill_on_drop(true);
        c
    }

    /// Run to completion with a timeout; returns (success, stdout, stderr).
    pub async fn run(&self, args: &[&str], timeout: Duration) -> (bool, String, String) {
        let out = tokio::time::timeout(timeout, self.cmd(args).output())
            .await
            .unwrap_or_else(|_| panic!("compushare {args:?} timed out"))
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    pub fn run_ok(&self, args: &[&str]) -> String {
        let out = std::process::Command::new(BIN)
            .arg("--home")
            .arg(self.home.path())
            .args(args)
            .env("CS_ENGINE_BIN", &self.engine)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let (so, se) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            out.status.success(),
            "compushare {args:?} failed:\n{so}\n{se}"
        );
        so.into_owned()
    }

    pub fn node_key(&self) -> String {
        let s = self.run_ok(&["status"]);
        field(&s, "Node key:")
    }

    pub fn spawn(&self, args: &[&str]) -> Daemon {
        let mut child = self
            .cmd(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        for pipe in [
            Box::new(child.stdout.take().unwrap()) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            Box::new(child.stderr.take().unwrap()),
        ] {
            let log = log.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let mut g = log.lock().unwrap();
                    g.push_str(&l);
                    g.push('\n');
                }
            });
        }
        Daemon {
            child,
            log,
            home: self.home.path().to_path_buf(),
        }
    }
}

pub fn field(s: &str, name: &str) -> String {
    s.lines()
        .find_map(|l| l.strip_prefix(name))
        .unwrap_or_else(|| panic!("no {name:?} in:\n{s}"))
        .trim()
        .to_owned()
}

/// A long-running child process with its output captured.
pub struct Daemon {
    pub child: Child,
    pub log: Arc<Mutex<String>>,
    pub home: PathBuf,
}

impl Daemon {
    pub fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    pub async fn wait_for(&mut self, needle: &str, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        while !self.log().contains(needle) {
            if let Ok(Some(st)) = self.child.try_wait() {
                panic!("process exited ({st}) before {needle:?}:\n{}", self.log());
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {needle:?}:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn addr(&mut self) -> String {
        let f = self.home.join("data").join("run").join("addrs");
        for _ in 0..200 {
            if let Ok(s) = std::fs::read_to_string(&f)
                && let Some(l) = s.lines().find(|l| l.contains("/tcp/"))
            {
                return l.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no address file:\n{}", self.log());
    }
}

pub const LOCAL: &str = "/ip4/127.0.0.1/tcp/0";
