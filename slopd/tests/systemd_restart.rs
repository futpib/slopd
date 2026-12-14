mod support;

use libsloptest::{build_bin, cargo_bin};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use support::{Process, Sandbox, output, run, wait};

fn ctl(args: &[&str]) -> String {
    run(Command::new("systemctl").arg("--user").args(args))
}

fn property(unit: &str, name: &str) -> String {
    ctl(&["show", unit, "-p", name, "--value"])
}

fn process_identity(pid: &str) -> Option<(String, String)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    (fields[0] != "Z").then(|| (pid.to_owned(), fields[19].to_owned()))
}

struct Unit {
    daemon: String,
    directory: PathBuf,
}

impl Drop for Unit {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = output(Command::new("journalctl").args([
                "--user",
                "-u",
                &self.daemon,
                "--no-pager",
                "-n",
                "100",
            ]));
            eprintln!("{}", String::from_utf8_lossy(&log.stdout));
        }
        let _ = output(Command::new("systemctl").args(["--user", "stop", &self.daemon]));
        let _ = fs::remove_file(self.directory.join(&self.daemon));
        let _ = output(Command::new("systemctl").args(["--user", "daemon-reload"]));
        let _ = output(Command::new("systemctl").args(["--user", "reset-failed", &self.daemon]));
    }
}

fn restart_sandbox(keep_runtime: bool) -> Sandbox {
    for name in ["slopd", "slopctl", "mock_claude"] {
        build_bin(name);
    }
    let sandbox = Sandbox::new("slopd-restart-test-", keep_runtime);
    fs::write(sandbox.path("slopd.toml"), format!(
        "config_dir = {}\n[tmux]\nsocket = {}\nstart_server = true\n[run]\nslopctl = {}\nexecutable = {}\nstart_directory = {}\n[backup]\nauto_backup = false\nauto_restore = false\n",
        json!(sandbox.path("claude")), json!(sandbox.path("tmux.sock")), json!(cargo_bin("slopctl")),
        json!(cargo_bin("mock_claude")), json!(sandbox.root.path()))).unwrap();
    sandbox
}

#[test]
fn standalone_restart_without_systemd() {
    if Command::new("tmux")
        .arg("-V")
        .output()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        eprintln!("skipping: tmux not found");
        return;
    }
    let sandbox = restart_sandbox(false);
    // The private PATH contains only the guarded tmux command and the hook shell.
    std::os::unix::fs::symlink("/bin/sh", sandbox.path("bin/sh")).unwrap();
    let start = || {
        let mut daemon = Process(
            sandbox
                .command(cargo_bin("slopd"))
                .env("PATH", sandbox.path("bin"))
                .env("HOME", sandbox.root.path())
                .env("SHELL", "/bin/sh")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .arg("--config")
                .arg(sandbox.path("slopd.toml"))
                .arg("--socket")
                .arg(sandbox.path("slopd.sock"))
                .spawn()
                .unwrap(),
        );
        wait("standalone daemon", 10, || {
            assert!(daemon.0.try_wait().unwrap().is_none(), "daemon exited");
            output(sandbox.cli().arg("status")).status.success()
        });
        daemon
    };
    let daemon = start();
    let pane = run(sandbox.cli().arg("run"));
    let identity =
        |id: &str| sandbox.tmux(&["display-message", "-p", "-t", id, "#{pid} #{pane_pid}"]);
    let original = identity(&pane);
    drop(daemon);
    assert_eq!(identity(&pane), original);

    let _daemon = start();
    assert_eq!(identity(&pane), original);
    run(sandbox
        .cli()
        .args(["send", "--timeout", "10", &pane, "after restart"]));
    let (server, _) = original.split_once(' ').unwrap();
    sandbox.tmux(&["kill-server"]);
    wait("private server exit", 10, || {
        process_identity(server).is_none()
    });
    let replacement = run(sandbox.cli().arg("run"));
    assert_ne!(identity(&replacement).split_once(' ').unwrap().0, server);
}

