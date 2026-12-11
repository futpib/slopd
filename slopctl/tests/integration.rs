use libsloptest::{TestEnv, build_bin, cargo_bin, kill_slopd, tempfile};
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn slopctl_version_contains_commit_hash() {
    build_bin("slopctl");

    let output = Command::new(cargo_bin("slopctl"))
        .arg("--version")
        .output()
        .expect("failed to run slopctl --version");

    assert!(
        output.status.success(),
        "slopctl --version failed: {:?}",
        output
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let has_hash = stdout
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|tok| tok.len() >= 7);
    assert!(
        has_hash,
        "no commit hash found in slopctl --version output: {:?}",
        stdout.trim()
    );
}

#[test]
fn slopd_version_contains_commit_hash() {
    build_bin("slopd");

    let output = Command::new(cargo_bin("slopd"))
        .arg("--version")
        .output()
        .expect("failed to run slopd --version");

    assert!(
        output.status.success(),
        "slopd --version failed: {:?}",
        output
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let has_hash = stdout
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|tok| tok.len() >= 7);
    assert!(
        has_hash,
        "no commit hash found in slopd --version output: {:?}",
        stdout.trim()
    );
}

#[test]
fn fork_without_pane_id_and_without_tmux_pane_errors_before_connecting() {
    build_bin("slopctl");

    let output = Command::new(cargo_bin("slopctl"))
        .args(["--socket", "/tmp/slopd-fork-missing-pane.sock", "fork"])
        .env_remove("TMUX_PANE")
        .output()
        .expect("failed to run slopctl fork");

    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "error: <PANE_ID> is required when $TMUX_PANE is not set\n"
    );
}

#[test]
fn ps_json_returns_valid_json_array() {
    build_bin("slopd");
    build_bin("slopctl");

    let Some(env) = TestEnv::new(Some(&["sleep", "infinity"])) else {
        eprintln!("skipping: tmux not found");
        return;
    };

    let slopd = env.spawn_slopd();

    // Spawn a pane so ps has something to return
    let run_output = env.slopctl(&["run"]);
    assert!(
        run_output.status.success(),
        "slopctl run failed: {:?}",
        run_output
    );
    let pane_id = String::from_utf8_lossy(&run_output.stdout)
        .trim()
        .to_string();

    let output = env.slopctl(&["ps", "--json"]);

    kill_slopd(slopd);

    assert!(
        output.status.success(),
        "slopctl ps --json failed: {:?}",
        output
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let panes: Vec<serde_json::Value> = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("output is not valid JSON: {}\noutput was: {}", e, stdout));

    let pane = panes
        .iter()
        .find(|p| p["pane_id"] == pane_id)
        .unwrap_or_else(|| {
            panic!(
                "spawned pane {} not found in ps --json output: {}",
                pane_id, stdout
            )
        });

    assert!(pane["pane_id"].is_string(), "pane_id must be a string");
    assert!(
        pane["created_at"].is_number(),
        "created_at must be a number"
    );
    assert!(
        pane["last_active"].is_number(),
        "last_active must be a number"
    );
    assert!(pane["tags"].is_array(), "tags must be an array");
    assert!(
        pane["working_dir"].is_string() || pane["working_dir"].is_null(),
        "working_dir must be a string or null: {:?}",
        pane
    );
}

