pub use tempfile;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// Inject `--no-wait` into a `run` argument list so a `slopctl run` keeps the
/// historical fire-and-forget behaviour. Most existing tests predate run's
/// wait-for-ready default and only need the pane to exist (often a
/// `sleep infinity` pane that never becomes "ready", which would otherwise make
/// the wait time out); routing them through this preserves their behaviour and
/// speed. Tests that exercise the new default call [`TestEnv::slopctl_raw`]
/// (or build the command directly) instead. No-op for non-`run` commands or
/// when `--no-wait` is already present.
pub fn legacy_run_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    if args.first() == Some(&"run") && !args.contains(&"--no-wait") {
        let mut injected = vec!["run", "--no-wait"];
        injected.extend_from_slice(&args[1..]);
        injected
    } else {
        args.to_vec()
    }
}

pub fn cargo_bin(name: &str) -> PathBuf {
    let mut path = std::env::current_exe().unwrap();
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    path.join(name)
}

fn parent_cargo_token() -> Option<String> {
    let ppid = std::os::unix::process::parent_id();
    let comm = std::fs::read_to_string(format!("/proc/{ppid}/comm")).ok()?;
    let comm = comm.trim();
    if !matches!(comm, "cargo" | "cargo-llvm-cov" | "cargo-nextest") {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{ppid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let starttime = after_comm.split_whitespace().nth(19)?;
    Some(format!("{ppid}:{starttime}"))
}

pub fn build_bin(name: &str) {
    use std::sync::OnceLock;
    static BUILT: OnceLock<()> = OnceLock::new();
    BUILT.get_or_init(|| {
        if std::env::var_os("SLOPTEST_BINS_BUILT").is_some() {
            return;
        }
        let target_dir = cargo_bin(name)
            .parent()
            .and_then(|p| p.parent())
            .map(PathBuf::from);
        let stamp_path = target_dir
            .as_ref()
            .map(|dir| dir.join(".sloptest-bins-built"));
        let cargo_token = parent_cargo_token();
        if let (Some(path), Some(token)) = (&stamp_path, &cargo_token)
            && std::fs::read_to_string(path).ok().as_deref() == Some(token.as_str())
        {
            return;
        }
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "--workspace", "--bins", "--all-features"]);
        // Under cargo-llvm-cov the test binary lives in a different target directory
        // (e.g. target/llvm-cov-target/).  A plain `cargo build` would place the
        // binary in target/debug/ instead, where cargo_bin() won't find it.  Point
        // CARGO_TARGET_DIR at the coverage target directory so the binary ends up
        // next to the test executable.
        if cfg!(coverage)
            && let Some(ref dir) = target_dir
        {
            cmd.env("CARGO_TARGET_DIR", dir);
        }
        let status = cmd.status().expect("failed to run cargo build");
        assert!(status.success(), "cargo build --workspace --bins failed");
        if let (Some(path), Some(token)) = (&stamp_path, &cargo_token) {
            let _ = std::fs::write(path, token);
        }
    });
}

