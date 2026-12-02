//! launchd.service-manager (macOS) and systemd.service-manager (Linux): the umx daemon as a per-user service
//! (req-86). Each writes one file it owns (a launchd agent plist or a systemd user unit) and drives the service
//! manager with fixed argv and no shell. Compose chooses the tool: `/bin/launchctl`, `/usr/bin/systemctl` (else
//! `/bin/systemctl`), or `UMX_SERVICE_TOOL`. It is never run through a shell, its stderr is discarded and it is
//! stopped after [`TOOL_TIMEOUT`]. A tool failure is [`ServiceError::Failed`] and stops the change: only launchctl's
//! documented "no such service" result counts as not loaded. Nothing here needs root.
//!
//! run-key.service-manager (Windows, ruling 6): the login start is a value in the user's HKCU Run key, and the
//! daemon runs detached (no console window) in a named Job Object, which gives its pid and stops it. No admin.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use umx_core::ports::{ServiceError, ServiceManager, ServiceSpec, ServiceState, unit_safe};

/// `launchctl print`'s exit when the domain has no such service (measured on macOS 2026-11-10: 113; a bad domain
/// gives 112, which is a failure, not absence).
pub const LAUNCHCTL_NO_SUCH_SERVICE: i32 = 113;

/// How long one launchctl or systemctl call may take.
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(10);

/// The bound [`run`] holds a tool to: [`TOOL_TIMEOUT`], except in this crate's unit tests. Their stub tools are
/// shell scripts that a gate runs niced (cargo-slot) on a loaded machine, where one once took more than 10 s to finish
/// a `cp` (F79). No unit test waits for the bound itself, so a longer one only lets a slow stub finish.
#[cfg(not(test))]
const RUN_TIMEOUT: Duration = TOOL_TIMEOUT;
#[cfg(test)]
const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// One tool call's exit and stdout.
struct Ran {
    ok: bool,
    code: Option<i32>,
    stdout: String,
}

fn run(tool: &str, args: &[&str], timeout: Duration) -> Result<Ran, ServiceError> {
    let step = || format!("{tool} {}", args.first().copied().unwrap_or(""));
    let mut command = Command::new(tool);
    command.args(args);
    let ran =
        crate::tool::run(command, Instant::now() + timeout, None).map_err(
            |failed| match failed {
                crate::tool::Failed::Spawn(ErrorKind::NotFound) => {
                    ServiceError::Failed(format!("{tool} not found"))
                }
                crate::tool::Failed::Spawn(kind) => {
                    ServiceError::Failed(format!("{} could not start ({kind:?})", step()))
                }
                crate::tool::Failed::Timeout => ServiceError::Failed(format!(
                    "{} did not finish within {}s",
                    step(),
                    timeout.as_secs()
                )),
                _ => ServiceError::Failed(format!("{} could not complete", step())),
            },
        )?;
    Ok(Ran {
        ok: ran.status.success(),
        code: ran.status.code(),
        stdout: String::from_utf8_lossy(&ran.stdout).into_owned(),
    })
}

/// Runs a step that must succeed.
fn must(tool: &str, args: &[&str], timeout: Duration) -> Result<Ran, ServiceError> {
    let ran = run(tool, args, timeout)?;
    if ran.ok {
        Ok(ran)
    } else {
        Err(ServiceError::Failed(format!(
            "{tool} {} exited with {}",
            args[0],
            ran.code.map_or("a signal".to_string(), |c| c.to_string())
        )))
    }
}

fn check_paths(spec: &ServiceSpec) -> Result<(), ServiceError> {
    for path in [&spec.program, &spec.home, &spec.log] {
        if !unit_safe(path) {
            return Err(ServiceError::BadPath(path.clone()));
        }
    }
    if let Some(dir) = spec
        .path
        .iter()
        .flat_map(|p| p.split(':'))
        .find(|d| !unit_safe(d))
    {
        return Err(ServiceError::BadPath(dir.to_owned()));
    }
    Ok(())
}

/// Writes `text` to `path` through a temp file and a rename, mode 0644 (launchd refuses a group- or
/// world-writable plist). Creates the folder if needed.
fn write_unit(path: &Path, text: &str) -> Result<(), ServiceError> {
    let failed = |what: &str, e: std::io::Error| {
        ServiceError::Failed(format!("{what} {} ({:?})", path.display(), e.kind()))
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| failed("create the folder of", e))?;
    }
    let tmp = path.with_extension("umx-tmp");
    fs::write(&tmp, text).map_err(|e| failed("write", e))?;
    #[cfg(unix)]
    let mode = fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o644));
    #[cfg(windows)]
    let mode = Ok(());
    mode.and_then(|()| fs::rename(&tmp, path)).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        failed("write", e)
    })
}

fn read_unit(path: &Path) -> Result<Option<String>, ServiceError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ServiceError::Failed(format!(
            "read {} ({:?})",
            path.display(),
            e.kind()
        ))),
    }
}

fn remove_unit(path: &Path) -> Result<(), ServiceError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ServiceError::Failed(format!(
            "remove {} ({:?})",
            path.display(),
            e.kind()
        ))),
    }
}

/// `Conflict` when an installed unit runs another program or home (or cannot be read back).
fn same_or_conflict(found: Option<ServiceSpec>, spec: &ServiceSpec) -> Result<(), ServiceError> {
    match found {
        Some(f) if f.program == spec.program && f.home == spec.home => Ok(()),
        found => Err(ServiceError::Conflict { found }),
    }
}

/// launchd.service-manager: `~/Library/LaunchAgents/dev.umx.daemon.plist`, loaded into the user's GUI domain.
pub struct Launchd {
    agents: PathBuf,
    tool: String,
    uid: u32,
    label: &'static str,
    timeout: Duration,
}