#[test]
fn ps_table_contains_expected_columns() {
    build_bin("slopd");
    build_bin("slopctl");

    let Some(env) = TestEnv::new(Some(&["sleep", "infinity"])) else {
        eprintln!("skipping: tmux not found");
        return;
    };

    let slopd = env.spawn_slopd();

    let run_output = env.slopctl(&["run"]);
    assert!(
        run_output.status.success(),
        "slopctl run failed: {:?}",
        run_output
    );
    let pane_id = String::from_utf8_lossy(&run_output.stdout)
        .trim()
        .to_string();

    // Give the pane a title with a leading status glyph, as a real agent would; ps
    // must surface it in the TITLE column with the glyph stripped (normalized).
    let _ = env
        .tmux
        .tmux()
        .args(["select-pane", "-t", &pane_id, "-T", "✳ my test title"])
        .output()
        .expect("set pane title");

    let output = env.slopctl(&["ps"]);

    kill_slopd(slopd);

    assert!(output.status.success(), "slopctl ps failed: {:?}", output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("PANE"), "missing PANE column: {}", stdout);
    assert!(
        stdout.contains("CREATED"),
        "missing CREATED column: {}",
        stdout
    );
    assert!(
        stdout.contains("LAST_ACTIVE"),
        "missing LAST_ACTIVE column: {}",
        stdout
    );
    assert!(
        stdout.contains("SESSION"),
        "missing SESSION column: {}",
        stdout
    );
    assert!(stdout.contains("STATE"), "missing STATE column: {}", stdout);
    assert!(
        stdout.contains("WORKING_DIR"),
        "missing WORKING_DIR column: {}",
        stdout
    );
    assert!(stdout.contains("TITLE"), "missing TITLE column: {}", stdout);
    assert!(
        stdout.contains("my test title"),
        "missing normalized pane title: {}",
        stdout
    );
    assert!(
        !stdout.contains('✳'),
        "status glyph should be stripped from the title: {}",
        stdout
    );
    assert!(
        stdout.contains(&pane_id),
        "missing pane_id in output: {}",
        stdout
    );
    assert!(
        stdout.contains("ago") || stdout.contains("now"),
        "missing time in output: {}",
        stdout
    );
}

#[test]
fn ps_json_filter_by_tag() {
    build_bin("slopd");
    build_bin("slopctl");

    let Some(env) = TestEnv::new(Some(&["sleep", "infinity"])) else {
        eprintln!("skipping: tmux not found");
        return;
    };

    let slopd = env.spawn_slopd();

    // Spawn a pane and tag it
    let run_output = env.slopctl(&["run"]);
    assert!(
        run_output.status.success(),
        "slopctl run failed: {:?}",
        run_output
    );
    let pane_id = String::from_utf8_lossy(&run_output.stdout)
        .trim()
        .to_string();
    assert!(!pane_id.is_empty(), "slopctl run returned empty pane_id");

    let tag_output = env.slopctl(&["tag", &pane_id, "testlabel"]);
    assert!(
        tag_output.status.success(),
        "slopctl tag failed: {:?}",
        tag_output
    );

    // ps --json --filter tag=testlabel should include our pane
    let filtered = env.slopctl(&["ps", "--json", "--filter", "tag=testlabel"]);
    assert!(
        filtered.status.success(),
        "slopctl ps --json --filter failed: {:?}",
        filtered
    );
    let stdout = String::from_utf8_lossy(&filtered.stdout);
    let panes: Vec<serde_json::Value> = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("not valid JSON: {}\noutput: {}", e, stdout));
    assert_eq!(
        panes.len(),
        1,
        "expected exactly one pane with tag=testlabel, got {}",
        panes.len()
    );
    assert_eq!(panes[0]["pane_id"], pane_id);
    assert!(
        panes[0]["created_at"].is_number(),
        "created_at must be a number"
    );
    let tags = panes[0]["tags"].as_array().expect("tags must be an array");
    assert!(
        tags.iter().any(|t| t == "testlabel"),
        "tags must contain 'testlabel', got {:?}",
        tags
    );

    // ps --json --filter tag=other should return empty array
    let none = env.slopctl(&["ps", "--json", "--filter", "tag=other"]);
    assert!(
        none.status.success(),
        "slopctl ps --json --filter tag=other failed: {:?}",
        none
    );
    let stdout2 = String::from_utf8_lossy(&none.stdout);
    let panes2: Vec<serde_json::Value> =
        serde_json::from_str(stdout2.trim()).unwrap_or_else(|e| panic!("not valid JSON: {}", e));
    assert!(
        panes2.is_empty(),
        "expected empty array for unmatched filter"
    );

    kill_slopd(slopd);
}