/// Send SIGTERM and wait. Use instead of Child::kill() so instrumented binaries
/// can flush LLVM coverage data before exiting.
pub fn kill_child(mut child: Child) {
    let pid = nix::unistd::Pid::from_raw(child.id() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    child.wait().unwrap();
}

pub fn kill_slopd(child: Child) {
    kill_child(child);
}

/// Send SIGINT and wait. Like `kill_child` but uses SIGINT instead of SIGTERM.
pub fn sigint_child(mut child: Child) {
    let pid = nix::unistd::Pid::from_raw(child.id() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT).unwrap();
    child.wait().unwrap();
}

/// Send SIGHUP without waiting. The child stays alive (slopd handles SIGHUP
/// by reloading config, not exiting).
pub fn sighup_pid(pid: u32) {
    let pid = nix::unistd::Pid::from_raw(pid as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGHUP).unwrap();
}

pub struct TmuxServer {
    /// Held only so its `Drop` removes the temp dir when the server is dropped;
    /// the leading underscore marks it as never read directly.
    _tmpdir: tempfile::TempDir,
    pub socket: PathBuf,
}

impl TmuxServer {
    pub fn start() -> Option<Self> {
        let tmpdir = tempfile::tempdir().unwrap();
        let socket = tmpdir.path().join("tmux.sock");
        let result = Command::new("tmux")
            .args([
                "-f",
                "/dev/null",
                "-S",
                socket.to_str().unwrap(),
                "new-session",
                "-d",
                "-s",
                "test",
                "sleep",
                "infinity",
            ])
            .env_remove("TMUX")
            .env_remove("TMUX_TMPDIR")
            .env_remove("TMPDIR")
            .status();
        match result {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("failed to start tmux: {}", e),
            Ok(status) => assert!(status.success(), "failed to start tmux server"),
        }
        Some(TmuxServer {
            _tmpdir: tmpdir,
            socket,
        })
    }

    pub fn tmux(&self) -> Command {
        let mut cmd = Command::new("tmux");
        cmd.args(["-S", self.socket.to_str().unwrap()])
            .env_remove("TMUX")
            .env_remove("TMUX_TMPDIR")
            .env_remove("TMPDIR");
        cmd
    }

    pub fn write_slopd_config(&self, config_dir: &tempfile::TempDir, executable: Option<&[&str]>) {
        self.write_slopd_config_full(config_dir, executable, None, None, None);
    }

    pub fn write_slopd_config_full(
        &self,
        config_dir: &tempfile::TempDir,
        executable: Option<&[&str]>,
        slopctl: Option<&str>,
        claude_config_dir: Option<&PathBuf>,
        start_directory: Option<&str>,
    ) {
        let slopd_config_dir = config_dir.path().join("slopd");
        std::fs::create_dir_all(&slopd_config_dir).unwrap();
        let mut config = String::new();
        if let Some(path) = claude_config_dir {
            config.push_str(&format!(
                "claude_config_dir = {:?}\n\n",
                path.to_str().unwrap()
            ));
        }
        config.push_str(&format!(
            "[tmux]\nsocket = {:?}\n",
            self.socket.to_str().unwrap()
        ));
        let has_run_section =
            executable.is_some() || slopctl.is_some() || start_directory.is_some();
        if has_run_section {
            config.push_str("\n[run]\n");
            if let Some(exe) = executable {
                let toml_array: Vec<String> = exe.iter().map(|s| format!("{:?}", s)).collect();
                config.push_str(&format!("executable = [{}]\n", toml_array.join(", ")));
            }
            if let Some(s) = slopctl {
                config.push_str(&format!("slopctl = {:?}\n", s));
            }
            if let Some(dir) = start_directory {
                config.push_str(&format!("start_directory = {:?}\n", dir));
            }
        }
        std::fs::write(slopd_config_dir.join("config.toml"), config).unwrap();
    }

    /// Write a slopd config with a custom tmux `session` name (plus the test
    /// socket and the given executable/slopctl).
    pub fn write_slopd_config_with_session(
        &self,
        config_dir: &tempfile::TempDir,
        executable: Option<&[&str]>,
        slopctl: Option<&str>,
        session: &str,
    ) {
        let slopd_config_dir = config_dir.path().join("slopd");
        std::fs::create_dir_all(&slopd_config_dir).unwrap();
        let mut config = format!(
            "[tmux]\nsocket = {:?}\nsession = {:?}\n\n[run]\n",
            self.socket.to_str().unwrap(),
            session,
        );
        if let Some(exe) = executable {
            let toml_array: Vec<String> = exe.iter().map(|s| format!("{:?}", s)).collect();
            config.push_str(&format!("executable = [{}]\n", toml_array.join(", ")));
        }
        if let Some(s) = slopctl {
            config.push_str(&format!("slopctl = {:?}\n", s));
        }
        std::fs::write(slopd_config_dir.join("config.toml"), config).unwrap();
    }

    /// Write a slopd config that defines named accounts. `accounts` maps an
    /// account name to its Claude config dir; `default_account`, when set, is
    /// written as the top-level `default_account` key.
    pub fn write_slopd_config_accounts(
        &self,
        config_dir: &tempfile::TempDir,
        executable: Option<&[&str]>,
        slopctl: Option<&str>,
        accounts: &[(&str, &std::path::Path)],
        default_account: Option<&str>,
    ) {
        let slopd_config_dir = config_dir.path().join("slopd");
        std::fs::create_dir_all(&slopd_config_dir).unwrap();
        let mut config = String::new();
        // Top-level keys must precede any [table] header in TOML.
        if let Some(name) = default_account {
            config.push_str(&format!("default_account = {:?}\n\n", name));
        }
        config.push_str(&format!(
            "[tmux]\nsocket = {:?}\n",
            self.socket.to_str().unwrap()
        ));
        let has_run_section = executable.is_some() || slopctl.is_some();
        if has_run_section {
            config.push_str("\n[run]\n");
            if let Some(exe) = executable {
                let toml_array: Vec<String> = exe.iter().map(|s| format!("{:?}", s)).collect();
                config.push_str(&format!("executable = [{}]\n", toml_array.join(", ")));
            }
            if let Some(s) = slopctl {
                config.push_str(&format!("slopctl = {:?}\n", s));
            }
        }
        config.push_str("\n[accounts]\n");
        for (name, dir) in accounts {
            config.push_str(&format!("{} = {:?}\n", name, dir.to_str().unwrap()));
        }
        std::fs::write(slopd_config_dir.join("config.toml"), config).unwrap();
    }

    /// Write a slopd config with auto-continue on StopFailure enabled.
    /// Allows customizing the retry parameters.
    pub fn write_slopd_config_with_auto_continue(
        &self,
        config_dir: &tempfile::TempDir,
        executable: Option<&[&str]>,
        slopctl: Option<&str>,
        max_attempts: u32,
        initial_backoff_ms: u64,
        max_backoff_ms: u64,
    ) {
        let slopd_config_dir = config_dir.path().join("slopd");
        std::fs::create_dir_all(&slopd_config_dir).unwrap();
        let claude_config_dir = config_dir.path().join("mock-claude");
        let mut config = format!(
            "claude_config_dir = {:?}\n\n[tmux]\nsocket = {:?}\n\n[run]\n",
            claude_config_dir.to_str().unwrap(),
            self.socket.to_str().unwrap(),
        );
        if let Some(exe) = executable {
            let toml_array: Vec<String> = exe.iter().map(|s| format!("{:?}", s)).collect();
            config.push_str(&format!("executable = [{}]\n", toml_array.join(", ")));
        }
        if let Some(s) = slopctl {
            config.push_str(&format!("slopctl = {:?}\n", s));
        }
        config.push_str("auto_continue_on_failure = true\n");
        config.push_str(&format!("max_retry_attempts = {}\n", max_attempts));
        config.push_str(&format!("initial_backoff_ms = {}\n", initial_backoff_ms));
        config.push_str(&format!("max_backoff_ms = {}\n", max_backoff_ms));
        std::fs::write(slopd_config_dir.join("config.toml"), config).unwrap();
    }
}

impl Drop for TmuxServer {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-S", self.socket.to_str().unwrap(), "kill-server"])
            .env_remove("TMUX")
            .env_remove("TMUX_TMPDIR")
            .env_remove("TMPDIR")
            .status();
    }
}