impl Launchd {
    /// The label: one per user.
    pub const LABEL: &'static str = "dev.umx.daemon";
    /// The label when the tool is overridden away from the default home, so an override never rewrites the real
    /// agent.
    pub const SANDBOX_LABEL: &'static str = "dev.umx.daemon.sandbox";

    /// `agents` is the LaunchAgents folder, `tool` the launchctl to run, `uid` the user whose GUI domain it is.
    pub fn new(agents: PathBuf, tool: impl Into<String>, uid: u32, label: &'static str) -> Launchd {
        Launchd {
            agents,
            tool: tool.into(),
            uid,
            label,
            timeout: RUN_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn plist_path(&self) -> PathBuf {
        self.agents.join(format!("{}.plist", self.label))
    }

    fn target(&self) -> String {
        format!("gui/{}/{}", self.uid, self.label)
    }

    /// The service's pid while launchd has it loaded, from `launchctl print`; `None` inside when it is not running.
    /// `None` only for launchctl's "no such service" exit; any other failure is `Failed`, so a broken tool is never
    /// read as "not loaded" (and uninstall never removes the plist of a service it could not boot out).
    fn loaded(&self) -> Result<Option<Option<u32>>, ServiceError> {
        let ran = run(&self.tool, &["print", &self.target()], self.timeout)?;
        match (ran.ok, ran.code) {
            (true, _) => {}
            (false, Some(LAUNCHCTL_NO_SUCH_SERVICE)) => return Ok(None),
            (false, code) => {
                return Err(ServiceError::Failed(format!(
                    "{} print exited with {}",
                    self.tool,
                    code.map_or("a signal".to_string(), |c| c.to_string())
                )));
            }
        }
        let pid = ran.stdout.lines().find_map(|l| {
            l.trim()
                .strip_prefix("pid = ")
                .and_then(|p| p.trim().parse().ok())
        });
        Ok(Some(pid))
    }
}

/// The agent plist: runs `<program> daemon start --service` at login (RunAtLoad), again after a crash but not after
/// a clean `umx daemon stop` (KeepAlive SuccessfulExit false), with UMX_HOME and PATH set and output appended to the
/// log. ProcessType is Standard: Background throttles the daemon's CPU and disk I/O, which made a start take minutes
/// and hosted embedder sign-ins time out.
pub fn plist(label: &str, spec: &ServiceSpec) -> String {
    let x = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by `umx daemon install`; removed by `umx daemon uninstall`. -->
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
		<string>daemon</string>
		<string>start</string>
		<string>--service</string>
	</array>
	<key>EnvironmentVariables</key>
	<dict>
		<key>UMX_HOME</key>
		<string>{home}</string>{path}
	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>2</integer>
	<key>ProcessType</key>
	<string>Standard</string>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        program = x(&spec.program),
        home = x(&spec.home),
        log = x(&spec.log),
        path = spec.path.as_deref().map_or_else(String::new, |p| format!(
            "\n\t\t<key>PATH</key>\n\t\t<string>{}</string>",
            x(p)
        )),
    )
}

/// Reads back what [`plist`] wrote: the first ProgramArguments string, UMX_HOME, PATH, StandardOutPath, and whether
/// ProcessType is Background (as umx once wrote).
fn plist_spec(text: &str) -> Option<ServiceSpec> {
    let unx = |s: &str| {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    };
    let after = |key: &str| -> Option<String> {
        let rest = &text[text.find(&format!("<key>{key}</key>"))?..];
        let start = rest.find("<string>")? + "<string>".len();
        let end = start + rest[start..].find("</string>")?;
        Some(unx(&rest[start..end]))
    };
    Some(ServiceSpec {
        program: after("ProgramArguments")?,
        home: after("UMX_HOME")?,
        log: after("StandardOutPath")?,
        path: after("PATH"),
        background: after("ProcessType").as_deref() == Some("Background"),
    })
}

impl ServiceManager for Launchd {
    fn adapter_id(&self) -> &'static str {
        "launchd.service-manager"
    }

    fn status(&self) -> Result<ServiceState, ServiceError> {
        let Some(text) = read_unit(&self.plist_path())? else {
            return Ok(ServiceState::NotInstalled);
        };
        let loaded = self.loaded()?;
        Ok(ServiceState::Installed {
            spec: plist_spec(&text),
            loaded: loaded.is_some(),
            pid: loaded.flatten(),
        })
    }

    fn install(&self, spec: &ServiceSpec) -> Result<(), ServiceError> {
        check_paths(spec)?;
        if let Some(text) = read_unit(&self.plist_path())? {
            same_or_conflict(plist_spec(&text), spec)?;
        }
        // Inspect before writing: a failing launchctl leaves the plist as it was (review F42).
        let loaded = self.loaded()?;
        write_unit(&self.plist_path(), &plist(self.label, spec))?;
        // A loaded agent keeps its old definition: unload it so bootstrap reads the new one and starts the new build.
        if loaded.is_some() {
            must(&self.tool, &["bootout", &self.target()], self.timeout)?;
        }
        let domain = format!("gui/{}", self.uid);
        let plist = self.plist_path().display().to_string();
        must(&self.tool, &["bootstrap", &domain, &plist], self.timeout).map(drop)
    }

    fn uninstall(&self) -> Result<(), ServiceError> {
        if self.loaded()?.is_some() {
            must(&self.tool, &["bootout", &self.target()], self.timeout)?;
        }
        remove_unit(&self.plist_path())
    }

    fn restart(&self) -> Result<(), ServiceError> {
        if self.loaded()?.is_none() {
            return Err(ServiceError::Failed(
                "the umx agent is not loaded".to_string(),
            ));
        }
        must(
            &self.tool,
            &["kickstart", "-k", &self.target()],
            self.timeout,
        )
        .map(drop)
    }
}

