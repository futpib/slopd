//! Pure tag-derived agent scopes.
//!
//! Each scope `<name>` maps 1-to-1 to the slopd pane tag `scope-<name>`
//! (following existing `slopd` hyphenated prefix conventions such as
//! `chat-<uuid>` and `acp-scope-<...>`). There is no separate scope state file:
//! membership and the set of active scopes are derived directly from `scope-*`
//! tags stored on tmux panes and worker VMs, so everything survives `slopd`
//! and `slopd-mcp` restarts automatically.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, Weak};

const MAX_SCOPE_NAME_LEN: usize = crate::TagLimits::TMUX_MAX_TAG_LENGTH - SCOPE_TAG_PREFIX.len();

/// Sentinel passed as `scope` on a tool call to force an explicit unscoped call
/// even when the caller's stateful MCP session has an active scope.
pub(crate) const UNSCOPED_SENTINEL: &str = "*";

pub(crate) const SCOPE_TAG_PREFIX: &str = "scope-";
pub(crate) const SCOPE_EVENTS_URI_PREFIX: &str = "slopd://scopes/";
pub(crate) const SCOPE_EVENTS_URI_SUFFIX: &str = "/events";

pub(crate) fn scope_tag(scope_name: &str) -> String {
    format!("{SCOPE_TAG_PREFIX}{scope_name}")
}

pub(crate) fn scope_name_from_tag(tag: &str) -> Option<&str> {
    let name = tag.strip_prefix(SCOPE_TAG_PREFIX)?;
    (validate_scope_name(name).ok()? == name).then_some(name)
}

pub(crate) fn scope_events_uri(scope_name: &str) -> String {
    format!("{SCOPE_EVENTS_URI_PREFIX}{scope_name}{SCOPE_EVENTS_URI_SUFFIX}")
}

pub(crate) fn parse_scope_events_uri(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix(SCOPE_EVENTS_URI_PREFIX)?;
    let name = rest.strip_suffix(SCOPE_EVENTS_URI_SUFFIX)?;
    (validate_scope_name(name).ok()? == name).then_some(name)
}

pub(crate) fn validate_scope_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SCOPE_NAME_LEN {
        return Err(format!(
            "scope name must be 1..={MAX_SCOPE_NAME_LEN} characters"
        ));
    }
    let normalized = trimmed.to_ascii_lowercase();
    let mut chars = normalized.chars();
    let Some(first) = chars.next() else {
        return Err("scope name must not be empty".into());
    };
    if !first.is_ascii_alphanumeric() {
        return Err(format!(
            "invalid scope name {raw:?}: must start with a letter or digit and contain only a-z, 0-9, '-', or '_'"
        ));
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') {
        return Err(format!(
            "invalid scope name {raw:?}: must contain only a-z, 0-9, '-', or '_'"
        ));
    }
    libslop::tag_option_name(&scope_tag(&normalized))?;
    Ok(normalized)
}

/// True iff `tags` contains `scope-<scope_name>`.
pub(crate) fn matches_scope(scope_name: &str, tags: &[String]) -> bool {
    let wanted = scope_tag(scope_name);
    tags.iter().any(|tag| tag == &wanted)
}

/// All scope names present in `tags`, sorted and deduplicated.
pub(crate) fn scopes_for_tags(tags: &[String]) -> Vec<String> {
    let set: BTreeSet<String> = tags
        .iter()
        .filter_map(|tag| scope_name_from_tag(tag).map(str::to_owned))
        .collect();
    set.into_iter().collect()
}

/// All distinct scope names present across a set of panes, sorted.
pub(crate) fn scopes_from_panes(panes: &[libslop::PaneInfo]) -> Vec<String> {
    let set: BTreeSet<String> = panes
        .iter()
        .flat_map(|pane| pane.tags.iter())
        .filter_map(|tag| scope_name_from_tag(tag).map(str::to_owned))
        .collect();
    set.into_iter().collect()
}

/// Tracks active stateful MCP sessions' scope cells so `rename_scope` keeps
/// them pointing at the renamed scope.
#[derive(Clone, Default)]
pub(crate) struct SessionScopes(Arc<Mutex<Vec<Weak<ScopeCell>>>>);
type ScopeCell = Mutex<Option<String>>;

impl SessionScopes {
    pub(crate) fn new_cell(&self) -> Arc<Mutex<Option<String>>> {
        let cell = Arc::new(Mutex::new(None));
        let mut sessions = self.0.lock().unwrap_or_else(|lock| lock.into_inner());
        sessions.retain(|w| w.strong_count() > 0);
        sessions.push(Arc::downgrade(&cell));
        cell
    }

    pub(crate) fn rename_active(&self, old_name: &str, new_name: &str) {
        let mut sessions = self.0.lock().unwrap_or_else(|lock| lock.into_inner());
        sessions.retain(|weak| {
            if let Some(cell) = weak.upgrade() {
                let mut guard = cell.lock().unwrap_or_else(|lock| lock.into_inner());
                if guard.as_deref() == Some(old_name) {
                    *guard = Some(new_name.to_owned());
                }
                true
            } else {
                false
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_name_validation_and_tag_round_trip() {
        assert_eq!(validate_scope_name("work").unwrap(), "work");
        assert_eq!(
            validate_scope_name("Pet_Projects-2").unwrap(),
            "pet_projects-2"
        );
        assert!(validate_scope_name("").is_err());
        assert!(validate_scope_name("*").is_err());
        assert!(validate_scope_name("-bad").is_err());
        assert!(validate_scope_name("has space").is_err());

        assert_eq!(scope_tag("work"), "scope-work");
        assert_eq!(scope_name_from_tag("scope-work"), Some("work"));
        assert_eq!(scope_name_from_tag("slopd-mcp"), None);
        assert_eq!(scope_name_from_tag("scope-"), None);
        assert_eq!(scope_name_from_tag("scope-Work"), None);
        assert_eq!(parse_scope_events_uri("slopd://scopes/Work/events"), None);
        let longest = "a".repeat(MAX_SCOPE_NAME_LEN);
        assert!(validate_scope_name(&longest).is_ok());
        assert!(validate_scope_name(&(longest + "a")).is_err());

        let tags = vec!["slopd-mcp".into(), "scope-work".into(), "scope-pets".into()];
        assert!(matches_scope("work", &tags));
        assert!(matches_scope("pets", &tags));
        assert!(!matches_scope("tooling", &tags));
        assert_eq!(
            scopes_for_tags(&tags),
            vec!["pets".to_string(), "work".to_string()]
        );
    }

    #[test]
    fn rename_updates_active_session_cells() {
        let sessions = SessionScopes::default();
        let cell = sessions.new_cell();
        *cell.lock().unwrap() = Some("work".into());
        sessions.rename_active("work", "archive");
        assert_eq!(cell.lock().unwrap().as_deref(), Some("archive"));
    }
}