pub struct TestEnv {
    pub tmux: TmuxServer,
    pub runtime_dir: tempfile::TempDir,
    pub config_dir: tempfile::TempDir,
}

impl TestEnv {
    pub fn new(executable: Option<&[&str]>) -> Option<Self> {
        let tmux = TmuxServer::start()?;
        let runtime_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        tmux.write_slopd_config(&config_dir, executable);
        Some(TestEnv {
            tmux,
            runtime_dir,
            config_dir,
        })
    }

    pub fn new_full(
        executable: Option<&[&str]>,
        slopctl: Option<&str>,
        claude_config_dir: Option<&PathBuf>,
    ) -> Option<Self> {
        let tmux = TmuxServer::start()?;
        let runtime_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        tmux.write_slopd_config_full(&config_dir, executable, slopctl, claude_config_dir, None);
        Some(TestEnv {
            tmux,
            runtime_dir,
            config_dir,
        })
    }

    pub fn new_with_start_directory(
        executable: Option<&[&str]>,
        start_directory: &str,
    ) -> Option<Self> {
        let tmux = TmuxServer::start()?;
        let runtime_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        tmux.write_slopd_config_full(&config_dir, executable, None, None, Some(start_directory));
        Some(TestEnv {
            tmux,
            runtime_dir,
            config_dir,
        })
    }

    /// Like `new_full` but configures named `[accounts]` and an optional
    /// `default_account` instead of a single `claude_config_dir`.
    pub fn new_with_accounts(
        executable: Option<&[&str]>,
        slopctl: Option<&str>,
        accounts: &[(&str, &std::path::Path)],
        default_account: Option<&str>,
    ) -> Option<Self> {
        let tmux = TmuxServer::start()?;
        let runtime_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        tmux.write_slopd_config_accounts(
            &config_dir,
            executable,
            slopctl,
            accounts,
            default_account,
        );
        Some(TestEnv {
            tmux,
            runtime_dir,
            config_dir,
        })
    }

