//! Optional, one-shot continuation of turns interrupted by a machine reboot.
//!
//! Checkpoints intentionally reuse pane bodies across activity changes. A
//! saved "busy" can be hours out of date. Keep just the outstanding turns in
//! the same writer-locked target directory and update them on live edges.
//! This file never supplies restore identities or stores prompts.

use super::*;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Destination {
    generation: journal::GenerationKey,
    pane_id: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Turn {
    boot_id: String,
    generation: journal::GenerationKey,
    pane_id: String,
    backend: libslop::Backend,
    session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    restoring: Option<Destination>,
}

impl Turn {
    fn matches(&self, source: &journal::GenerationKey, pane: &libslop::PaneInfo) -> bool {
        &self.generation == source
            && self.pane_id == pane.pane_id
            && self.backend == pane.backend
            && Some(self.session_id.as_str()) == pane.session_id.as_deref()
    }

    fn restoring_to(&self, generation: &journal::GenerationKey, pane_id: &str) -> bool {
        self.restoring
            .as_ref()
            .is_some_and(|d| &d.generation == generation && d.pane_id == pane_id)
    }
}

pub(super) struct ActiveTurns {
    journal: LifecycleJournal,
    path: PathBuf,
    boot_id: String,
    first_enable: bool,
    turns: StdMutex<Vec<Turn>>,
}

fn boot_id() -> Option<String> {
    #[cfg(feature = "testing")]
    if let Ok(id) = std::env::var("SLOPD_TEST_BOOT_ID") {
        return uuid::Uuid::parse_str(&id).ok().map(|v| v.to_string());
    }
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    uuid::Uuid::parse_str(id.trim()).ok().map(|v| v.to_string())
}

impl ActiveTurns {
    pub(super) fn open(journal: &LifecycleJournal, enabled: bool) -> Option<Arc<Self>> {
        let path = journal.root().join("active-turns.json");
        let id = enabled.then(boot_id).flatten();
        let Some(boot_id) = id else {
            if enabled {
                warn!("cannot identify the system boot, skipping automatic continuation");
            }
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                warn!("failed to discard old active turns: {e}");
            }
            return None;
        };
        let (turns, first_enable) =
            match std::fs::read(&path).and_then(|b| Ok(serde_json::from_slice(&b)?)) {
                Ok(turns) => (turns, false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), true),
                Err(e) => {
                    warn!("ignoring unreadable active turns: {e}");
                    (Vec::new(), false)
                }
            };
        Some(Arc::new(Self {
            journal: journal.clone(),
            path,
            boot_id,
            first_enable,
            turns: StdMutex::new(turns),
        }))
    }

    pub(super) fn retain_recoverable(
        &self,
        panes: &PaneMap,
        pending: Option<&journal::GenerationKey>,
    ) {
        let generation = self.journal.current_generation();
        let live = panes.snapshot();
        let mut turns = self.turns.lock().unwrap();
        turns.retain(|t| {
            // A tmux loss observed in this boot must not become eligible
            // merely because the user defers manual restore to the next one.
            (Some(&t.generation) == pending && t.boot_id != self.boot_id)
                || (t.generation == generation
                    && t.boot_id == self.boot_id
                    && live.contains(&t.pane_id))
        });
        self.save(&turns);
    }

    fn save(&self, turns: &[Turn]) -> bool {
        let result = (|| -> std::io::Result<()> {
            let mut file = atomic_write_file::AtomicWriteFile::options()
                .mode(0o600)
                .open(&self.path)?;
            serde_json::to_writer(&mut file, turns)?;
            file.commit()
        })();
        if let Err(e) = result {
            // On a failed clear, losing eligibility is safer than leaving
            // an old completed turn armed.
            let _ = std::fs::remove_file(&self.path);
            warn!("failed to persist active turns: {e}");
            return false;
        }
        true
    }

    fn update(&self, pane_id: &str, state: &PaneState, running: bool) {
        let generation = self.journal.current_generation();
        let next = running.then_some(state).and_then(|state| {
            let identity = state.identity.lock().unwrap();
            Some(Turn {
                boot_id: self.boot_id.clone(),
                generation: generation.clone(),
                pane_id: pane_id.to_string(),
                backend: identity.backend,
                session_id: identity.session_id.clone()?,
                restoring: None,
            })
        });
        let mut turns = self.turns.lock().unwrap();
        // Persist a takeover or interrupt during startup, even if slopd
        // restarts before this batch finishes.
        let before = turns.len();
        if state.activity.touched.load(Ordering::Acquire) {
            turns.retain(|t| !t.restoring_to(&generation, pane_id));
        }
        let existing = turns
            .iter()
            .position(|t| t.generation == generation && t.pane_id == pane_id);
        if turns.len() == before && existing.map(|i| &turns[i]) == next.as_ref() {
            return;
        }
        if let Some(i) = existing {
            turns.swap_remove(i);
        }
        if let Some(turn) = next {
            turns.push(turn);
        }
        self.save(&turns);
    }

    // A restart during startup may leave the new pane running. Only accept
    // the exact destination spawned by this checkpoint, never an unrelated
    // live session that happens to have the same backend session ID.
    pub(super) fn bind_restore(
        &self,
        source: &journal::GenerationKey,
        saved: &libslop::PaneInfo,
        pane_id: &str,
    ) {
        let generation = self.journal.current_generation();
        let mut turns = self.turns.lock().unwrap();
        if let Some(turn) = turns.iter_mut().find(|t| t.matches(source, saved)) {
            turn.restoring = Some(Destination {
                generation,
                pane_id: pane_id.to_string(),
            });
            self.save(&turns);
        }
    }

    // Consume before dispatch, including on partial restores. Another reboot
    // can replay the old checkpoint until the last missing session recovers.
    fn claim(&self, source: &journal::GenerationKey, target: &RestoreTarget) -> bool {
        let generation = self.journal.current_generation();
        if source == &generation {
            return false;
        }
        let mut turns = self.turns.lock().unwrap();
        let Some(index) = turns.iter().position(|t| t.matches(source, &target.saved)) else {
            return false;
        };
        let previous = turns.swap_remove(index);
        self.save(&turns)
            && previous.restoring_to(&generation, &target.id)
            && uuid::Uuid::parse_str(&previous.boot_id)
                .is_ok_and(|id| !id.is_nil() && id.to_string() != self.boot_id)
    }
}

