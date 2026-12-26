//! Helpers shared by the tests that need other programs.
#![allow(dead_code)] // Each test file uses only some of them.
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::Value;
use uuid::Uuid;

/// A directory that disappears with the test.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("fsm-{}", Uuid::new_v4().simple()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    pub fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The real program, started in `dir` with nothing but the given environment.
pub fn program(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Process {
    let mut process = Process::new(env!("CARGO_BIN_EXE_finestatemachine"));
    process.current_dir(dir).args(args).env_clear();
    for name in ["PATH", "HOME", "LLVM_PROFILE_FILE"] {
        if let Ok(value) = std::env::var(name) {
            process.env(name, value);
        }
    }
    process.env("NO_COLOR", "1").envs(env.iter().copied());
    process
}

/// Runs a command to its end.
pub fn run(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    program(dir, args, env)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// A running server process on a free port.
pub struct Server {
    process: Child,
    pub url: String,
    http: reqwest::Client,
}

impl Server {
    pub fn start(dir: &Path, env: &[(&str, &str)]) -> Self {
        let mut process = program(dir, &[], env)
            .env("FSM_LISTEN", "127.0.0.1:0")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let (found, address) = mpsc::channel();
        // Reads on, so that the pipe never fills up.
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                if let Some((_, rest)) = line.split_once("is ready addr=") {
                    let address = rest.split(' ').next().unwrap().to_string();
                    let _ = found.send(address);
                }
            }
        });
        let Ok(address) = address.recv_timeout(Duration::from_secs(30)) else {
            let _ = process.kill();
            let mut error = String::new();
            let _ = process.stderr.take().unwrap().read_to_string(&mut error);
            panic!("the server did not start: {error}");
        };
        Self {
            process,
            url: format!("http://{address}"),
            http: reqwest::Client::new(),
        }
    }

    pub async fn get(&self, path: &str) -> Value {
        let answer = self.http.get(format!("{}{path}", self.url)).send().await;
        answer.unwrap().json().await.unwrap()
    }

    pub async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let request = self.http.post(format!("{}{path}", self.url)).json(&body);
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }

    /// Creates an instance and returns its id.
    pub async fn create(&self, machine: &str, context: Value) -> String {
        let body = serde_json::json!({
            "request_id": Uuid::new_v4(), "machine": machine, "context": context
        });
        let (status, detail) = self.post("/api/instances", body).await;
        assert_eq!(status, 200, "{detail}");
        detail["instance"]["id"].as_str().unwrap().to_string()
    }

    pub async fn fire(&self, id: &str, event: &str, data: Value) -> (u16, Value) {
        let body = serde_json::json!({ "request_id": Uuid::new_v4(), "data": data });
        self.post(&format!("/api/instances/{id}/events/{event}"), body)
            .await
    }

    /// Waits until the background work brought the instance into the state.
    pub async fn wait_for(&self, id: &str, state: &str) -> Value {
        let mut detail = Value::Null;
        for _ in 0..100 {
            detail = self.get(&format!("/api/instances/{id}")).await;
            if detail["instance"]["state"] == state {
                return detail;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("`{state}` not reached: {detail}");
    }

    /// Like a crash or power loss: nothing gets a chance to clean up.
    pub fn crash(mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }

    /// Like an orchestrator does it; returns whether the exit was clean.
    pub fn terminate(mut self) -> bool {
        let id = self.process.id().to_string();
        run_command(Process::new("kill").args(["-TERM", &id]), "kill").unwrap();
        self.process.wait().unwrap().success()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Uses `TEST_DATABASE_URL` (a fresh database per run) or a throwaway local
/// cluster via `initdb`.
pub enum TestPostgres {
    External { url: String },
    Local { base_dir: PathBuf, port: u16 },
}

impl TestPostgres {
    pub async fn start() -> Result<Self> {
        if let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") {
            let name = format!("fsm_test_{}", Uuid::new_v4().simple());
            let admin = sqlx::PgPool::connect(&admin_url).await?;
            sqlx::query(&format!("CREATE DATABASE {name}"))
                .execute(&admin)
                .await?;
            let base = admin_url
                .rsplit_once('/')
                .context("TEST_DATABASE_URL needs a database name")?
                .0;
            return Ok(Self::External {
                url: format!("{base}/{name}"),
            });
        }

        let base_dir = PathBuf::from("target/test-postgres").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&base_dir)?;
        run_command(
            Process::new("initdb")
                .arg("-D")
                .arg(base_dir.join("data"))
                .args(["-U", "postgres", "-A", "trust", "--no-locale"]),
            "initdb (set TEST_DATABASE_URL to use a running server instead)",
        )?;
        let port = free_port()?;
        run_command(
            Process::new("pg_ctl")
                .arg("-D")
                .arg(base_dir.join("data"))
                .arg("-o")
                .arg(format!("-F -p {port} -c listen_addresses=127.0.0.1"))
                .args(["-w", "start"]),
            "pg_ctl start",
        )?;
        Ok(Self::Local { base_dir, port })
    }

    pub fn database_url(&self) -> String {
        match self {
            Self::External { url } => url.clone(),
            Self::Local { port, .. } => {
                format!("postgres://postgres@127.0.0.1:{port}/postgres")
            }
        }
    }
}

impl Drop for TestPostgres {
    fn drop(&mut self) {
        if let Self::Local { base_dir, .. } = self {
            let _ = Process::new("pg_ctl")
                .arg("-D")
                .arg(base_dir.join("data"))
                .args(["-m", "fast", "stop"])
                .output();
            let _ = fs::remove_dir_all(base_dir);
        }
    }
}

pub fn run_command(command: &mut Process, label: &str) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("failed to execute {label}"))?;
    if !status.success() {
        bail!("{label} failed with status {status}");
    }
    Ok(())
}

pub fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}