    /// Like `new_full` but configures a custom tmux `[tmux] session` name.
    pub fn new_with_tmux_session(
        executable: Option<&[&str]>,
        slopctl: Option<&str>,
        session: &str,
    ) -> Option<Self> {
        let tmux = TmuxServer::start()?;
        let runtime_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        tmux.write_slopd_config_with_session(&config_dir, executable, slopctl, session);
        Some(TestEnv {
            tmux,
            runtime_dir,
            config_dir,
        })
    }

    /// Create a test environment with auto-continue on StopFailure enabled.
    /// Uses the given retry parameters.
    pub fn new_with_auto_continue(
        executable: Option<&[&str]>,
        slopctl: Option<&str>,
        max_attempts: u32,
        initial_backoff_ms: u64,
        max_backoff_ms: u64,
    ) -> Option<Self> {
        let tmux = TmuxServer::start()?;
        let runtime_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        tmux.write_slopd_config_with_auto_continue(
            &config_dir,
            executable,
            slopctl,
            max_attempts,
            initial_backoff_ms,
            max_backoff_ms,
        );
        Some(TestEnv {
            tmux,
            runtime_dir,
            config_dir,
        })
    }

    pub fn spawn_slopd(&self) -> Child {
        self.spawn_slopd_inner(None, &[], &[])
    }

    /// Like `spawn_slopd` but sets `SLOPD_TEST_RUN_YIELD_MS` to the given value.
    /// This causes slopd to sleep for `delay_ms` milliseconds inside the Run handler
    /// after inserting the pane into managed_panes, making it certain that any
    /// concurrent hook (e.g. SessionStart fired by mock_claude at startup) is
    /// processed before the Run handler's pane-state guard runs.  Used to write
    /// deterministic regression tests for the race described in:
    ///   fix: guard Run handler from resetting pane state that a concurrent hook already advanced
    pub fn spawn_slopd_with_run_yield(&self, delay_ms: u64) -> Child {
        self.spawn_slopd_inner(Some(delay_ms), &[], &[])
    }

    /// Like `spawn_slopd` but passes extra CLI arguments to the slopd binary.
    pub fn spawn_slopd_with_args(&self, extra_args: &[&str]) -> Child {
        self.spawn_slopd_inner(None, extra_args, &[])
    }

    /// Like `spawn_slopd` but injects extra environment variables.
    pub fn spawn_slopd_with_envs(&self, envs: &[(&str, &str)]) -> Child {
        self.spawn_slopd_inner(None, &[], envs)
    }

    /// Like `spawn_slopd` but captures slopd stderr (piped) so callers can
    /// scan it for warnings (e.g. "subscriber lagged"). Sets RUST_LOG=warn so
    /// only warn/error lines are emitted.
    pub fn spawn_slopd_with_stderr_captured(&self) -> Child {
        let mut cmd = Command::new(cargo_bin("slopd"));
        cmd.env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("XDG_CONFIG_HOME", self.config_dir.path())
            .env("HOME", self.config_dir.path())
            .env("RUST_LOG", "warn")
            .env("SLOPD_TEST_WORKER_THREADS", "2")
            .env("SLOPD_TEST_RECONCILE_INTERVAL_MS", "250")
            .env("SLOPD_TEST_TRANSCRIPT_POLL_MS", "20")
            .env("SLOPD_TEST_SEND_BACKOFF_MS", "40")
            .env_remove("TMUX")
            .env_remove("TMUX_TMPDIR")
            .env_remove("TMPDIR")
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let socket = self.runtime_dir.path().join("slopd/slopd.sock");
        let _ = std::fs::remove_file(&socket);
        let child = cmd.spawn().expect("failed to spawn slopd");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!(
                    "timed out waiting for slopd to accept connections at {}",
                    socket.display()
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    }

    fn spawn_slopd_inner(
        &self,
        run_yield_ms: Option<u64>,
        extra_args: &[&str],
        extra_envs: &[(&str, &str)],
    ) -> Child {
        let mut cmd = Command::new(cargo_bin("slopd"));
        cmd.args(extra_args)
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("XDG_CONFIG_HOME", self.config_dir.path())
            .env("HOME", self.config_dir.path())
            .env("SLOPD_TEST_WORKER_THREADS", "2")
            .env("SLOPD_TEST_RECONCILE_INTERVAL_MS", "250")
            .env("SLOPD_TEST_TRANSCRIPT_POLL_MS", "20")
            .env("SLOPD_TEST_SEND_BACKOFF_MS", "40")
            .env_remove("TMUX")
            .env_remove("TMUX_TMPDIR")
            .env_remove("TMPDIR")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ms) = run_yield_ms {
            cmd.env("SLOPD_TEST_RUN_YIELD_MS", ms.to_string());
        }
        for (k, v) in extra_envs {
            cmd.env(k, v);
        }
        // Remove any leftover socket from a previous daemon in this env so the
        // readiness probe below can only succeed once the newly spawned slopd
        // has bound its own listener.
        let socket = self.runtime_dir.path().join("slopd/slopd.sock");
        let _ = std::fs::remove_file(&socket);
        let child = cmd.spawn().expect("failed to spawn slopd");
        // Wait for slopd to be ready by polling until a connection to its socket succeeds.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!(
                    "timed out waiting for slopd to accept connections at {}",
                    socket.display()
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    }