#[derive(Default)]
pub(super) struct Activity {
    // A busy indication alone can also be a background compaction or
    // historical transcript replay. Require a witnessed prompt.
    in_turn: AtomicBool,
    // Stays set even if a new prompt finishes while other panes start.
    touched: AtomicBool,
}

impl Activity {
    pub(super) fn in_turn(&self) -> bool {
        self.in_turn.load(Ordering::Acquire)
    }

    pub(super) fn submitted(&self) {
        self.touch();
        self.in_turn.store(true, Ordering::Release);
    }

    pub(super) fn touch(&self) {
        self.touched.store(true, Ordering::Release);
    }
}

impl PaneMap {
    // Re-adopting a running process cannot trigger delivery. Carry its
    // current turn forward so a later, real reboot can still interrupt it.
    pub(super) fn recover_turn(&self, pane_id: &str, saved: Option<&libslop::PaneDetailedState>) {
        let (Some(active), Some(state)) = (&self.active_turns, self.get(pane_id)) else {
            return;
        };
        let generation = active.journal.current_generation();
        let identity = state.identity.lock().unwrap();
        let tracked = active.turns.lock().unwrap().iter().any(|t| {
            t.generation == generation
                && t.pane_id == pane_id
                && t.backend == identity.backend
                && Some(&t.session_id) == identity.session_id.as_ref()
        });
        // A live Codex rollout can independently corroborate a busy tmux
        // pane on first enable. Its last turn is checked again at delivery.
        let codex = active.first_enable && identity.backend == libslop::Backend::Codex;
        drop(identity);
        if (tracked || codex) && saved.is_some_and(|s| s.to_simple() == libslop::PaneState::Busy) {
            state.activity.submitted();
        }
        self.track_turn(pane_id, &state);
    }

    pub(super) fn track_turn(&self, pane_id: &str, state: &PaneState) {
        let status = state.detailed_state.lock().unwrap().to_simple();
        if status == libslop::PaneState::Ready {
            state.activity.in_turn.store(false, Ordering::Release);
        } else if status != libslop::PaneState::BootingUp {
            state.activity.touch();
        }
        if let Some(active) = &self.active_turns {
            let running = status == libslop::PaneState::Busy && state.activity.in_turn();
            active.update(pane_id, state, running);
        }
    }

    pub(super) fn forget_turn(&self, pane_id: &str, state: &PaneState) {
        state.activity.in_turn.store(false, Ordering::Release);
        if let Some(active) = &self.active_turns {
            active.update(pane_id, state, false);
        }
    }