/// systemd.service-manager: `~/.config/systemd/user/umx.service`, enabled in the user's systemd.
pub struct Systemd {
    units: PathBuf,
    tool: String,
    unit: &'static str,
    timeout: Duration,
}

impl Systemd {
    /// The unit: one per user.
    pub const UNIT: &'static str = "umx.service";
    /// The unit when the tool is overridden away from the default home (see [`Launchd::SANDBOX_LABEL`]).
    pub const SANDBOX_UNIT: &'static str = "umx-sandbox.service";

    /// `units` is the user unit folder (`$XDG_CONFIG_HOME/systemd/user`), `tool` the systemctl to run.
    pub fn new(units: PathBuf, tool: impl Into<String>, unit: &'static str) -> Systemd {
        Systemd {
            units,
            tool: tool.into(),
            unit,
            timeout: RUN_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn unit_path(&self) -> PathBuf {
        self.units.join(self.unit)
    }

    fn systemctl(&self, args: &[&str]) -> Result<Ran, ServiceError> {
        let mut all = vec!["--user"];
        all.extend_from_slice(args);
        must(&self.tool, &all, self.timeout)
    }

    /// (enabled, pid while active), from `systemctl --user show`.
    fn state(&self) -> Result<(bool, Option<u32>), ServiceError> {
        let ran = self.systemctl(&[
            "show",
            self.unit,
            "--property=UnitFileState,ActiveState,MainPID",
        ])?;
        let value = |key: &str| {
            ran.stdout
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix('=').map(str::to_owned))
        };
        let enabled = value("UnitFileState").as_deref() == Some("enabled");
        let active = value("ActiveState").as_deref() == Some("active");
        let pid = value("MainPID")
            .and_then(|p| p.parse().ok())
            .filter(|p| active && *p > 0);
        Ok((enabled, pid))
    }
}

/// The user unit: runs `<program> daemon start --service`, again after a failure but not after a clean `umx daemon
/// stop` (Restart=on-failure), started at login (WantedBy=default.target), output appended to the log.
pub fn unit(spec: &ServiceSpec) -> String {
    format!(
        "# Written by `umx daemon install`; removed by `umx daemon uninstall`.
[Unit]
Description=umx daemon

[Service]
ExecStart=\"{program}\" daemon start --service
Environment=\"UMX_HOME={home}\"{path}
Restart=on-failure
RestartSec=2
StandardOutput=append:{log}
StandardError=append:{log}

[Install]
WantedBy=default.target
",
        program = spec.program,
        home = spec.home,
        log = spec.log,
        path = spec
            .path
            .as_deref()
            .map_or_else(String::new, |p| format!("\nEnvironment=\"PATH={p}\"")),
    )
}

/// Reads back what [`unit`] wrote.
fn unit_spec(text: &str) -> Option<ServiceSpec> {
    let line = |prefix: &str| text.lines().find_map(|l| l.strip_prefix(prefix));
    Some(ServiceSpec {
        program: line("ExecStart=\"")?.split('"').next()?.to_owned(),
        home: line("Environment=\"UMX_HOME=")?
            .strip_suffix('"')?
            .to_owned(),
        log: line("StandardOutput=append:")?.to_owned(),
        path: line("Environment=\"PATH=")
            .and_then(|p| p.strip_suffix('"'))
            .map(str::to_owned),
        // systemd's throttle: an idle CPU or I/O scheduling class, which umx never writes.
        background: text.lines().any(|l| {
            matches!(
                l.trim(),
                "CPUSchedulingPolicy=idle" | "IOSchedulingClass=idle" | "IOSchedulingClass=3"
            )
        }),
    })
}

impl ServiceManager for Systemd {
    fn adapter_id(&self) -> &'static str {
        "systemd.service-manager"
    }

    fn status(&self) -> Result<ServiceState, ServiceError> {
        let Some(text) = read_unit(&self.unit_path())? else {
            return Ok(ServiceState::NotInstalled);
        };
        let (loaded, pid) = self.state()?;
        Ok(ServiceState::Installed {
            spec: unit_spec(&text),
            loaded,
            pid,
        })
    }

    fn install(&self, spec: &ServiceSpec) -> Result<(), ServiceError> {
        check_paths(spec)?;
        if let Some(text) = read_unit(&self.unit_path())? {
            same_or_conflict(unit_spec(&text), spec)?;
        }
        // Inspect before writing: a failing systemctl leaves the unit as it was (review F42).
        self.state()?;
        write_unit(&self.unit_path(), &unit(spec))?;
        self.systemctl(&["daemon-reload"])?;
        self.systemctl(&["enable", self.unit])?;
        // restart starts it if it is stopped, and runs the new build if it was running.
        self.systemctl(&["restart", self.unit]).map(drop)
    }

    fn uninstall(&self) -> Result<(), ServiceError> {
        if read_unit(&self.unit_path())?.is_none() {
            return Ok(());
        }
        self.systemctl(&["disable", "--now", self.unit])?;
        remove_unit(&self.unit_path())?;
        self.systemctl(&["daemon-reload"]).map(drop)
    }

    fn restart(&self) -> Result<(), ServiceError> {
        if !self.state()?.0 {
            return Err(ServiceError::Failed(
                "the umx unit is not enabled".to_string(),
            ));
        }
        self.systemctl(&["restart", self.unit]).map(drop)
    }
}

