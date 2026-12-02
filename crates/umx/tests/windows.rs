//! The Windows end-to-end smoke (ruling 9, prime's ruling: the Unix integration files stay Unix-only for now). It
//! drives the real binary the way the VM proof does: a daemon on its owner-only named pipe, a graph written and read
//! back, a restart, a stop, and the per-user Run-key service in its sandbox key (nothing runs it at login).
#![cfg(windows)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use umx_protocol::Envelope;

/// A private UMX_HOME, also the only graph root; the daemon in it is stopped and the folder removed on drop.
struct Home {
    path: PathBuf,
    daemon: Option<Child>,
}

impl Home {
    fn new(name: &str) -> Home {
        let path = std::env::temp_dir().join(format!("umx-win-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Home { path, daemon: None }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_umx"));
        cmd.args(args)
            .arg("--json")
            .env("UMX_HOME", &self.path)
            .env("UMX_ROOTS", &self.path)
            .env_remove("UMX_OUTPUT")
            .env_remove("UMX_GRAPH")
            .env_remove("UMX_SERVICE_TOOL")
            .stdin(Stdio::null());
        cmd
    }

    /// Runs umx and returns its envelope and exit code.
    fn umx(&self, args: &[&str]) -> (Envelope, i32) {
        self.umx_with(args, &[])
    }

    fn umx_with(&self, args: &[&str], env: &[(&str, &str)]) -> (Envelope, i32) {
        let out = self
            .command(args)
            .envs(env.iter().copied())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        let env = Envelope::from_json(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "umx {args:?}: {e}: {}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
        (env, out.status.code().unwrap_or(-1))
    }

    /// The command must succeed; returns its envelope.
    fn ok(&self, args: &[&str]) -> Envelope {
        let (env, code) = self.umx(args);
        assert_eq!(code, 0, "umx {args:?}: {}", env.to_json());
        assert!(env.errors.is_empty(), "umx {args:?}: {}", env.to_json());
        env
    }

    /// Starts `umx daemon start` in the foreground and waits for its ready line.
    fn start(&mut self) -> Envelope {
        let mut child = self
            .command(&["daemon", "start"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sent, got) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = sent.send(line);
        });
        let line = got
            .recv_timeout(Duration::from_secs(120))
            .expect("the daemon's ready line");
        self.daemon = Some(child);
        let env = Envelope::from_json(line.as_bytes())
            .unwrap_or_else(|e| panic!("ready line {line:?}: {e}"));
        assert!(env.errors.is_empty(), "daemon start: {}", env.to_json());
        env
    }

    fn add(&self, title: &str) -> String {
        let env = self.ok(&["node", "add", "--type", "problem", "--title", title]);
        env.data["node"]["id"].as_str().unwrap().to_owned()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = self.command(&["daemon", "stop"]).output();
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn a_graph_is_written_read_checked_and_survives_a_restart() {
    let mut home = Home::new("smoke");
    let ready = home.start();
    let pid = ready.data["pid"].as_u64();
    let status = home.ok(&["daemon", "status"]);
    assert_eq!(status.data["pid"].as_u64(), pid);

    let folder = home.path.join("g");
    home.ok(&["graph", "new", folder.to_str().unwrap(), "--alias", "demo"]);
    let a = home.add("First problem");
    let b = home.add("Second problem");
    home.ok(&["edge", "add", &a, "blocks", &b]);

    let blocks = "MATCH (a)-[:blocks]->(b) RETURN a.title AS from_title, b.title AS to_title";
    let rows = home.ok(&["query", blocks, "--graph", "demo"]);
    let found = |env: &Envelope| {
        let rows = env.data["rows"].as_array().map_or(0, Vec::len);
        let text = env.data["rows"].to_string();
        rows == 1 && text.contains("First problem") && text.contains("Second problem")
    };
    assert!(found(&rows), "{}", rows.to_json());
    home.ok(&["check", "--graph", "demo"]);
    assert!(folder.join("nodes.jsonl").is_file() && folder.join("edges.jsonl").is_file());
    let nodes = std::fs::read_to_string(folder.join("nodes.jsonl")).unwrap();
    assert!(nodes.contains("First problem") && nodes.contains("Second problem"));

    // In place: the daemon starts its binary again (a new process on Windows) and loads the graph back.
    let restarted = home.ok(&["daemon", "restart"]);
    assert_eq!(
        restarted.data["how"].as_str(),
        Some("in_place"),
        "{}",
        restarted.to_json()
    );
    let after = home.ok(&["query", blocks, "--graph", "demo"]);
    assert!(found(&after), "{}", after.to_json());

    home.ok(&["daemon", "stop"]);
    // The stop is asked for; the daemon exits once its writer has drained.
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (down, _) = home.umx(&["daemon", "status"]);
        if down.data["running"].as_bool() == Some(false) {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "still running: {}",
            down.to_json()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn doctor_runs_with_the_daemon_down_and_up() {
    let mut home = Home::new("doctor");
    let (down, _) = home.umx(&["doctor"]);
    assert!(
        down.to_json().contains("doctor_daemon_down"),
        "{}",
        down.to_json()
    );
    home.start();
    let (up, _) = home.umx(&["doctor"]);
    assert!(
        !up.to_json().contains("doctor_daemon_down"),
        "{}",
        up.to_json()
    );
}

#[test]
fn the_run_key_service_installs_and_uninstalls_in_its_sandbox_key() {
    let home = Home::new("service");
    // A tool override with a home that is not the default one: the sandbox key, which nothing runs at login.
    let sandbox = [("UMX_SERVICE_TOOL", "sandbox")];
    let _ = home.umx_with(&["daemon", "uninstall"], &sandbox);
    let installed = home.umx_with(&["daemon", "install"], &sandbox).0;
    assert!(installed.errors.is_empty(), "{}", installed.to_json());
    let (service, code) = home.umx_with(&["daemon", "service"], &sandbox);
    assert_eq!(code, 0, "{}", service.to_json());
    let s = &service.data["service"];
    assert_eq!(
        s["installed"].as_bool(),
        Some(true),
        "{}",
        service.to_json()
    );
    assert_eq!(s["adapter"].as_str(), Some("run-key.service-manager"));
    let program = Path::new(s["program"].as_str().unwrap());
    assert_eq!(
        program.file_name().and_then(|n| n.to_str()),
        Some("umx.exe")
    );
    assert!(!s["program"].as_str().unwrap().starts_with(r"\\?\"));
    let removed = home.umx_with(&["daemon", "uninstall"], &sandbox).0;
    assert!(removed.errors.is_empty(), "{}", removed.to_json());
    let (gone, _) = home.umx_with(&["daemon", "service"], &sandbox);
    assert_eq!(
        gone.data["service"]["installed"].as_bool(),
        Some(false),
        "{}",
        gone.to_json()
    );
}
