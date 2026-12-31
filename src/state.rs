//! Where each server's stream had got to, so a restart (or waking from sleep) picks up without missing or repeating messages.

use crate::config::write_atomic;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// How many message ids to keep for the latest second. ntfy resends messages stamped at the resume time itself.
const IDS_KEPT: usize = 50;

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    since: HashMap<String, i64>,
    /// Ids of the messages stamped exactly at `since`, so they are not announced a second time after a restart.
    ids: HashMap<String, Vec<String>>,
}

pub struct StateStore {
    path: Option<PathBuf>,
    saved: Mutex<Saved>,
}

impl StateStore {
    pub fn load(path: PathBuf) -> Self {
        let saved = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Saved>(&t).ok()).unwrap_or_default();
        Self { path: Some(path), saved: Mutex::new(saved) }
    }

    /// Nothing is written to disk. For tests.
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self { path: None, saved: Mutex::new(Saved::default()) }
    }

    pub fn since(&self, server_id: &str) -> Option<i64> {
        self.saved.lock().unwrap().since.get(server_id).copied()
    }

    /// Ids already handled at the resume time.
    pub fn recent_ids(&self, server_id: &str) -> Vec<String> {
        self.saved.lock().unwrap().ids.get(server_id).cloned().unwrap_or_default()
    }

    /// Moves the resume point forward only, and saves it.
    pub fn advance(&self, server_id: &str, time: i64) {
        self.record(server_id, time, None);
    }

    /// Notes a message (when there is one) and moves the resume point forward only. Saves when anything changed.
    pub fn record(&self, server_id: &str, time: i64, id: Option<&str>) {
        let mut saved = self.saved.lock().unwrap();
        let current = saved.since.get(server_id).copied().unwrap_or(i64::MIN);
        if time < current {
            return;
        }
        let mut changed = false;
        if time > current {
            saved.since.insert(server_id.to_string(), time);
            saved.ids.remove(server_id);
            changed = true;
        }
        if let Some(id) = id {
            let ids = saved.ids.entry(server_id.to_string()).or_default();
            if !ids.iter().any(|x| x == id) {
                if ids.len() >= IDS_KEPT {
                    ids.remove(0);
                }
                ids.push(id.to_string());
                changed = true;
            }
        }
        if changed {
            self.write(&saved);
        }
    }

    pub fn forget(&self, server_id: &str) {
        let mut saved = self.saved.lock().unwrap();
        let had = saved.since.remove(server_id).is_some() | saved.ids.remove(server_id).is_some();
        if had {
            self.write(&saved);
        }
    }

    fn write(&self, saved: &Saved) {
        if let (Some(path), Ok(text)) = (&self.path, serde_json::to_vec(saved)) {
            let _ = write_atomic(path, &text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_resume_point_only_moves_forward_and_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let s = StateStore::load(path.clone());
        assert_eq!(s.since("a"), None);
        s.advance("a", 100);
        s.advance("a", 50);
        s.advance("a", 120);
        assert_eq!(s.since("a"), Some(120));
        assert_eq!(StateStore::load(path.clone()).since("a"), Some(120));
        s.forget("a");
        assert_eq!(StateStore::load(path).since("a"), None);
    }

    #[test]
    fn ids_at_the_resume_second_are_kept_and_cleared_when_time_moves_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let s = StateStore::load(path.clone());
        s.record("a", 100, Some("m1"));
        s.record("a", 100, Some("m2"));
        s.record("a", 100, Some("m1"));
        s.record("a", 90, Some("old"));
        assert_eq!(StateStore::load(path.clone()).recent_ids("a"), vec!["m1", "m2"]);
        s.record("a", 101, Some("m3"));
        assert_eq!(StateStore::load(path).recent_ids("a"), vec!["m3"]);
    }

    #[test]
    fn a_damaged_file_means_start_from_now() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(StateStore::load(path).since("a"), None);
    }
}