#[cfg(all(test, unix))] // stub launchctl and systemctl are shell scripts; run_key_tests covers Windows
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh folder with a stub tool in it; the stub records each argv line in `argv` and keeps its state in
    /// files beside it. Never the real launchctl or systemctl.
    fn sandbox(stub: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "umx-svc-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        let tool = dir.join("bin/tool");
        fs::write(&tool, stub).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    const LAUNCHCTL: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "$*" >> "$d/argv"
case "$1" in
  bootstrap) [ -e "$d/loaded" ] && exit 5; cp "$3" "$d/loaded"; exit 0 ;;
  bootout) [ -e "$d/loaded" ] || exit 3; rm -f "$d/loaded"; exit 0 ;;
  print) [ -e "$d/inspectfail" ] && exit 1; [ -e "$d/loaded" ] || exit 113; printf '%s = {\n\tstate = running\n\tpid = 4242\n}\n' "$2"; exit 0 ;;
  kickstart) [ -e "$d/loaded" ] || exit 113; exit 0 ;;
esac
exit 64
"#;

    const SYSTEMCTL: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "$*" >> "$d/argv"
[ "$1" = "--user" ] || exit 64
shift
case "$1" in
  daemon-reload) exit 0 ;;
  enable) touch "$d/enabled"; exit 0 ;;
  disable) rm -f "$d/enabled" "$d/active"; exit 0 ;;
  restart) [ -e "$d/enabled" ] || exit 5; touch "$d/active"; exit 0 ;;
  show)
    [ -e "$d/inspectfail" ] && exit 1
    if [ -e "$d/enabled" ]; then echo UnitFileState=enabled; else echo UnitFileState=disabled; fi
    if [ -e "$d/active" ]; then printf 'ActiveState=active\nMainPID=4242\n'; else printf 'ActiveState=inactive\nMainPID=0\n'; fi
    exit 0 ;;
