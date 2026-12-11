//! Durable pane lifecycle storage.
//!
//! The storage hierarchy is rooted in the configured tmux target (socket plus
//! session name), so independent slopd instances never share recovery state.
//! Inside that target, one append-only JSONL file is used for each tmux session
//! incarnation, identified by the tmux server boot UUID and `#{session_id}`.
//! Pane metadata is appended only when it changes; a compact checkpoint names
//! the pane records that form the current backup. Pane deaths and revivals live
//! in the same journal and are retained indefinitely.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct GenerationKey {
    pub tmux_boot_id: String,
    pub tmux_session_id: String,
}

impl GenerationKey {
    fn file_name(&self) -> String {
        format!(
            "{}-{}.jsonl",
            hex(self.tmux_boot_id.as_bytes()),
            hex(self.tmux_session_id.as_bytes())
        )
    }

    pub(crate) fn display(&self) -> String {
        format!("{}:{}", self.tmux_boot_id, self.tmux_session_id)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum JournalEvent {
    Generation {
        version: u32,
        started_at: u64,
        tmux_boot_id: String,
        tmux_session_id: String,
    },
    Pane {
        at: u64,
        pane: libslop::PaneInfo,
    },
    Checkpoint {
        at: u64,
        pane_ids: Vec<String>,
    },
    Destroyed {
        entry: libslop::GraveEntry,
    },
    Revived {
        at: u64,
        grave_id: String,
        pane_id: String,
        tmux_boot_id: String,
        tmux_session_id: String,
    },
    RestoreResolved {
        at: u64,
        source: GenerationKey,
        action: String,
    },
}

#[derive(Default)]
struct GenerationState {
    key: Option<GenerationKey>,
    started_at: u64,
    pane_versions: HashMap<String, libslop::PaneInfo>,
    checkpoint: Vec<libslop::PaneInfo>,
    has_checkpoint: bool,
    graves: Vec<libslop::GraveEntry>,
    revivals: Vec<(String, u64, String)>,
    resolved_sources: HashSet<GenerationKey>,
}

struct CurrentState {
    generation: GenerationKey,
    file: File,
    pane_versions: HashMap<String, libslop::PaneInfo>,
    checkpoint: Vec<libslop::PaneInfo>,
}

/// Whether two pane snapshots describe the same durable recovery state.
///
/// Activity, runtime state, and title are useful live/forensic metadata, but
/// `restore_panes` does not consume them. Comparing the full `PaneInfo` would
/// therefore append a pane body and checkpoint whenever tmux activity changed.
fn same_recovery_metadata(a: &libslop::PaneInfo, b: &libslop::PaneInfo) -> bool {
    a.pane_id == b.pane_id
        && a.created_at == b.created_at
        && a.session_id == b.session_id
        && a.parent_pane_id == b.parent_pane_id
        && a.tags == b.tags
        && a.working_dir == b.working_dir
        && a.transcript_path == b.transcript_path
        && a.account == b.account
        && a.backend == b.backend
}

fn same_recovery_checkpoint(a: &[libslop::PaneInfo], b: &[libslop::PaneInfo]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_recovery_metadata(a, b))
}

pub(crate) struct LifecycleJournal {
    root: PathBuf,
    // Control sockets can differ while the managed tmux target is identical.
    // Own the whole target, including atomic compaction/rename, for our lifetime.
    _writer_lock: File,
    current: Mutex<CurrentState>,
    generation_refresh: tokio::sync::Mutex<()>,
}

impl Drop for LifecycleJournal {
    fn drop(&mut self) {
        // Explicitly unlock the open file description before closing the fd so
        // any concurrent fork() in another thread (before its exec() closes
        // O_CLOEXEC fds) cannot transiently keep the flock held.
        unsafe {
            libc::flock(self._writer_lock.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

impl LifecycleJournal {
    pub(crate) fn open(
        config: &libslop::SlopdConfig,
        generation: GenerationKey,
        started_at: u64,
    ) -> Result<Self, String> {
        let root = target_root(config);
        Self::open_at(root, generation, started_at)
    }

    fn open_at(root: PathBuf, generation: GenerationKey, started_at: u64) -> Result<Self, String> {
        let generations = root.join("generations");
        std::fs::create_dir_all(&generations).map_err(|e| {
            format!(
                "failed to create lifecycle journal {}: {e}",
                generations.display()
            )
        })?;
        let lock_path = root.join("writer.lock");
        let writer_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|e| {
                format!(
                    "failed to open lifecycle writer lock {}: {e}",
                    lock_path.display()
                )
            })?;
        if unsafe { libc::flock(writer_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(format!(
                "failed to lock lifecycle target {} (another daemon may own it): {}",
                root.display(),
                std::io::Error::last_os_error()
            ));
        }
        let (file, state) = open_generation(&generations, &generation, started_at)?;
        Ok(Self {
            root,
            _writer_lock: writer_lock,
            current: Mutex::new(CurrentState {
                generation,
                file,
                pane_versions: state.pane_versions,
                checkpoint: state.checkpoint,
            }),
            generation_refresh: tokio::sync::Mutex::new(()),
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn current_generation(&self) -> GenerationKey {
        self.current.lock().unwrap().generation.clone()
    }

    pub(crate) async fn lock_generation_refresh(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.generation_refresh.lock().await
    }

    /// Switch after slopd recreates its managed tmux session while remaining
    /// alive. A daemon restart against the same session simply re-opens the same
    /// generation file.
    pub(crate) fn switch_generation(
        &self,
        generation: GenerationKey,
        started_at: u64,
    ) -> Result<(), String> {
        let mut current = self.current.lock().unwrap();
        if current.generation == generation {
            return Ok(());
        }
        let (file, state) =
            open_generation(&self.root.join("generations"), &generation, started_at)?;
        *current = CurrentState {
            generation,
            file,
            pane_versions: state.pane_versions,
            checkpoint: state.checkpoint,
        };
        Ok(())
    }

    /// Record a backup checkpoint. Pane bodies are appended only when their
    /// recovery metadata changed; an unchanged periodic backup performs only an
    /// fdatasync and adds no journal growth.
    pub(crate) fn checkpoint(&self, mut panes: Vec<libslop::PaneInfo>) -> Result<usize, String> {
        panes.retain(|pane| pane.session_id.is_some());
        panes.sort_by(|a, b| a.pane_id.cmp(&b.pane_id));
        let mut current = self.current.lock().unwrap();
        if same_recovery_checkpoint(&current.checkpoint, &panes) {
            current
                .file
                .sync_data()
                .map_err(|e| format!("failed to sync lifecycle journal: {e}"))?;
            let count = panes.len();
            // Keep the freshest live/forensic fields available to a death record
            // without persisting them as recovery-state changes.
            current.checkpoint = panes;
            return Ok(count);
        }

        let at = now();
        for pane in &panes {
            let recovery_metadata_unchanged = current
                .pane_versions
                .get(&pane.pane_id)
                .is_some_and(|previous| same_recovery_metadata(previous, pane));
            if !recovery_metadata_unchanged {
                append_event(
                    &mut current.file,
                    &JournalEvent::Pane {
                        at,
                        pane: pane.clone(),
                    },
                )?;
                current
                    .pane_versions
                    .insert(pane.pane_id.clone(), pane.clone());
            }
        }
        append_event(
            &mut current.file,
            &JournalEvent::Checkpoint {
                at,
                pane_ids: panes.iter().map(|pane| pane.pane_id.clone()).collect(),
            },
        )?;
        current
            .file
            .sync_data()
            .map_err(|e| format!("failed to sync lifecycle journal: {e}"))?;
        let live_ids: HashSet<&str> = panes.iter().map(|pane| pane.pane_id.as_str()).collect();
        current
            .pane_versions
            .retain(|pane_id, _| live_ids.contains(pane_id.as_str()));
        current.checkpoint = panes;
        Ok(current.checkpoint.len())
    }

    pub(crate) fn checkpoint_pane(&self, pane_id: &str) -> Option<libslop::PaneInfo> {
        self.current
            .lock()
            .unwrap()
            .checkpoint
            .iter()
            .find(|pane| pane.pane_id == pane_id)
            .cloned()
    }

    pub(crate) fn record_destroyed(&self, entry: libslop::GraveEntry) -> Result<(), String> {
        let mut current = self.current.lock().unwrap();
        append_event(&mut current.file, &JournalEvent::Destroyed { entry })?;
        current
            .file
            .sync_data()
            .map_err(|e| format!("failed to sync pane grave record: {e}"))
    }

    pub(crate) fn record_revived(&self, grave_id: &str, pane_id: &str) -> Result<(), String> {
        let mut current = self.current.lock().unwrap();
        let generation = current.generation.clone();
        append_event(
            &mut current.file,
            &JournalEvent::Revived {
                at: now(),
                grave_id: grave_id.to_string(),
                pane_id: pane_id.to_string(),
                tmux_boot_id: generation.tmux_boot_id,
                tmux_session_id: generation.tmux_session_id,
            },
        )?;
        current
            .file
            .sync_data()
            .map_err(|e| format!("failed to sync pane revival record: {e}"))
    }

    pub(crate) fn resolve_restore(
        &self,
        source: &GenerationKey,
        action: &str,
    ) -> Result<(), String> {
        let mut current = self.current.lock().unwrap();
        // Restoring a live generation's own checkpoint does not consume its
        // reboot backup. The generation can continue recording new checkpoints.
        if *source == current.generation {
            return Ok(());
        }
        append_event(
            &mut current.file,
            &JournalEvent::RestoreResolved {
                at: now(),
                source: source.clone(),
                action: action.to_string(),
            },
        )?;
        current
            .file
            .sync_data()
            .map_err(|e| format!("failed to sync restore resolution: {e}"))
    }

    /// Latest checkpoint from an older, not-yet-consumed generation. This is
    /// the reboot restore point and remains discoverable across daemon restarts
    /// without a separate `.pending` marker.
    pub(crate) fn pending_restore(
        &self,
    ) -> Result<Option<(GenerationKey, Vec<libslop::PaneInfo>)>, String> {
        self.latest_checkpoint(false, true)
    }

    /// Restore source for an explicit `slopctl restore`: use a pending older
    /// generation when one exists, otherwise the current generation's latest
    /// checkpoint (preserving the historical backup→kill→restore workflow).
    pub(crate) fn manual_restore_source(
        &self,
    ) -> Result<Option<(GenerationKey, Vec<libslop::PaneInfo>)>, String> {
        if let Some(source) = self.pending_restore()? {
            return Ok(Some(source));
        }
        self.latest_checkpoint(true, false)
    }

    fn latest_checkpoint(
        &self,
        include_current: bool,
        unresolved_only: bool,
    ) -> Result<Option<(GenerationKey, Vec<libslop::PaneInfo>)>, String> {
        self.flush()?;
        let current = self.current_generation();
        let generations = self.read_generations()?;
        let resolved: HashSet<GenerationKey> = generations
            .iter()
            .flat_map(|generation| generation.resolved_sources.iter().cloned())
            .collect();
        for generation in generations.iter().rev() {
            let Some(key) = generation.key.as_ref() else {
                continue;
            };
            if !include_current && *key == current {
                continue;
            }
            if unresolved_only && resolved.contains(key) {
                continue;
            }
            // A freshly recreated session may checkpoint its empty live set
            // before the user resolves an older recovery point. That empty
            // generation is not itself useful to restore and must not hide the
            // older non-empty checkpoint.
            if unresolved_only && generation.checkpoint.is_empty() {
                continue;
            }
            if generation.has_checkpoint {
                return Ok(Some((key.clone(), generation.checkpoint.clone())));
            }
        }
        Ok(None)
    }

    pub(crate) fn graveyard(
        &self,
        boot: Option<i32>,
        limit: usize,
    ) -> Result<Vec<libslop::GraveEntry>, String> {
        self.graveyard_page(boot, limit, &libslop::GraveyardFilter::default(), None)
            .map(|(entries, _)| entries)
    }

    pub(crate) fn graveyard_page(
        &self,
        boot: Option<i32>,
        limit: usize,
        filter: &libslop::GraveyardFilter,
        cursor: Option<&str>,
    ) -> Result<(Vec<libslop::GraveEntry>, Option<String>), String> {
        if boot.is_some_and(|boot| boot > 0) {
            return Err("--boot must be 0 (current) or a negative generation offset".into());
        }
        self.flush()?;
        let generations = self.read_generations()?;
        let selected = select_generations(&generations, &self.current_generation(), boot)?;
        let mut revived: HashMap<String, (u64, String)> = HashMap::new();
        for generation in &generations {
            for (grave_id, at, pane_id) in &generation.revivals {
                revived.insert(grave_id.clone(), (*at, pane_id.clone()));
            }
        }
        let mut entries: Vec<libslop::GraveEntry> = selected
            .into_iter()
            .flat_map(|generation| generation.graves.iter().cloned())
            .collect();
        for entry in &mut entries {
            if let Some((at, pane_id)) = revived.get(&entry.grave_id) {
                entry.revived_at = Some(*at);
                entry.revived_as = Some(pane_id.clone());
            }
        }
        entries.sort_by(|a, b| {
            b.destroyed_at
                .cmp(&a.destroyed_at)
                .then_with(|| b.grave_id.cmp(&a.grave_id))
        });
        entries.retain(|entry| {
            filter
                .account
                .as_deref()
                .is_none_or(|account| entry.pane.account == account)
                && filter
                    .backend
                    .is_none_or(|backend| entry.pane.backend == backend)
                && filter
                    .tags_all
                    .iter()
                    .all(|tag| entry.pane.tags.contains(tag))
                && (!filter.unrevived_only || entry.revived_at.is_none())
                && filter
                    .destroyed_after
                    .is_none_or(|after| entry.destroyed_at >= after)
        });
        if let Some(cursor) = cursor {
            let (destroyed_at, grave_id) = decode_graveyard_cursor(cursor)?;
            entries.retain(|entry| {
                entry.destroyed_at < destroyed_at
                    || (entry.destroyed_at == destroyed_at && entry.grave_id.as_str() < grave_id)
            });
        }
        let has_more = entries.len() > limit;
        entries.truncate(limit);
        let next_cursor = has_more
            .then(|| entries.last())
            .flatten()
            .map(|entry| encode_graveyard_cursor(entry.destroyed_at, &entry.grave_id));
        Ok((entries, next_cursor))
    }

    pub(crate) fn select_grave(
        &self,
        target: Option<&str>,
        boot: Option<i32>,
    ) -> Result<libslop::GraveEntry, String> {
        let entries = self.graveyard(boot, usize::MAX)?;
        let mut matches: Vec<libslop::GraveEntry> = match target {
            None => entries
                .into_iter()
                .filter(|entry| entry.revived_at.is_none())
                .take(1)
                .collect(),
            Some(target) if target.starts_with('%') => entries
                .into_iter()
                .filter(|entry| entry.pane.pane_id == target)
                .collect(),
            Some(target) => entries
                .into_iter()
                .filter(|entry| entry.grave_id.starts_with(target))
                .collect(),
        };
        if matches.is_empty() {
            return Err(match target {
                Some(target) => format!("no graveyard entry matches {target:?}"),
                None => "the graveyard has no unrevived panes".to_string(),
            });
        }
        if matches.len() > 1 {
            let candidates = matches
                .iter()
                .take(8)
                .map(|entry| {
                    format!(
                        "\n  {} ({} {}, boot {} session {})",
                        entry.grave_id,
                        entry.pane.pane_id,
                        entry.pane.pane_title.as_deref().unwrap_or("untitled"),
                        entry.tmux_boot_id,
                        entry.tmux_session_id,
                    )
                })
                .collect::<String>();
            let omitted = matches.len().saturating_sub(8);
            let omitted = if omitted == 0 {
                String::new()
            } else {
                format!("\n  ... and {omitted} more")
            };
            return Err(format!(
                "graveyard target is ambiguous; use a full grave ID, a longer unique grave-ID prefix, or a pane ID with --boot:{candidates}{omitted}"
            ));
        }
        let entry = matches.remove(0);
        if let Some(pane_id) = &entry.revived_as {
            return Err(format!(
                "grave {} was already revived as {}; kill that pane to create a new grave entry",
                &entry.grave_id[..entry.grave_id.len().min(8)],
                pane_id
            ));
        }
        Ok(entry)
    }

    /// Import the old single-manifest format as a synthetic previous
    /// generation. This is intentionally called only for the default tmux
    /// target, so a secondary daemon cannot accidentally adopt the main
    /// instance's old manifest.
    pub(crate) fn import_legacy(
        &self,
        panes: Vec<libslop::PaneInfo>,
        started_at: u64,
    ) -> Result<bool, String> {
        if panes.is_empty() || self.read_generations()?.len() > 1 {
            return Ok(false);
        }
        let generations_dir = self.root.join("generations");
        let key = GenerationKey {
            tmux_boot_id: "legacy-manifest".to_string(),
            tmux_session_id: "$legacy".to_string(),
        };
        let path = generations_dir.join(key.file_name());
        if path.exists() {
            return Ok(false);
        }
        let mut file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .read(true)
            .open(&path)
            .map_err(|e| format!("failed to create legacy journal {}: {e}", path.display()))?;
        append_event(
            &mut file,
            &JournalEvent::Generation {
                version: 1,
                started_at,
                tmux_boot_id: key.tmux_boot_id,
                tmux_session_id: key.tmux_session_id,
            },
        )?;
        let at = now();
        for pane in &panes {
            append_event(
                &mut file,
                &JournalEvent::Pane {
                    at,
                    pane: pane.clone(),
                },
            )?;
        }
        append_event(
            &mut file,
            &JournalEvent::Checkpoint {
                at,
                pane_ids: panes.into_iter().map(|pane| pane.pane_id).collect(),
            },
        )?;
        file.sync_data()
            .map_err(|e| format!("failed to sync imported legacy manifest: {e}"))?;
        Ok(true)
    }

    fn flush(&self) -> Result<(), String> {
        self.current
            .lock()
            .unwrap()
            .file
            .sync_data()
            .map_err(|e| format!("failed to sync lifecycle journal: {e}"))
    }

    fn read_generations(&self) -> Result<Vec<GenerationState>, String> {
        let dir = self.root.join("generations");
        let mut generations = Vec::new();
        for entry in std::fs::read_dir(&dir)
            .map_err(|e| format!("failed to read journal directory {}: {e}", dir.display()))?
        {
            let entry = entry.map_err(|e| format!("failed to read journal entry: {e}"))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            generations.push(read_generation(&path)?);
        }
        generations.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| match (a.key.as_ref(), b.key.as_ref()) {
                    (Some(a), Some(b)) if a.tmux_boot_id == b.tmux_boot_id => {
                        tmux_session_number(&a.tmux_session_id)
                            .cmp(&tmux_session_number(&b.tmux_session_id))
                            .then_with(|| a.tmux_session_id.cmp(&b.tmux_session_id))
                    }
                    (a, b) => a
                        .map(GenerationKey::display)
                        .cmp(&b.map(GenerationKey::display)),
                })
        });
        Ok(generations)
    }

    /// Atomically rewrite generation journals with bounded grave history while
    /// preserving every checkpoint and restore-resolution record.
    pub(crate) fn compact(
        &self,
        max_age_secs: Option<u64>,
        max_entries: Option<usize>,
    ) -> Result<usize, String> {
        if max_age_secs.is_none() && max_entries.is_none() {
            return Ok(0);
        }
        let mut current = self.current.lock().unwrap();
        current
            .file
            .sync_data()
            .map_err(|error| format!("failed to sync lifecycle journal: {error}"))?;
        let generations = self.read_generations()?;
        let cutoff = max_age_secs.map(|age| now().saturating_sub(age));
        let mut retained = generations
            .iter()
            .flat_map(|generation| generation.graves.iter())
            .filter(|grave| cutoff.is_none_or(|cutoff| grave.destroyed_at >= cutoff))
            .collect::<Vec<_>>();
        retained.sort_by(|a, b| {
            b.destroyed_at
                .cmp(&a.destroyed_at)
                .then_with(|| b.grave_id.cmp(&a.grave_id))
        });
        if let Some(limit) = max_entries {
            retained.truncate(limit);
        }
        let retained_ids = retained
            .iter()
            .map(|grave| grave.grave_id.clone())
            .collect::<HashSet<_>>();
        drop(retained);
        let before = generations
            .iter()
            .map(|generation| generation.graves.len())
            .sum::<usize>();
        if retained_ids.len() == before {
            return Ok(0);
        }
        let dir = self.root.join("generations");
        for generation in generations {
            let Some(key) = generation.key.as_ref() else {
                continue;
            };
            let path = dir.join(key.file_name());
            let mut file = atomic_write_file::AtomicWriteFile::options()
                .open(&path)
                .map_err(|error| format!("failed to compact {}: {error}", path.display()))?;
            write_compacted_event(
                &mut file,
                &JournalEvent::Generation {
                    version: 1,
                    started_at: generation.started_at,
                    tmux_boot_id: key.tmux_boot_id.clone(),
                    tmux_session_id: key.tmux_session_id.clone(),
                },
            )?;
            if generation.has_checkpoint {
                let at = now();
                for pane in &generation.checkpoint {
                    write_compacted_event(
                        &mut file,
                        &JournalEvent::Pane {
                            at,
                            pane: pane.clone(),
                        },
                    )?;
                }
                write_compacted_event(
                    &mut file,
                    &JournalEvent::Checkpoint {
                        at,
                        pane_ids: generation
                            .checkpoint
                            .iter()
                            .map(|pane| pane.pane_id.clone())
                            .collect(),
                    },
                )?;
            }
            for grave in generation
                .graves
                .into_iter()
                .filter(|grave| retained_ids.contains(grave.grave_id.as_str()))
            {
                write_compacted_event(&mut file, &JournalEvent::Destroyed { entry: grave })?;
            }
            for (grave_id, at, pane_id) in generation
                .revivals
                .into_iter()
                .filter(|(grave_id, _, _)| retained_ids.contains(grave_id.as_str()))
            {
                write_compacted_event(
                    &mut file,
                    &JournalEvent::Revived {
                        at,
                        grave_id,
                        pane_id,
                        tmux_boot_id: key.tmux_boot_id.clone(),
                        tmux_session_id: key.tmux_session_id.clone(),
                    },
                )?;
            }
            for source in generation.resolved_sources {
                write_compacted_event(
                    &mut file,
                    &JournalEvent::RestoreResolved {
                        at: now(),
                        source,
                        action: "journal_compaction".into(),
                    },
                )?;
            }
            file.commit()
                .map_err(|error| format!("failed to commit {}: {error}", path.display()))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("failed to protect {}: {error}", path.display()))?;
        }
        let current_path = dir.join(current.generation.file_name());
        current.file = libslop::jsonl::open(&current_path)
            .map_err(|error| format!("failed to reopen {}: {error}", current_path.display()))?;
        Ok(before.saturating_sub(retained_ids.len()))
    }
}

fn write_compacted_event(file: &mut impl Write, event: &JournalEvent) -> Result<(), String> {
    serde_json::to_writer(&mut *file, event)
        .map_err(|error| format!("failed to serialize compacted lifecycle event: {error}"))?;
    file.write_all(b"\n")
        .map_err(|error| format!("failed to write compacted lifecycle event: {error}"))
}

fn encode_graveyard_cursor(destroyed_at: u64, grave_id: &str) -> String {
    format!("{destroyed_at}:{grave_id}")
}

fn decode_graveyard_cursor(cursor: &str) -> Result<(u64, &str), String> {
    let Some((destroyed_at, grave_id)) = cursor.split_once(':') else {
        return Err("invalid graveyard cursor".into());
    };
    let destroyed_at = destroyed_at
        .parse()
        .map_err(|_| "invalid graveyard cursor")?;
    if grave_id.is_empty() {
        return Err("invalid graveyard cursor".into());
    }
    Ok((destroyed_at, grave_id))
}

fn target_root(config: &libslop::SlopdConfig) -> PathBuf {
    target_root_at(config, &libslop::state_dir().join("slopd"))
}

fn target_root_at(config: &libslop::SlopdConfig, base: &Path) -> PathBuf {
    let socket = match config.tmux.socket.as_deref() {
        Some(socket) => {
            let expanded = libslop::expand_path(socket);
            if expanded.is_absolute() {
                expanded.to_string_lossy().into_owned()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(expanded)
                    .to_string_lossy()
                    .into_owned()
            }
        }
        None => "default".to_string(),
    };
    base.join("tmux-targets")
        .join(hex(socket.as_bytes()))
        .join(hex(config.tmux.session().as_bytes()))
}

fn open_generation(
    dir: &Path,
    generation: &GenerationKey,
    started_at: u64,
) -> Result<(File, GenerationState), String> {
    std::fs::create_dir_all(dir).map_err(|e| {
        format!(
            "failed to create generation directory {}: {e}",
            dir.display()
        )
    })?;
    let path = dir.join(generation.file_name());
    let exists = path.exists();
    let mut file = libslop::jsonl::open(&path)
        .map_err(|e| format!("failed to open lifecycle journal {}: {e}", path.display()))?;
    if !exists || file.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
        append_event(
            &mut file,
            &JournalEvent::Generation {
                version: 1,
                started_at,
                tmux_boot_id: generation.tmux_boot_id.clone(),
                tmux_session_id: generation.tmux_session_id.clone(),
            },
        )?;
        file.sync_data()
            .map_err(|e| format!("failed to sync generation header: {e}"))?;
    }
    let state = read_generation(&path)?;
    Ok((file, state))
}

fn read_generation(path: &Path) -> Result<GenerationState, String> {
    let mut state = GenerationState::default();
    libslop::jsonl::replay(path, |event: JournalEvent| match event {
        JournalEvent::Generation {
            started_at,
            tmux_boot_id,
            tmux_session_id,
            ..
        } => {
            state.started_at = started_at;
            state.key = Some(GenerationKey {
                tmux_boot_id,
                tmux_session_id,
            });
        }
        JournalEvent::Pane { pane, .. } => {
            state.pane_versions.insert(pane.pane_id.clone(), pane);
        }
        JournalEvent::Checkpoint { pane_ids, .. } => {
            state.checkpoint = pane_ids
                .iter()
                .filter_map(|pane_id| state.pane_versions.get(pane_id).cloned())
                .collect();
            let live_ids: HashSet<&str> = pane_ids.iter().map(String::as_str).collect();
            state
                .pane_versions
                .retain(|pane_id, _| live_ids.contains(pane_id.as_str()));
            state.has_checkpoint = true;
        }
        JournalEvent::Destroyed { entry } => state.graves.push(entry),
        JournalEvent::Revived {
            at,
            grave_id,
            pane_id,
            ..
        } => state.revivals.push((grave_id, at, pane_id)),
        JournalEvent::RestoreResolved { source, .. } => {
            // Older daemons also marked same-generation manual restores as
            // resolved, hiding every later checkpoint after a reboot.
            if state.key.as_ref() != Some(&source) {
                state.resolved_sources.insert(source);
            }
        }
    })
    .map_err(|e| format!("failed to read lifecycle journal {}: {e}", path.display()))?;
    Ok(state)
}

fn select_generations<'a>(
    generations: &'a [GenerationState],
    current: &GenerationKey,
    boot: Option<i32>,
) -> Result<Vec<&'a GenerationState>, String> {
    let Some(offset) = boot else {
        return Ok(generations.iter().collect());
    };
    let current_index = generations
        .iter()
        .position(|generation| generation.key.as_ref() == Some(current))
        .ok_or_else(|| "current tmux generation is missing from the journal".to_string())?;
    let index = current_index as i64 + offset as i64;
    if index < 0 || index >= generations.len() as i64 {
        return Err(format!("no tmux generation exists at --boot {offset}"));
    }
    Ok(vec![&generations[index as usize]])
}

fn append_event(file: &mut File, event: &JournalEvent) -> Result<(), String> {
    libslop::jsonl::append(file, event)
        .map_err(|e| format!("failed to append lifecycle event: {e}"))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn tmux_session_number(id: &str) -> Option<u64> {
    id.strip_prefix('$').and_then(|number| number.parse().ok())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(id: &str, session: &str) -> libslop::PaneInfo {
        libslop::PaneInfo {
            pane_id: id.to_string(),
            created_at: 1,
            last_active: 2,
            session_id: Some(session.to_string()),
            parent_pane_id: None,
            tags: vec![],
            state: libslop::PaneState::Ready,
            detailed_state: libslop::PaneDetailedState::Ready,
            working_dir: Some("/tmp".to_string()),
            transcript_path: None,
            account: libslop::DEFAULT_ACCOUNT.to_string(),
            backend: libslop::Backend::Claude,
            pane_title: Some("test".to_string()),
            provider_attributes: None,
        }
    }

    fn config(dir: &Path, session: &str) -> libslop::SlopdConfig {
        let path = dir.join(format!("{session}.toml"));
        std::fs::write(
            &path,
            format!(
                "[tmux]\nsocket = {:?}\nsession = {:?}\n",
                dir.join("tmux.sock"),
                session
            ),
        )
        .unwrap();
        libslop::SlopdConfig::load_from(&path)
    }

    fn open(
        dir: &Path,
        config: &libslop::SlopdConfig,
        generation: GenerationKey,
        started_at: u64,
    ) -> LifecycleJournal {
        LifecycleJournal::open_at(
            target_root_at(config, &dir.join("state")),
            generation,
            started_at,
        )
        .unwrap()
    }

    fn grave(journal: &LifecycleJournal, id: &str, pane_id: &str, session: &str, at: u64) {
        let generation = journal.current_generation();
        journal
            .record_destroyed(libslop::GraveEntry {
                grave_id: id.to_string(),
                tmux_boot_id: generation.tmux_boot_id,
                tmux_session_id: generation.tmux_session_id,
                destroyed_at: at,
                cause: "deliberate_kill".to_string(),
                detected_by: "kill_rpc".to_string(),
                pane: pane(pane_id, session),
                revived_at: None,
                revived_as: None,
            })
            .unwrap();
    }

    #[test]
    fn checkpoint_after_partial_death_record_remains_replayable() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let key = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, key.clone(), 1);
        journal.checkpoint(vec![pane("%1", "first")]).unwrap();
        // A disk-full death write can leave this prefix without restarting the
        // daemon. A later successful checkpoint must not concatenate onto it.
        journal
            .current
            .lock()
            .unwrap()
            .file
            .write_all(b"{\"event\":\"destroyed\",\"entry\":{\"grave_id\":\"partial")
            .unwrap();
        let expected = vec![pane("%1", "first"), pane("%2", "second")];
        journal.checkpoint(expected.clone()).unwrap();
        assert_eq!(
            journal.manual_restore_source().unwrap().unwrap().1,
            expected
        );
        drop(journal);
        let reopened = open(dir.path(), &config, key, 1);
        assert_eq!(
            reopened.manual_restore_source().unwrap().unwrap().1,
            expected
        );
    }