#[test]
fn ps_working_dir_reflects_start_directory() {
    build_bin("slopd");
    build_bin("slopctl");

    let work_dir = tempfile::tempdir().unwrap();

    let Some(env) = TestEnv::new_with_start_directory(
        Some(&["sleep", "infinity"]),
        work_dir.path().to_str().unwrap(),
    ) else {
        eprintln!("skipping: tmux not found");
        return;
    };

    let slopd = env.spawn_slopd();

    let run_output = env.slopctl(&["run"]);
    assert!(
        run_output.status.success(),
        "slopctl run failed: {:?}",
        run_output
    );
    let pane_id = String::from_utf8_lossy(&run_output.stdout)
        .trim()
        .to_string();
    assert!(!pane_id.is_empty(), "slopctl run returned empty pane_id");

    // Give the pane a moment to start so pane_current_path is populated.
    std::thread::sleep(std::time::Duration::from_millis(200));

    let output = env.slopctl(&["ps", "--json"]);

    kill_slopd(slopd);

    assert!(
        output.status.success(),
        "slopctl ps --json failed: {:?}",
        output
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let panes: Vec<serde_json::Value> = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("output is not valid JSON: {}\noutput was: {}", e, stdout));

    let pane = panes
        .iter()
        .find(|p| p["pane_id"] == pane_id)
        .unwrap_or_else(|| {
            panic!(
                "spawned pane {} not found in ps --json output: {}",
                pane_id, stdout
            )
        });

    let working_dir = pane["working_dir"].as_str().unwrap_or_else(|| {
        panic!(
            "working_dir must be a string, got: {:?}",
            pane["working_dir"]
        )
    });

    assert_eq!(
        std::fs::canonicalize(working_dir).unwrap_or_else(|_| working_dir.into()),
        std::fs::canonicalize(work_dir.path()).unwrap(),
        "working_dir in ps --json should match the configured start_directory"
    );
}

#[test]
fn ps_working_dir_reflects_per_run_start_directory() {
    build_bin("slopd");
    build_bin("slopctl");

    let work_dir = tempfile::tempdir().unwrap();

    let Some(env) = TestEnv::new(Some(&["sleep", "infinity"])) else {
        eprintln!("skipping: tmux not found");
        return;
    };

    let slopd = env.spawn_slopd();

    let run_output = env.slopctl(&["run", "-c", work_dir.path().to_str().unwrap()]);
    assert!(
        run_output.status.success(),
        "slopctl run failed: {:?}",
        run_output
    );
    let pane_id = String::from_utf8_lossy(&run_output.stdout)
        .trim()
        .to_string();
    assert!(!pane_id.is_empty(), "slopctl run returned empty pane_id");

    // Give the pane a moment to start so pane_current_path is populated.
    std::thread::sleep(std::time::Duration::from_millis(200));

    let output = env.slopctl(&["ps", "--json"]);

    kill_slopd(slopd);

    assert!(
        output.status.success(),
        "slopctl ps --json failed: {:?}",
        output
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let panes: Vec<serde_json::Value> = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("output is not valid JSON: {}\noutput was: {}", e, stdout));

    let pane = panes
        .iter()
        .find(|p| p["pane_id"] == pane_id)
        .unwrap_or_else(|| {
            panic!(
                "spawned pane {} not found in ps --json output: {}",
                pane_id, stdout
            )
        });

    let working_dir = pane["working_dir"].as_str().unwrap_or_else(|| {
        panic!(
            "working_dir must be a string, got: {:?}",
            pane["working_dir"]
        )
    });

    assert_eq!(
        std::fs::canonicalize(working_dir).unwrap_or_else(|_| working_dir.into()),
        std::fs::canonicalize(work_dir.path()).unwrap(),
        "working_dir in ps --json should match the --start-directory flag"
    );
}