fn exercise(scoped: bool) {
    let sandbox = restart_sandbox(true);
    let prefix = sandbox.root.path().file_name().unwrap().to_str().unwrap();
    // The unit drops before the private server and temporary directory.
    let unit = Unit {
        daemon: format!("{prefix}.service"),
        directory: PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("systemd/user"),
    };
    fs::create_dir_all(&unit.directory).unwrap();
    let mut service = include_str!("../../slopd.service").to_owned();
    if !scoped {
        // Keep KillMode=process but reproduce the old daemon-owned server.
        service.push_str("\n[Service]\nUnsetEnvironment=SLOPD_TMUX_SCOPE\n");
    }
    service = service.replace(
        "ExecStart=%h/.cargo/bin/slopd",
        &format!(
            "ExecStart={} --config {} --socket {} -vv",
            json!(cargo_bin("slopd")),
            json!(sandbox.path("slopd.toml")),
            json!(sandbox.path("slopd.sock"))
        ),
    );
    service.push_str(&format!(
        "\n[Service]\nWorkingDirectory={}\nUnsetEnvironment=TMUX TMUX_PANE\n",
        sandbox.root.path().display()
    ));
    // Keep the real runtime directory so tmux can reach the user systemd bus.
    for key in [
        "PATH",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ] {
        service.push_str(&format!(
            "Environment={}\n",
            json!(format!(
                "{key}={}",
                sandbox.env[std::ffi::OsStr::new(key)].to_str().unwrap()
            ))
        ));
    }
    fs::write(unit.directory.join(&unit.daemon), service).unwrap();
    ctl(&["daemon-reload"]);
    ctl(&["start", &unit.daemon]);
    let ready = || {
        assert_eq!(
            property(&unit.daemon, "ActiveState"),
            "active",
            "daemon exited"
        );
        output(sandbox.cli().arg("status")).status.success()
    };
    wait("control socket", 20, ready);
    let pane = run(sandbox.cli().args(["run", "--no-wait"]));
    let info = || -> Option<Value> {
        let panes: Vec<Value> =
            serde_json::from_str(&run(sandbox.cli().args(["ps", "--json"]))).unwrap();
        panes.into_iter().find(|p| p["pane_id"] == pane)
    };
    wait("agent session binding", 20, || {
        info().is_some_and(|p| p["session_id"].is_string() && p["state"] == "ready")
    });
    let identity = || {
        let values = sandbox.tmux(&[
            "display-message",
            "-p",
            "-t",
            &pane,
            "#{pid} #{pane_pid} #{pane_dead}",
        ]);
        let values: Vec<_> = values.split_whitespace().collect();
        assert_eq!(values[2], "0", "agent pane died");
        [
            process_identity(values[0]).expect("server exited"),
            process_identity(values[1]).expect("agent exited"),
        ]
    };
    let binding = || {
        let row = info().unwrap();
        ["session_id", "transcript_path", "backend", "account"].map(|key| row[key].clone())
    };
    let exchange_prompt = |label: &str| {
        let prompt = format!("restart-regression-{label}");
        run(sandbox
            .cli()
            .args(["send", "--timeout", "10", &pane, &prompt]));
        let path = PathBuf::from(info().unwrap()["transcript_path"].as_str().unwrap());
        wait(&format!("response after {label}"), 20, || {
            fs::read_to_string(&path)
                .unwrap()
                .contains(&format!("mock response to: {prompt}"))
        });
        wait("ready after response", 20, || {
            info().unwrap()["state"] == "ready"
        });
    };
    let original = identity();
    let saved = binding();
    let scope = ctl(&["whoami", &original[1].0]);
    assert!(
        scope.starts_with("tmux-spawn-"),
        "tmux must support systemd pane scopes"
    );
    let owner = ctl(&["whoami", &original[0].0]);
    assert_eq!(property(&scope, "PartOf"), owner);
    exchange_prompt("startup");
    if !scoped {
        assert_eq!(owner, unit.daemon);
        ctl(&["stop", &unit.daemon]);
        wait("original pane death", 20, || {
            process_identity(&original[1].0).is_none()
        });
        assert_eq!(
            process_identity(&original[0].0).as_ref(),
            Some(&original[0]),
            "tmux itself should survive"
        );
        println!("Reproduced: KillMode=process kept tmux alive but its agent scope died.");
        return;
    }
    assert!(owner.ends_with(".scope"), "tmux owner: {owner}");
    assert_eq!(property(&owner, "PartOf"), "");
    assert_eq!(property(&unit.daemon, "ConsistsOf"), "");
    let mut previous = process_identity(&property(&unit.daemon, "MainPID"));
    for action in ["restart", "stop/start"] {
        if action == "restart" {
            ctl(&["restart", &unit.daemon]);
        } else {
            ctl(&["stop", &unit.daemon]);
            assert_eq!(identity(), original);
            assert_eq!(property(&owner, "ActiveState"), "active");
            ctl(&["start", &unit.daemon]);
        }
        wait("restarted control socket", 20, ready);
        let current = process_identity(&property(&unit.daemon, "MainPID"));
        assert!(current.is_some() && current != previous);
        previous = current;
        assert_eq!(identity(), original, "server or agent was replaced");
        wait("re-adopted pane", 20, || info().is_some());
        assert_eq!(binding(), saved);
        assert_eq!(property(&scope, "PartOf"), owner);
        exchange_prompt(action);
        println!("PASS {action}: same server, agent PID, session, and working prompt exchange.");
    }

    // A replacement server started by a running daemon needs the same isolation.
    sandbox.tmux(&["kill-server"]);
    wait("private server exit", 10, || {
        process_identity(&original[0].0).is_none()
    });
    let replacement = run(sandbox.cli().args(["run", "--no-wait"]));
    let pids = sandbox.tmux(&[
        "display-message",
        "-p",
        "-t",
        &replacement,
        "#{pid} #{pane_pid}",
    ]);
    let (server, agent) = pids.split_once(' ').unwrap();
    let new_owner = ctl(&["whoami", server]);
    assert_ne!(new_owner, owner);
    assert!(new_owner.ends_with(".scope"), "tmux owner: {new_owner}");
    let new_scope = ctl(&["whoami", agent]);
    assert_eq!(property(&new_scope, "PartOf"), new_owner);
    let before = process_identity(agent).unwrap();
    ctl(&["stop", &unit.daemon]);
    assert_eq!(process_identity(agent).as_ref(), Some(&before));
    println!("PASS server recreation: replacement agent survived daemon stop.");
}

/// Exercise the shipped unit through the real user manager and tmux scopes.
#[test]
#[ignore = "requires a systemd user manager and systemd-enabled tmux"]
fn systemd_restart_preserves_agent_processes() {
    exercise(false);
    exercise(true);
}