esac
exit 64
"#;

    fn launchd() -> Launchd {
        let dir = sandbox(LAUNCHCTL);
        Launchd::new(
            dir.join("LaunchAgents"),
            dir.join("bin/tool").display().to_string(),
            501,
            Launchd::LABEL,
        )
    }

    fn systemd() -> Systemd {
        let dir = sandbox(SYSTEMCTL);
        Systemd::new(
            dir.join("systemd/user"),
            dir.join("bin/tool").display().to_string(),
            Systemd::UNIT,
        )
    }

    fn argv(dir: &Path) -> Vec<String> {
        fs::read_to_string(dir.join("bin/argv"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    mod launchd_contract {
        use super::*;
        umx_contracts::service_manager_contract!(
            launchd;
            sm_c1_fresh_is_not_installed(),
            sm_c2_install_is_read_back_and_loaded(),
            sm_c3_installing_the_same_spec_again_is_an_upgrade(),
            sm_c4_another_program_or_home_is_a_conflict_and_changes_nothing(),
            sm_c5_uninstall_leaves_nothing_and_can_repeat(),
            sm_c6_an_unsafe_path_is_refused_and_changes_nothing(),
            sm_c7_restart_needs_an_installed_service(),
        );
    }

    mod systemd_contract {
        use super::*;
        umx_contracts::service_manager_contract!(
            systemd;
            sm_c1_fresh_is_not_installed(),
            sm_c2_install_is_read_back_and_loaded(),
            sm_c3_installing_the_same_spec_again_is_an_upgrade(),
            sm_c4_another_program_or_home_is_a_conflict_and_changes_nothing(),
            sm_c5_uninstall_leaves_nothing_and_can_repeat(),
            sm_c6_an_unsafe_path_is_refused_and_changes_nothing(),
            sm_c7_restart_needs_an_installed_service(),
        );
    }

    fn spec() -> ServiceSpec {
        umx_contracts::service_manager::spec()
    }

    #[test]
    fn the_plist_is_exactly_this() {
        let s = ServiceSpec {
            program: "/Users/jo/.cargo/bin/umx".into(),
            home: "/Users/jo/.umx".into(),
            log: "/Users/jo/.umx/daemon.log".into(),
            path: Some("/opt/homebrew/bin:/usr/bin:/bin".into()),
            background: false,
        };
        assert_eq!(
            plist(Launchd::LABEL, &s),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by `umx daemon install`; removed by `umx daemon uninstall`. -->
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>dev.umx.daemon</string>
	<key>ProgramArguments</key>
	<array>
		<string>/Users/jo/.cargo/bin/umx</string>
		<string>daemon</string>
		<string>start</string>
		<string>--service</string>
	</array>
	<key>EnvironmentVariables</key>
	<dict>
		<key>UMX_HOME</key>
		<string>/Users/jo/.umx</string>
		<key>PATH</key>
		<string>/opt/homebrew/bin:/usr/bin:/bin</string>
	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>2</integer>
	<key>ProcessType</key>
	<string>Standard</string>
	<key>StandardOutPath</key>
	<string>/Users/jo/.umx/daemon.log</string>
	<key>StandardErrorPath</key>
	<string>/Users/jo/.umx/daemon.log</string>
</dict>
</plist>
"#
        );
        let mut odd = s.clone();
        odd.program = "/a&b <c>/umx".into();
        assert!(plist(Launchd::LABEL, &odd).contains("<string>/a&amp;b &lt;c&gt;/umx</string>"));
        assert_eq!(plist_spec(&plist(Launchd::LABEL, &odd)), Some(odd));
        // A plist written before PATH: no PATH read back, and the Background it asked for is flagged.
        let old = plist(Launchd::LABEL, &s)
            .replace(
                "\t\t<key>PATH</key>\n\t\t<string>/opt/homebrew/bin:/usr/bin:/bin</string>\n",
                "",
            )
            .replace("<string>Standard</string>", "<string>Background</string>");
        let read = plist_spec(&old).unwrap();
        assert_eq!((read.path, read.background), (None, true));
    }

    #[test]
    fn the_unit_is_exactly_this() {
        let s = ServiceSpec {
            program: "/home/jo/.cargo/bin/umx".into(),
            home: "/home/jo/.umx".into(),
            log: "/home/jo/.umx/daemon.log".into(),
            path: Some("/home/jo/.local/bin:/usr/bin:/bin".into()),
            background: false,
        };
        assert_eq!(
            unit(&s),
            "# Written by `umx daemon install`; removed by `umx daemon uninstall`.
[Unit]
Description=umx daemon

[Service]
ExecStart=\"/home/jo/.cargo/bin/umx\" daemon start --service
Environment=\"UMX_HOME=/home/jo/.umx\"
Environment=\"PATH=/home/jo/.local/bin:/usr/bin:/bin\"
Restart=on-failure
RestartSec=2
StandardOutput=append:/home/jo/.umx/daemon.log
StandardError=append:/home/jo/.umx/daemon.log

[Install]
WantedBy=default.target
"
        );
        assert_eq!(unit_spec(&unit(&s)), Some(s.clone()));
        let idle = unit(&s).replace(
            "Restart=on-failure",
            "IOSchedulingClass=idle\nRestart=on-failure",
        );
        assert!(unit_spec(&idle).unwrap().background);
    }

    #[test]
    fn launchd_runs_exactly_these_commands() {
        let port = launchd();
        let dir = port.agents.parent().unwrap().to_path_buf();
        port.install(&spec()).unwrap();
        port.install(&spec()).unwrap();
        port.restart().unwrap();
        port.uninstall().unwrap();
        let plist = dir
            .join("LaunchAgents/dev.umx.daemon.plist")
            .display()
            .to_string();
        assert_eq!(
            argv(&dir),
            [
                "print gui/501/dev.umx.daemon".to_string(),
                format!("bootstrap gui/501 {plist}"),
                "print gui/501/dev.umx.daemon".to_string(),
                "bootout gui/501/dev.umx.daemon".to_string(),
                format!("bootstrap gui/501 {plist}"),
                "print gui/501/dev.umx.daemon".to_string(),
                "kickstart -k gui/501/dev.umx.daemon".to_string(),
                "print gui/501/dev.umx.daemon".to_string(),
                "bootout gui/501/dev.umx.daemon".to_string(),
            ]
        );
        assert!(!dir.join("LaunchAgents/dev.umx.daemon.plist").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn systemd_runs_exactly_these_commands() {
        let port = systemd();
        let dir = port.units.parent().unwrap().parent().unwrap().to_path_buf();
        port.install(&spec()).unwrap();
        port.uninstall().unwrap();
        assert_eq!(
            argv(&dir),
            [
                "--user show umx.service --property=UnitFileState,ActiveState,MainPID",
                "--user daemon-reload",
                "--user enable umx.service",
                "--user restart umx.service",
                "--user disable --now umx.service",
                "--user daemon-reload",
            ]
        );
        assert!(!dir.join("systemd/user/umx.service").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    /// Review B2: a tool that fails to inspect is a failure, never "not loaded", and uninstall then changes nothing.
    #[test]
    fn a_failing_inspection_is_a_failure_and_uninstall_changes_nothing() {
        let port = launchd();
        let dir = port.agents.parent().unwrap().to_path_buf();
        port.install(&spec()).unwrap();
        fs::write(dir.join("bin/inspectfail"), "").unwrap();
        assert!(matches!(port.status(), Err(ServiceError::Failed(_))));
        assert!(matches!(port.uninstall(), Err(ServiceError::Failed(_))));
        assert!(port.plist_path().exists(), "the plist stays");
        assert!(dir.join("bin/loaded").exists(), "still loaded");
        assert!(matches!(
            port.install(&spec()),
            Err(ServiceError::Failed(_))
        ));

        let port = systemd();
        let dir = port.units.parent().unwrap().parent().unwrap().to_path_buf();
        port.install(&spec()).unwrap();
        fs::write(dir.join("bin/inspectfail"), "").unwrap();
        assert!(matches!(port.status(), Err(ServiceError::Failed(_))));
        assert!(matches!(port.restart(), Err(ServiceError::Failed(_))));
        assert!(port.unit_path().exists(), "the unit stays");
    }

    /// Review F42: install inspects before it writes, so a failing tool leaves a valid but hand-formatted service file
    /// byte for byte as it was.
    #[test]
    fn a_failing_install_leaves_the_service_file_untouched() {
        let port = launchd();
        let dir = port.agents.parent().unwrap().to_path_buf();
        port.install(&spec()).unwrap();
        // Same program and home, so not a conflict, but not the bytes install would write.
        let hand = plist(Launchd::LABEL, &spec()).replace("\t", "    ");
        fs::write(port.plist_path(), &hand).unwrap();
        fs::write(dir.join("bin/inspectfail"), "").unwrap();
        assert!(matches!(
            port.install(&spec()),
            Err(ServiceError::Failed(_))
        ));
        assert_eq!(fs::read_to_string(port.plist_path()).unwrap(), hand);

        let port = systemd();
        let dir = port.units.parent().unwrap().parent().unwrap().to_path_buf();
        port.install(&spec()).unwrap();
        let hand = format!("# mine\n{}", unit(&spec()));
        fs::write(port.unit_path(), &hand).unwrap();
        fs::write(dir.join("bin/inspectfail"), "").unwrap();
        assert!(matches!(
            port.install(&spec()),
            Err(ServiceError::Failed(_))
        ));
        assert_eq!(fs::read_to_string(port.unit_path()).unwrap(), hand);
    }

    /// Review B1: a service file umx cannot read back is installed with no spec (doctor calls it unreadable), and
    /// install refuses to overwrite it.
    #[test]
    fn an_unparseable_service_file_has_no_spec_and_is_not_overwritten() {
        let port = launchd();
        port.install(&spec()).unwrap();
        fs::write(port.plist_path(), "this is not a plist\n").unwrap();
        assert!(matches!(
            port.status(),
            Ok(ServiceState::Installed { spec: None, .. })
        ));
        assert!(matches!(
            port.install(&spec()),
            Err(ServiceError::Conflict { found: None })
        ));
        assert_eq!(
            fs::read_to_string(port.plist_path()).unwrap(),
            "this is not a plist\n"
        );

        let port = systemd();
        port.install(&spec()).unwrap();
        fs::write(port.unit_path(), "[Service]\nExecStart=/bin/true\n").unwrap();
        assert!(matches!(
            port.status(),
            Ok(ServiceState::Installed { spec: None, .. })
        ));
        assert!(matches!(
            port.install(&spec()),
            Err(ServiceError::Conflict { found: None })
        ));
    }

    #[test]
    fn the_plist_is_not_writable_by_others() {
        let port = launchd();
        port.install(&spec()).unwrap();
        let mode = fs::metadata(port.plist_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    /// F47: Linux refuses to exec a file that some process holds open for writing (ETXTBSY), as a test thread's
    /// fork briefly does right after another thread wrote a stub. The tool still starts once the handle is gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_tool_file_still_held_for_writing_starts_once_released() {
        let dir = sandbox(LAUNCHCTL);
        let tool = dir.join("bin/tool");
        let held = fs::OpenOptions::new().append(true).open(&tool).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(held);
        });
        let ran = run(tool.to_str().unwrap(), &["print", "gui/501/x"], RUN_TIMEOUT).unwrap();
        assert_eq!(ran.code, Some(113));
        release.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_tool_is_a_failure_that_names_it() {
        let port = Launchd::new(
            std::env::temp_dir().join("umx-none"),
            "/nonexistent/launchctl",
            501,
            Launchd::LABEL,
        );
        match port.restart() {
            Err(ServiceError::Failed(m)) => assert!(m.contains("not found"), "{m}"),
            other => panic!("{other:?}"),
        }
    }
}

#[cfg(windows)]
pub use run_key::RunKey;

#[cfg(windows)]
mod run_key {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use umx_core::ports::{ServiceError, ServiceManager, ServiceSpec, ServiceState};
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW,
    };

    use crate::sys::Job;

    /// run-key.service-manager: `HKCU\<key>` value `umx` holds `"<program>" daemon start --service`, which Windows
    /// runs at every login. That start finds no daemon in the job and starts one detached (see
    /// [`RunKey::restart`]). A Run key cannot set environment variables, so the service runs the default UMX_HOME
    /// (`%USERPROFILE%\.umx`) only. Crash restarts are not offered (launchd's KeepAlive has no Run key equivalent):
    /// the next login, `umx daemon install` or `umx daemon restart` starts it again.
    pub struct RunKey {
        key: String,
        home: PathBuf,
        sandbox: bool,
    }

    impl RunKey {
        /// The key Windows runs at login.
        pub const KEY: &'static str = r"Software\Microsoft\Windows\CurrentVersion\Run";
        /// The key when the tool is overridden away from the default home (tests): nothing runs it, and the adapter
        /// starts and stops no process, as a stub launchctl starts none.
        pub const SANDBOX_KEY: &'static str = r"Software\umx-sandbox\Run";
        const VALUE: &'static str = "umx";

        /// `home` is the UMX_HOME the service runs: the default one, or a test's own with `sandbox`.
        pub fn new(home: PathBuf, sandbox: bool) -> RunKey {
            let key = if sandbox {
                Self::SANDBOX_KEY
            } else {
                Self::KEY
            };
            RunKey {
                key: key.to_owned(),
                home,
                sandbox,
            }
        }

        /// A sandbox under its own key (`HKCU\<key>`), so tests run side by side. Starts and stops nothing.
        pub fn sandbox_at(home: PathBuf, key: String) -> RunKey {
            RunKey {
                key,
                home,
                sandbox: true,
            }
        }

        /// The job the service's daemon runs in, named from its home so two homes never share one.
        fn job_name(&self) -> String {
            job_name(&self.home)
        }

        fn command(program: &str) -> String {
            format!("\"{program}\" daemon start --service")
        }

        /// The home as `umx daemon install` names it: canonical, long names, no `\\?\` prefix.
        fn home_text(&self) -> Option<String> {
            let home = fs::canonicalize(&self.home).unwrap_or_else(|_| self.home.clone());
            let text = home.to_str()?;
            Some(text.strip_prefix(r"\\?\").unwrap_or(text).to_owned())
        }

        fn spec_of(&self, value: &str) -> Option<ServiceSpec> {
            let program = value.strip_prefix('"')?.split('"').next()?.to_owned();
            let home = self.home_text()?;
            Some(ServiceSpec {
                program,
                log: self.home.join("daemon.log").to_str()?.to_owned(),
                home,
                path: None,
                background: false,
            })
        }

        /// The running daemon's pid: the first process in the service's job.
        fn pid(&self) -> Result<Option<u32>, ServiceError> {
            match Job::open(&self.job_name()) {
                Ok(None) => Ok(None),
                Ok(Some(job)) => Ok(job
                    .processes()
                    .map_err(failed("read the umx job"))?
                    .first()
                    .copied()),
                Err(e) => Err(failed("open the umx job")(e)),
            }
        }

        fn stop(&self) -> Result<(), ServiceError> {
            if let Some(job) = Job::open(&self.job_name()).map_err(failed("open the umx job"))? {
                job.terminate().map_err(failed("stop the umx job"))?;
            }
            Ok(())
        }
    }

    fn failed(what: &'static str) -> impl Fn(std::io::Error) -> ServiceError {
        move |e| ServiceError::Failed(format!("{what} ({:?})", e.kind()))
    }

    /// `Local\umx-daemon-<FNV-1a of the lower-cased home>`: one per home and session.
    pub fn job_name(home: &Path) -> String {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in home.to_string_lossy().to_lowercase().bytes() {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        format!(r"Local\umx-daemon-{hash:016x}")
    }

    /// A path the Run value can carry: absolute, with no quote or control character.
    fn run_key_safe(path: &str) -> bool {
        Path::new(path).is_absolute() && !path.chars().any(|c| c.is_control() || c == '"')
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// An open registry key, closed on drop.
    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the key is open and closed only here.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn reg_error(what: &str, code: u32) -> ServiceError {
        ServiceError::Failed(format!("{what} (Windows error {code})"))
    }

    impl Key {
        /// None when the key does not exist.
        fn open(path: &str) -> Result<Option<Key>, ServiceError> {
            let path = wide(path);
            let mut key: HKEY = std::ptr::null_mut();
            // SAFETY: the path is NUL-terminated and outlives the call; `key` is written on success.
            let rc = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    KEY_QUERY_VALUE | KEY_SET_VALUE,
                    &mut key,
                )
            };
            match rc {
                ERROR_SUCCESS => Ok(Some(Key(key))),
                ERROR_FILE_NOT_FOUND => Ok(None),
                rc => Err(reg_error("open the Run key", rc)),
            }
        }

        fn create(path: &str) -> Result<Key, ServiceError> {
            let path = wide(path);
            let mut key: HKEY = std::ptr::null_mut();
            // SAFETY: as in open; class, security and disposition may be null.
            let rc = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    std::ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_QUERY_VALUE | KEY_SET_VALUE,
                    std::ptr::null(),
                    &mut key,
                    std::ptr::null_mut(),
                )
            };
            if rc == ERROR_SUCCESS {
                Ok(Key(key))
            } else {
                Err(reg_error("create the Run key", rc))
            }
        }

        /// The string value `name`, or None when there is none.
        fn get(&self, name: &str) -> Result<Option<String>, ServiceError> {
            let name = wide(name);
            let mut buf = vec![0u16; 4096];
            let mut bytes = (buf.len() * 2) as u32;
            let mut kind = 0u32;
            // SAFETY: `buf` holds `bytes` bytes; the call writes at most that many and sets `bytes`.
            let rc = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    std::ptr::null(),
                    &mut kind,
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            match rc {
                ERROR_SUCCESS if kind == REG_SZ => {
                    let units = &buf[..(bytes as usize / 2)];
                    let text = String::from_utf16_lossy(units);
                    Ok(Some(text.trim_end_matches('\0').to_owned()))
                }
                ERROR_SUCCESS => Ok(Some(String::new())),
                ERROR_FILE_NOT_FOUND => Ok(None),
                rc => Err(reg_error("read the Run value", rc)),
            }
        }

        fn set(&self, name: &str, value: &str) -> Result<(), ServiceError> {
            let (name, value) = (wide(name), wide(value));
            // SAFETY: both are NUL-terminated; the size counts the value's bytes with its NUL.
            let rc = unsafe {
                RegSetValueExW(
                    self.0,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    value.as_ptr().cast(),
                    (value.len() * 2) as u32,
                )
            };
            if rc == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(reg_error("write the Run value", rc))
            }
        }

        fn delete(&self, name: &str) -> Result<(), ServiceError> {
            let name = wide(name);
            // SAFETY: the name is NUL-terminated.
            match unsafe { RegDeleteValueW(self.0, name.as_ptr()) } {
                ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
                rc => Err(reg_error("remove the Run value", rc)),
            }
        }
    }

    impl RunKey {
        fn value(&self) -> Result<Option<String>, ServiceError> {
            match Key::open(&self.key)? {
                Some(key) => key.get(Self::VALUE),
                None => Ok(None),
            }
        }

        /// Starts `<program> daemon start --service` for this home: detached, no window, output appended to
        /// daemon.log, in the service's job. `UMX_SERVICE_CHILD` tells that start it is the daemon, not a login start.
        fn start(&self, program: &str) -> Result<(), ServiceError> {
            let log = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.home.join("daemon.log"))
                .map_err(failed("open daemon.log"))?;
            let err = log.try_clone().map_err(failed("open daemon.log"))?;
            let mut command = Command::new(program);
            command
                .args(["daemon", "start", "--service"])
                .env("UMX_HOME", &self.home)
                .env("UMX_SERVICE_CHILD", "1")
                .stdin(Stdio::null())
                .stdout(log)
                .stderr(err);
            let job = match Job::open(&self.job_name()).map_err(failed("open the umx job"))? {
                Some(job) => job,
                None => {
                    Job::new(false, Some(&self.job_name())).map_err(failed("make the umx job"))?
                }
            };
            let child =
                crate::sys::spawn_detached(&mut command).map_err(failed("start the umx daemon"))?;
            // The daemon holds a handle to its own job, so the job's name (its pid for status, and the stop for
            // restart and uninstall) outlives this process.
            if let Err(e) = job.assign(&child).and_then(|()| job.give_to(&child)) {
                let _ = crate::sys::terminate_pid(child.id());
                return Err(failed("put the umx daemon in its job")(e));
            }
            Ok(())
        }
    }

    impl ServiceManager for RunKey {
        fn adapter_id(&self) -> &'static str {
            "run-key.service-manager"
        }

        fn status(&self) -> Result<ServiceState, ServiceError> {
            let Some(value) = self.value()? else {
                return Ok(ServiceState::NotInstalled);
            };
            Ok(ServiceState::Installed {
                spec: self.spec_of(&value),
                loaded: true,
                pid: self.pid()?,
            })
        }

        fn install(&self, spec: &ServiceSpec) -> Result<(), ServiceError> {
            for path in [&spec.program, &spec.home, &spec.log] {
                if !run_key_safe(path) {
                    return Err(ServiceError::BadPath(path.clone()));
                }
            }
            let installed = self.value()?;
            if !self
                .home_text()
                .is_some_and(|h| h.eq_ignore_ascii_case(&spec.home))
            {
                return Err(match &installed {
                    // As launchd and systemd: a service for another home is a conflict.
                    Some(value) => ServiceError::Conflict {
                        found: self.spec_of(value),
                    },
                    None => ServiceError::Failed(
                        "on Windows the login service runs only the default UMX_HOME (%USERPROFILE%\\.umx)".into(),
                    ),
                });
            }
            if let Some(value) = installed
                && self
                    .spec_of(&value)
                    .is_none_or(|f| f.program != spec.program)
            {
                return Err(ServiceError::Conflict {
                    found: self.spec_of(&value),
                });
            }
            Key::create(&self.key)?.set(Self::VALUE, &Self::command(&spec.program))?;
            if self.sandbox {
                return Ok(());
            }
            // As launchd's bootout and bootstrap: a running service daemon is replaced by the installed binary.
            self.stop()?;
            self.start(&spec.program)
        }

        fn uninstall(&self) -> Result<(), ServiceError> {
            if !self.sandbox {
                self.stop()?;
            }
            match Key::open(&self.key)? {
                Some(key) => key.delete(Self::VALUE),
                None => Ok(()),
            }
        }

        fn restart(&self) -> Result<(), ServiceError> {
            let Some(spec) = self.value()?.and_then(|v| self.spec_of(&v)) else {
                return Err(ServiceError::Failed(
                    "the umx Run value is not installed".into(),
                ));
            };
            if self.sandbox {
                return Ok(());
            }
            self.stop()?;
            self.start(&spec.program)
        }
    }
}

#[cfg(all(test, windows))]
mod run_key_tests {
    use super::RunKey;
    use umx_core::ports::{ServiceError, ServiceManager, ServiceSpec, ServiceState};

    /// A RunKey over its own sandbox key and the contract's home, uninstalled when the clause ends.
    struct Sandboxed(RunKey);

    impl Drop for Sandboxed {
        fn drop(&mut self) {
            let _ = self.0.uninstall();
        }
    }

    impl ServiceManager for Sandboxed {
        fn adapter_id(&self) -> &'static str {
            self.0.adapter_id()
        }
        fn status(&self) -> Result<ServiceState, ServiceError> {
            self.0.status()
        }
        fn install(&self, spec: &ServiceSpec) -> Result<(), ServiceError> {
            self.0.install(spec)
        }
        fn uninstall(&self) -> Result<(), ServiceError> {
            self.0.uninstall()
        }
        fn restart(&self) -> Result<(), ServiceError> {
            self.0.restart()
        }
    }

    fn run_key() -> Sandboxed {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let key = format!(
            r"Software\umx-sandbox\test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        );
        let home = umx_contracts::service_manager::spec().home.into();
        let port = Sandboxed(RunKey::sandbox_at(home, key));
        let _ = port.uninstall();
        port
    }

    umx_contracts::service_manager_contract!(
        run_key;
        sm_c1_fresh_is_not_installed(),
        sm_c2_install_is_read_back_and_loaded(),
        sm_c3_installing_the_same_spec_again_is_an_upgrade(),
        sm_c4_another_program_or_home_is_a_conflict_and_changes_nothing(),
        sm_c5_uninstall_leaves_nothing_and_can_repeat(),
        sm_c6_an_unsafe_path_is_refused_and_changes_nothing(),
        sm_c7_restart_needs_an_installed_service(),
    );

    #[test]
    fn a_sandbox_install_round_trips_and_uninstalls() {
        let home = std::env::temp_dir().join(format!("umx-runkey-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let key = RunKey::new(home.clone(), true);
        let _ = key.uninstall();
        assert_eq!(key.status().unwrap(), ServiceState::NotInstalled);
        // As `umx daemon install` names it: canonical (the temp folder may be an 8.3 short name), no \\?\.
        let canonical = std::fs::canonicalize(&home).unwrap();
        let canonical = canonical.to_str().unwrap();
        let canonical = canonical.strip_prefix(r"\\?\").unwrap_or(canonical);
        let spec = ServiceSpec {
            program: r"C:\Program Files\umx\umx.exe".into(),
            home: canonical.into(),
            log: format!(r"{canonical}\daemon.log"),
            path: None,
            background: false,
        };
        key.install(&spec).unwrap();
        match key.status().unwrap() {
            ServiceState::Installed {
                spec: Some(found),
                loaded: true,
                pid: None,
            } => {
                assert_eq!(
                    (found.program, found.home),
                    (spec.program.clone(), spec.home.clone())
                )
            }
            other => panic!("{other:?}"),
        }
        let other = ServiceSpec {
            program: r"C:\other\umx.exe".into(),
            ..spec.clone()
        };
        assert!(matches!(
            key.install(&other),
            Err(umx_core::ports::ServiceError::Conflict { .. })
        ));
        let quoted = ServiceSpec {
            program: r#"C:\a"b\umx.exe"#.into(),
            ..spec.clone()
        };
        assert!(matches!(
            key.install(&quoted),
            Err(umx_core::ports::ServiceError::BadPath(_))
        ));
        key.uninstall().unwrap();
        assert_eq!(key.status().unwrap(), ServiceState::NotInstalled);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