#[test]
fn status_with_slopd_running() {
    build_bin("slopd");

    let Some(env) = TestEnv::new(None) else {
        eprintln!("skipping: tmux not found");
        return;
    };

    let slopd = env.spawn_slopd();

    let output = env.slopctl(&["status"]);

    assert!(
        output.status.success(),
        "slopctl exited with failure: {:?}",
        output
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("uptime:"), "unexpected output: {}", stdout);

    let json_output = env.slopctl(&["status", "--json"]);
    assert!(
        json_output.status.success(),
        "slopctl status --json failed: {:?}",
        json_output
    );
    let state: serde_json::Value = serde_json::from_slice(&json_output.stdout)
        .unwrap_or_else(|e| panic!("status output is not JSON: {e}"));
    assert!(state["uptime_secs"].is_number());
    assert!(state["subscriber_count"].is_number());
    assert!(state["config_generation"].is_number());

    kill_slopd(slopd);
}

#[test]
fn info_json_does_not_require_a_running_daemon() {
    build_bin("slopctl");
    let runtime_dir = tempfile::tempdir().unwrap();
    let output = Command::new(cargo_bin("slopctl"))
        .args(["info", "--json"])
        .env("XDG_RUNTIME_DIR", runtime_dir.path())
        .output()
        .expect("failed to run slopctl info");
    assert!(output.status.success(), "slopctl info failed: {:?}", output);
    let info: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("info output is not JSON: {e}"));
    assert!(info["version"].is_string());
    assert!(info["commit"].is_string());
    assert!(info["config_path"].is_string());
    assert!(info["socket_path"].is_string());
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("accounts"))
    );
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("listen"))
    );
}

#[test]
fn status_without_slopd_running() {
    let runtime_dir = tempfile::tempdir().unwrap();

    let output = Command::new(cargo_bin("slopctl"))
        .arg("status")
        .env("XDG_RUNTIME_DIR", runtime_dir.path())
        .output()
        .expect("failed to run slopctl");

    assert!(
        !output.status.success(),
        "slopctl should have failed but succeeded"
    );
}

/// slopctl times out when the server accepts the connection but never responds.
#[test]
fn slopctl_times_out_on_unresponsive_server() {
    build_bin("slopctl");

    let runtime_dir = tempfile::tempdir().unwrap();
    let socket_dir = runtime_dir.path().join("slopd");
    std::fs::create_dir_all(&socket_dir).unwrap();
    let socket_path = socket_dir.join("slopd.sock");

    // Create a listener that accepts connections but never responds.
    let listener =
        std::os::unix::net::UnixListener::bind(&socket_path).expect("failed to bind fake socket");

    // Accept connections in a background thread (hold them open, never write).
    let accept_thread = std::thread::spawn(move || {
        let mut conns = Vec::new();
        for stream in listener.incoming() {
            match stream {
                Ok(s) => conns.push(s),
                Err(_) => break,
            }
        }
        conns
    });

    let start = Instant::now();
    let mut child = Command::new(cargo_bin("slopctl"))
        .args(["ps", "--json"])
        .env("XDG_RUNTIME_DIR", runtime_dir.path())
        .env("SLOPCTL_TEST_REQUEST_TIMEOUT_MS", "500")
        .spawn()
        .expect("failed to spawn slopctl");

    // Give slopctl up to 10 seconds to exit on its own (configured for 500ms timeout).
    let deadline = start + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().expect("failed to poll slopctl") {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                child.kill().expect("failed to kill slopctl");
                child.wait().ok();
                drop(accept_thread);
                panic!(
                    "slopctl hung for {:?} — it should time out on its own",
                    start.elapsed()
                );
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let elapsed = start.elapsed();

    drop(accept_thread);

    assert!(!status.success(), "slopctl should have failed");
    assert!(
        elapsed < Duration::from_secs(10),
        "slopctl took {:?} — should time out much sooner",
        elapsed,
    );
}