    /// Spawn slopd with `--socket <socket>` (control-socket override) and wait
    /// until it is listening on *that* socket instead of the default
    /// `$XDG_RUNTIME_DIR/slopd/slopd.sock`. Used to exercise `--socket`.
    pub fn spawn_slopd_with_socket(&self, socket: &std::path::Path) -> Child {
        self.spawn_slopd_at_socket(&["--socket", socket.to_str().unwrap()], socket)
    }

    /// Spawn slopd with arbitrary arguments and wait at an explicitly expected
    /// control socket. Used when the socket comes from config rather than CLI.
    pub fn spawn_slopd_at_socket(&self, extra_args: &[&str], socket: &std::path::Path) -> Child {
        let mut cmd = Command::new(cargo_bin("slopd"));
        cmd.args(extra_args)
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("XDG_CONFIG_HOME", self.config_dir.path())
            .env("HOME", self.config_dir.path())
            .env("SLOPD_TEST_WORKER_THREADS", "2")
            .env("SLOPD_TEST_RECONCILE_INTERVAL_MS", "250")
            .env("SLOPD_TEST_TRANSCRIPT_POLL_MS", "20")
            .env("SLOPD_TEST_SEND_BACKOFF_MS", "40")
            .env_remove("TMUX")
            .env_remove("TMUX_TMPDIR")
            .env_remove("TMPDIR")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = std::fs::remove_file(socket);
        let child = cmd.spawn().expect("failed to spawn slopd");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if std::os::unix::net::UnixStream::connect(socket).is_ok() {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!(
                    "timed out waiting for slopd to listen on {}",
                    socket.display()
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    }

    /// Run slopctl against the test env. For `run`, `--no-wait` is injected (see
    /// [`legacy_run_args`]) so pre-existing tests keep their fire-and-forget
    /// expectations; use [`TestEnv::slopctl_raw`] to exercise run's
    /// wait-for-ready default.
    pub fn slopctl(&self, args: &[&str]) -> std::process::Output {
        self.slopctl_raw(&legacy_run_args(args))
    }

    /// Like [`TestEnv::slopctl`] but passes `args` verbatim, without the legacy
    /// `--no-wait` injection. Use this to exercise `run`'s wait-for-ready default.
    pub fn slopctl_raw(&self, args: &[&str]) -> std::process::Output {
        self.slopctl_raw_envs(args, &[])
    }

    /// Like [`TestEnv::slopctl_raw`] but also sets the given environment
    /// variables on the slopctl process (e.g. `TMUX_PANE` to exercise account
    /// inheritance from a parent pane). Args are passed verbatim.
    pub fn slopctl_raw_envs(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(cargo_bin("slopctl"));
        cmd.args(args)
            // Don't leak the ambient tmux context (e.g. when the test runner is
            // itself inside a tmux pane). slopctl reads $TMUX_PANE for the `run`
            // parent and the `fork`/`tags` fallback, so an inherited value would
            // point at a pane that doesn't exist in the test's isolated tmux server.
            // Tests that need a specific parent pane set TMUX_PANE via `envs`.
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("TMUX_TMPDIR")
            .env_remove("TMPDIR")
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("XDG_CONFIG_HOME", self.config_dir.path())
            .env("HOME", self.config_dir.path())
            .env("SLOPD_TEST_RUN_SETTLE_MS", "150");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to run slopctl")
    }

    pub fn socket_path(&self) -> PathBuf {
        self.runtime_dir.path().join("slopd/slopd.sock")
    }

    /// Path to the slopd config file this env wrote.
    pub fn config_path(&self) -> PathBuf {
        self.config_dir.path().join("slopd/config.toml")
    }

    /// Append raw TOML to the slopd config file (a new section or keys). Used by
    /// tests that need config the `write_slopd_config_*` helpers don't cover,
    /// e.g. a `[backup]` section.
    pub fn append_config(&self, toml: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(self.config_path())
            .expect("failed to open slopd config for append");
        write!(f, "\n{}\n", toml).expect("failed to append to slopd config");
    }

    /// Spawn a `slopctl listen --hook SessionStart` subscriber and wait until
    /// the subscription is confirmed. Call this before `slopctl run` to
    /// guarantee no race where the event fires before we subscribe.
    /// Pass the returned child to `wait_for_session_start`.
    pub fn spawn_session_start_listener(&self) -> Child {
        let mut child = Command::new(cargo_bin("slopctl"))
            .args(["listen", "--hook", "SessionStart"])
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("XDG_CONFIG_HOME", self.config_dir.path())
            .env("HOME", self.config_dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn slopctl listen");
        // Read the {"subscribed":true} confirmation before returning so the
        // caller knows the subscription is active and no events will be missed.
        // Read byte-by-byte to avoid buffering bytes that wait_for_session_start needs.
        let stdout = child.stdout.as_mut().expect("listener has no stdout");
        let mut line = Vec::new();
        let mut buf = [0u8; 1];
        loop {
            use std::io::Read;
            stdout
                .read_exact(&mut buf)
                .expect("failed to read subscription confirmation");
            if buf[0] == b'\n' {
                break;
            }
            line.push(buf[0]);
        }
        let line = String::from_utf8_lossy(&line);
        assert!(
            line.contains("subscribed"),
            "unexpected first line from slopctl listen: {:?}",
            line
        );
        child
    }

    /// Read from a listener spawned by `spawn_session_start_listener` until a
    /// SessionStart event for `pane_id` arrives. Returns the `session_id` from
    /// the event payload and kills the listener. Panics if no event arrives
    /// within 10 seconds.
    pub fn wait_for_session_start(&self, mut listener: Child, pane_id: &str) -> String {
        use std::io::BufRead;
        let stdout = listener.stdout.take().expect("listener has no stdout");
        let pane_id = pane_id.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(Err(()));
                        return;
                    }
                    Ok(_) => {}
                }
                let v: serde_json::Value = match serde_json::from_str(line.trim()) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if v["pane_id"] == pane_id {
                    let session_id = v["payload"]["session_id"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let _ = tx.send(Ok(session_id));
                    return;
                }
            }
        });
        let session_id = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("timed out waiting for SessionStart")
            .expect("slopctl listen closed before SessionStart");
        kill_child(listener);
        session_id
    }

    /// Query `slopctl ps --json` and return the `(state, detailed_state)` for `pane_id`.
    /// Panics if the pane is not found.
    pub fn pane_state(&self, pane_id: &str) -> (libslop::PaneState, libslop::PaneDetailedState) {
        let output = self.slopctl(&["ps", "--json"]);
        assert!(
            output.status.success(),
            "slopctl ps --json failed: {:?}",
            output
        );
        let panes: Vec<libslop::PaneInfo> = serde_json::from_slice(&output.stdout)
            .expect("failed to parse slopctl ps --json output");
        let pane = panes
            .into_iter()
            .find(|p| p.pane_id == pane_id)
            .unwrap_or_else(|| panic!("pane {} not found in slopctl ps output", pane_id));
        (pane.state, pane.detailed_state)
    }

    /// Like `wait_for_session_start` but waits for SessionStart on all `pane_ids`.
    /// Uses a single listener, so spawn it before issuing any `slopctl run` calls.
    /// Panics if not all events arrive within 10 seconds.
    pub fn wait_for_session_starts(&self, mut listener: Child, pane_ids: &[&str]) {
        use std::io::BufRead;
        let stdout = listener.stdout.take().expect("listener has no stdout");
        let pane_ids_owned: Vec<String> = pane_ids.iter().map(|s| s.to_string()).collect();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut remaining: std::collections::HashSet<String> =
                pane_ids_owned.into_iter().collect();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(Err(remaining));
                        return;
                    }
                    Ok(_) => {}
                }
                let v: serde_json::Value = match serde_json::from_str(line.trim()) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(pane_id) = v["pane_id"].as_str() {
                    remaining.remove(pane_id);
                }
                if remaining.is_empty() {
                    let _ = tx.send(Ok(()));
                    return;
                }
            }
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("timed out waiting for SessionStart on all panes")
            .expect("slopctl listen closed before all SessionStart events");
        kill_child(listener);
    }
}