    #[test]
    fn one_writer_per_target_even_with_different_control_sockets() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let root = target_root_at(&config, &dir.path().join("state"));
        let key = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = LifecycleJournal::open_at(root.clone(), key.clone(), 1).unwrap();
        journal.checkpoint(vec![pane("%1", "session")]).unwrap();
        // A different control socket bypasses the daemon's existing socket lock,
        // but still must not share this journal or race its atomic compaction.
        let error = LifecycleJournal::open_at(root.clone(), key.clone(), 1)
            .err()
            .unwrap();
        assert!(error.contains("failed to lock lifecycle target"), "{error}");
        let other_generation = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$2".into(),
        };
        assert!(LifecycleJournal::open_at(root.clone(), other_generation, 2).is_err());
        drop(journal);
        let reopened = LifecycleJournal::open_at(root, key, 1).unwrap();
        assert_eq!(
            reopened.manual_restore_source().unwrap().unwrap().1,
            vec![pane("%1", "session")]
        );
    }

    #[test]
    fn checkpoint_does_not_append_when_snapshot_is_unchanged() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let key = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, key, 1);
        journal.checkpoint(vec![pane("%1", "s1")]).unwrap();
        let path = std::fs::read_dir(journal.root().join("generations"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let before = std::fs::metadata(&path).unwrap().len();
        journal.checkpoint(vec![pane("%1", "s1")]).unwrap();
        assert_eq!(before, std::fs::metadata(path).unwrap().len());
    }

    #[test]
    fn checkpoint_ignores_non_recovery_pane_changes() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let key = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, key, 1);
        let original = pane("%1", "s1");
        journal.checkpoint(vec![original.clone()]).unwrap();
        let path = std::fs::read_dir(journal.root().join("generations"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let before = std::fs::metadata(&path).unwrap().len();

        let mut changed = original;
        changed.last_active += 1;
        changed.state = libslop::PaneState::Busy;
        changed.detailed_state = libslop::PaneDetailedState::BusyToolUse;
        changed.pane_title = Some("new live title".to_string());
        journal.checkpoint(vec![changed.clone()]).unwrap();

        assert_eq!(before, std::fs::metadata(path).unwrap().len());
        assert_eq!(journal.checkpoint_pane("%1"), Some(changed));
    }

    #[test]
    fn checkpoint_appends_when_recovery_metadata_changes() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let key = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, key, 1);
        let original = pane("%1", "s1");
        journal.checkpoint(vec![original.clone()]).unwrap();
        let path = std::fs::read_dir(journal.root().join("generations"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let before = std::fs::metadata(&path).unwrap().len();

        let mut changed = original;
        changed.session_id = Some("s2".to_string());
        journal.checkpoint(vec![changed]).unwrap();

        assert!(std::fs::metadata(path).unwrap().len() > before);
    }

    #[test]
    fn tmux_target_namespaces_are_distinct() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let a = config(dir.path(), "one");
        let b = config(dir.path(), "two");
        let state = dir.path().join("state");
        assert_ne!(target_root_at(&a, &state), target_root_at(&b, &state));

        let mut other_socket = config(dir.path(), "one");
        other_socket.tmux.socket = Some(dir.path().join("other.sock"));
        assert_ne!(
            target_root_at(&a, &state),
            target_root_at(&other_socket, &state)
        );
    }

    #[test]
    fn reused_pane_ids_are_disambiguated_by_generation() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let first = GenerationKey {
            tmux_boot_id: "boot-a".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, first, 1);
        grave(&journal, "grave-a", "%7", "session-a", 10);

        let second = GenerationKey {
            tmux_boot_id: "boot-b".into(),
            tmux_session_id: "$1".into(),
        };
        journal.switch_generation(second, 2).unwrap();
        grave(&journal, "grave-b", "%7", "session-b", 20);

        let all = journal.graveyard(None, 10).unwrap();
        assert_eq!(all.len(), 2);
        assert_ne!(all[0].tmux_boot_id, all[1].tmux_boot_id);
        assert!(journal.select_grave(Some("%7"), None).is_err());
        assert_eq!(
            journal.select_grave(Some("%7"), Some(0)).unwrap().grave_id,
            "grave-b"
        );
        assert_eq!(
            journal.select_grave(Some("%7"), Some(-1)).unwrap().grave_id,
            "grave-a"
        );
    }

    #[test]
    fn graveyard_filters_before_paginating() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let key = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, key, 1);
        for index in 0..6 {
            let mut pane = pane(&format!("%{index}"), &format!("session-{index}"));
            if index % 2 == 0 {
                pane.account = "selected".into();
                pane.backend = libslop::Backend::Codex;
                pane.tags.push("owned".into());
            }
            let generation = journal.current_generation();
            journal
                .record_destroyed(libslop::GraveEntry {
                    grave_id: format!("grave-{index}"),
                    tmux_boot_id: generation.tmux_boot_id,
                    tmux_session_id: generation.tmux_session_id,
                    destroyed_at: 10 + index,
                    cause: "deliberate_kill".into(),
                    detected_by: "kill_rpc".into(),
                    pane,
                    revived_at: None,
                    revived_as: None,
                })
                .unwrap();
        }
        journal.record_revived("grave-2", "%20").unwrap();

        let filter = libslop::GraveyardFilter {
            account: Some("selected".into()),
            backend: Some(libslop::Backend::Codex),
            tags_all: vec!["owned".into()],
            unrevived_only: true,
            destroyed_after: Some(10),
        };
        let (first, cursor) = journal.graveyard_page(None, 1, &filter, None).unwrap();
        assert_eq!(first[0].grave_id, "grave-4");
        let (second, cursor) = journal
            .graveyard_page(None, 1, &filter, cursor.as_deref())
            .unwrap();
        assert_eq!(second[0].grave_id, "grave-0");
        assert!(cursor.is_none());
    }

    #[test]
    fn compaction_bounds_graves_and_preserves_recovery_state() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let first = GenerationKey {
            tmux_boot_id: "boot-a".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, first.clone(), 1);
        journal.checkpoint(vec![pane("%1", "recover-me")]).unwrap();
        grave(&journal, "old", "%2", "old-session", 10);
        grave(&journal, "middle", "%3", "middle-session", 20);

        let second = GenerationKey {
            tmux_boot_id: "boot-b".into(),
            tmux_session_id: "$2".into(),
        };
        journal.switch_generation(second.clone(), 2).unwrap();
        grave(&journal, "new", "%4", "new-session", 30);

        assert_eq!(journal.compact(None, Some(2)).unwrap(), 1);
        assert_eq!(
            journal
                .graveyard(None, 10)
                .unwrap()
                .into_iter()
                .map(|entry| entry.grave_id)
                .collect::<Vec<_>>(),
            vec!["new", "middle"]
        );
        assert_eq!(journal.pending_restore().unwrap().unwrap().0, first);

        grave(&journal, "after", "%5", "after-session", 40);
        drop(journal);
        let reopened = open(dir.path(), &config, second, 2);
        assert_eq!(reopened.graveyard(None, 10).unwrap()[0].grave_id, "after");
        assert_eq!(
            reopened.pending_restore().unwrap().unwrap().1[0].pane_id,
            "%1"
        );
    }

    #[test]
    fn ambiguous_uuid_v7_prefix_lists_actionable_full_ids() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let key = GenerationKey {
            tmux_boot_id: "dd427521-a4db-49b3-844a-4ed3d6f75f3d".into(),
            tmux_session_id: "$0".into(),
        };
        let journal = open(dir.path(), &config, key, 1);
        let ids = [
            "019fe160-fd0e-7603-9dd9-d4719fadcf98",
            "019fe160-f53f-7e21-a814-457d32feac67",
            "019fe160-c68b-7d03-92a1-a3726458a5eb",
        ];
        for (index, id) in ids.iter().enumerate() {
            grave(
                &journal,
                id,
                &format!("%{}", index + 1),
                &format!("session-{index}"),
                index as u64,
            );
        }

        let error = journal.select_grave(Some("019fe160"), None).unwrap_err();
        assert!(error.contains("longer unique grave-ID prefix"));
        assert!(error.contains("pane ID with --boot"));
        for id in ids {
            assert!(error.contains(id), "candidate must show full ID: {error}");
        }
        assert_eq!(
            journal.select_grave(Some(ids[0]), None).unwrap().grave_id,
            ids[0]
        );
    }

    #[test]
    fn restore_resolution_survives_daemon_reopen() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let first = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$9".into(),
        };
        let journal = open(dir.path(), &config, first.clone(), 1);
        journal.checkpoint(vec![pane("%4", "session")]).unwrap();
        let second = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$10".into(),
        };
        journal.switch_generation(second.clone(), 2).unwrap();
        assert_eq!(journal.pending_restore().unwrap().unwrap().0, first);
        journal.resolve_restore(&first, "manual_restore").unwrap();
        drop(journal);

        let reopened = open(dir.path(), &config, second, 2);
        assert!(reopened.pending_restore().unwrap().is_none());
    }

    #[test]
    fn current_generation_restore_preserves_reboot_checkpoint() {
        for update_checkpoint in [false, true] {
            let dir = libsloptest::tempfile::tempdir().unwrap();
            let config = config(dir.path(), "slopd");
            let first = GenerationKey {
                tmux_boot_id: "boot-a".into(),
                tmux_session_id: "$0".into(),
            };
            let journal = open(dir.path(), &config, first.clone(), 1);
            let mut expected = vec![pane("%4", "session")];
            journal.checkpoint(expected.clone()).unwrap();
            journal.resolve_restore(&first, "manual_restore").unwrap();
            if update_checkpoint {
                expected.push(pane("%5", "later-session"));
                journal.checkpoint(expected.clone()).unwrap();
            }
            drop(journal);

            let second = GenerationKey {
                tmux_boot_id: "boot-b".into(),
                tmux_session_id: "$0".into(),
            };
            let reopened = open(dir.path(), &config, second, 2);
            assert_eq!(
                reopened.pending_restore().unwrap(),
                Some((first, expected)),
                "a manual restore within the live generation must not consume its reboot backup"
            );
        }
    }

    #[test]
    fn legacy_self_resolution_does_not_consume_reboot_checkpoint() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let first = GenerationKey {
            tmux_boot_id: "boot-a".into(),
            tmux_session_id: "$0".into(),
        };
        let journal = open(dir.path(), &config, first.clone(), 1);
        let expected = vec![pane("%4", "session")];
        journal.checkpoint(expected.clone()).unwrap();
        // Older daemons wrote a resolution naming their own still-live
        // generation, even when restore skipped every already-running pane.
        append_event(
            &mut journal.current.lock().unwrap().file,
            &JournalEvent::RestoreResolved {
                at: now(),
                source: first.clone(),
                action: "manual_restore".into(),
            },
        )
        .unwrap();
        drop(journal);

        let second = GenerationKey {
            tmux_boot_id: "boot-b".into(),
            tmux_session_id: "$0".into(),
        };
        let reopened = open(dir.path(), &config, second, 2);
        assert_eq!(
            reopened.pending_restore().unwrap(),
            Some((first, expected)),
            "existing self-resolution records must not hide a recovery checkpoint"
        );
    }

    #[test]
    fn empty_new_generation_does_not_hide_older_restore_point() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let first = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, first.clone(), 1);
        journal.checkpoint(vec![pane("%4", "session")]).unwrap();
        journal
            .switch_generation(
                GenerationKey {
                    tmux_boot_id: "boot".into(),
                    tmux_session_id: "$2".into(),
                },
                2,
            )
            .unwrap();
        journal.checkpoint(Vec::new()).unwrap();
        journal
            .switch_generation(
                GenerationKey {
                    tmux_boot_id: "boot".into(),
                    tmux_session_id: "$3".into(),
                },
                3,
            )
            .unwrap();

        assert_eq!(journal.pending_restore().unwrap().unwrap().0, first);
    }

    #[test]
    fn legacy_manifest_import_becomes_a_pending_checkpoint_once() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let current = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, current, 2);
        assert!(
            journal
                .import_legacy(vec![pane("%4", "session")], 1)
                .unwrap()
        );
        assert!(
            !journal
                .import_legacy(vec![pane("%4", "session")], 1)
                .unwrap()
        );

        let (source, panes) = journal.pending_restore().unwrap().unwrap();
        assert_eq!(source.tmux_boot_id, "legacy-manifest");
        assert_eq!(panes, vec![pane("%4", "session")]);
    }

    #[test]
    fn incomplete_final_json_line_is_ignored() {
        use std::io::Write;
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let config = config(dir.path(), "slopd");
        let key = GenerationKey {
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$1".into(),
        };
        let journal = open(dir.path(), &config, key.clone(), 1);
        journal.checkpoint(vec![pane("%4", "session")]).unwrap();
        let path = std::fs::read_dir(journal.root().join("generations"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        drop(journal);
        write!(
            std::fs::OpenOptions::new().append(true).open(path).unwrap(),
            "{{\"event\":\"pane\""
        )
        .unwrap();

        let reopened = open(dir.path(), &config, key.clone(), 1);
        assert_eq!(
            reopened.manual_restore_source().unwrap().unwrap().1,
            vec![pane("%4", "session")]
        );
        reopened
            .checkpoint(vec![pane("%4", "session"), pane("%5", "other")])
            .unwrap();
        drop(reopened);
        let reopened = open(dir.path(), &config, key, 1);
        assert_eq!(reopened.current.lock().unwrap().checkpoint.len(), 2);
    }
}