    pub(super) fn continue_restored(
        &self,
        config: &Arc<libslop::SlopdConfig>,
        source: &journal::GenerationKey,
        targets: &[RestoreTarget],
    ) {
        let Some(active) = &self.active_turns else {
            return;
        };
        for target in targets {
            if !active.claim(source, target) || !config.backup.auto_continue_on_restore {
                continue;
            }
            let id = target.id.clone();
            let Some(state) = self.get(&id) else { continue };
            let saved = target.saved.clone();
            let panes = self.clone();
            let config = config.clone();
            tokio::spawn(async move {
                if !ready_for_continue(&config, &id, &state, &saved).await {
                    debug!("backup: skipping continuation of {id} after startup");
                    return;
                }
                let typing = state.type_mutex.lock().await;
                let binding = state.session_binding_mutex.lock().await;
                if !panes
                    .get(&id)
                    .is_some_and(|current| Arc::ptr_eq(&state, &current))
                    || state.activity.touched.load(Ordering::Acquire)
                    || state.runtime().backend() != saved.backend
                    || state.identity.lock().unwrap().session_id != saved.session_id
                    || *state.detailed_state.lock().unwrap() != libslop::PaneDetailedState::Ready
                    || state.retry_state.lock().unwrap().is_some()
                {
                    return;
                }
                drop(binding);
                if submit_auto_continue(&config, &state, &id, "continue", typing).await {
                    info!("backup: continued interrupted turn on pane {id}");
                } else {
                    warn!("backup: continuation was not acknowledged by pane {id}");
                }
            });
        }
    }
}

async fn ready_for_continue(
    config: &libslop::SlopdConfig,
    id: &str,
    state: &PaneState,
    saved: &libslop::PaneInfo,
) -> bool {
    if saved.backend == libslop::Backend::Opencode {
        let Some(oc) = state.opencode() else {
            return false;
        };
        return Some(&oc.session_id) == saved.session_id.as_ref()
            && oc
                .client
                .interrupted_turn(&oc.session_id)
                .await
                .unwrap_or(false);
    }
    // Codex and agy can defer SessionStart until the first new prompt.
    // Do not paste into the shell or a TUI that has not taken the terminal.
    if matches!(
        saved.backend,
        libslop::Backend::Codex | libslop::Backend::Agy
    ) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if state.activity.touched.load(Ordering::Acquire)
                || tokio::time::Instant::now() >= deadline
            {
                return false;
            }
            let Ok(out) = tmux(config)
                .args([
                    "display-message",
                    "-p",
                    "-t",
                    id,
                    "#{pane_dead} #{pane_in_mode} #{pane_tty} #{@slopd_session_id}",
                ])
                .output()
                .await
            else {
                return false;
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let fields = text.split_whitespace().collect::<Vec<_>>();
            let ["0", "0", tty, session] = fields.as_slice() else {
                return false;
            };
            if Some(*session) != saved.session_id.as_deref() {
                return false;
            }
            let ready = if saved.backend == libslop::Backend::Agy {
                *state.detailed_state.lock().unwrap() == libslop::PaneDetailedState::Ready
            } else {
                raw_terminal(tty)
            };
            if ready {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    // A completion or user abort can reach the backend after slopd stopped
    // taking hooks, before tmux shut down. Require the last turn to be open.
    let Some(path) = saved.transcript_path.as_deref() else {
        return false;
    };
    if saved.backend == libslop::Backend::Codex
        && state.transcript_path.lock().unwrap().as_deref() != Some(path)
    {
        return false;
    }
    read_transcript_window(std::path::Path::new(path), None, 1, |_, raw| {
        turn_boundary(saved.backend, &raw)
    })
    .await
    .is_ok_and(|(events, _)| events == [true])
}

/// Ignore records unrelated to starting or ending a turn, including startup
/// metadata appended by the new process.
fn turn_boundary(backend: libslop::Backend, raw: &serde_json::Value) -> Option<bool> {
    use libslop::Backend;
    match backend {
        Backend::Codex if raw["type"] == "event_msg" => match raw["payload"]["type"].as_str()? {
            "task_started" => Some(true),
            "task_complete" | "turn_aborted" | "error" => Some(false),
            _ => None,
        },
        Backend::Claude => match raw["type"].as_str()? {
            "user" => {
                let content = &raw["message"]["content"];
                let text = content.as_str().or_else(|| content[0]["text"].as_str());
                Some(!text.is_some_and(|s| s.starts_with("[Request interrupted by user")))
            }
            "system" if raw["subtype"] == "turn_duration" => Some(false),
            "assistant"
                if matches!(
                    raw["message"]["stop_reason"].as_str(),
                    Some("end_turn" | "stop_sequence" | "max_tokens")
                ) =>
            {
                Some(false)
            }
            "progress"
                if matches!(
                    raw["data"]["hookEvent"].as_str(),
                    Some("Stop" | "StopFailure" | "StopCancelled")
                ) =>
            {
                Some(false)
            }
            _ => None,
        },
        Backend::Grok => {
            let update = raw
                .pointer("/params/update")
                .or_else(|| raw.get("update"))?;
            match update["sessionUpdate"].as_str()? {
                "user_message_chunk" => Some(true),
                "turn_completed" => Some(false),
                _ => None,
            }
        }
        Backend::Agy => match raw["type"].as_str()? {
            "USER_INPUT" => Some(true),
            "PLANNER_RESPONSE"
                if raw["content"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()) =>
            {
                Some(false)
            }
            _ => None,
        },
        _ => None,
    }
}
