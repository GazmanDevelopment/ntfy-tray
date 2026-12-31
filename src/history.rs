//! The list of recent messages shown in the window, kept on this PC so it survives a restart.
//! It holds message text, so it lives in the local (non-roaming) profile folder and can be switched off or cleared.

use crate::config::write_atomic;
use crate::protocol::Note;
use anyhow::{Context, Result};
use std::path::Path;

#[derive(Debug, Default)]
pub struct History {
    /// Oldest first.
    items: Vec<Note>,
    limit: usize,
    unread: usize,
    dirty: bool,
}

impl History {
    pub fn new(limit: usize) -> Self {
        Self { items: Vec::new(), limit: limit.max(1), unread: 0, dirty: false }
    }

    /// A missing or unreadable file gives an empty history. It is only a convenience, so it never blocks start-up.
    pub fn load(path: &Path, limit: usize) -> Self {
        let mut h = Self::new(limit);
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(items) = serde_json::from_str::<Vec<Note>>(&text)
        {
            h.items = items;
            h.trim();
        }
        h
    }

    pub fn save(&mut self, path: &Path) -> Result<()> {
        let text = serde_json::to_vec(&self.items).context("cannot serialise the history")?;
        write_atomic(path, &text)?;
        self.dirty = false;
        Ok(())
    }

    /// False if this message is already in the list.
    pub fn push(&mut self, note: Note) -> bool {
        if self.items.iter().any(|n| n.server_id == note.server_id && n.id == note.id) {
            return false;
        }
        self.items.push(note);
        self.unread += 1;
        self.dirty = true;
        self.trim();
        true
    }

    fn trim(&mut self) {
        if self.items.len() > self.limit {
            let excess = self.items.len() - self.limit;
            self.items.drain(..excess);
            self.dirty = true;
        }
        self.unread = self.unread.min(self.items.len());
    }

    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit.max(1);
        self.trim();
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.unread = 0;
        self.dirty = true;
    }

    pub fn newest_first(&self) -> impl Iterator<Item = &Note> {
        self.items.iter().rev()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn unread(&self) -> usize {
        self.unread
    }

    pub fn mark_read(&mut self) {
        self.unread = 0;
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Every distinct topic in the list, for the filter box.
    pub fn topics(&self) -> Vec<String> {
        let mut t: Vec<String> = self.items.iter().map(|n| n.topic.clone()).collect();
        t.sort();
        t.dedup();
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn note(id: &str, time: i64) -> Note {
        Note {
            server_id: "s".into(),
            server_name: "Home".into(),
            topic: "t".into(),
            id: id.into(),
            time,
            title: None,
            message: format!("message {id}"),
            priority: 3,
            tags: vec![],
            click: None,
            actions: vec![],
        }
    }

    #[test]
    fn duplicates_are_ignored_and_the_newest_come_first() {
        let mut h = History::new(10);
        assert!(h.push(note("a", 1)));
        assert!(h.push(note("b", 2)));
        assert!(!h.push(note("a", 1)));
        let ids: Vec<&str> = h.newest_first().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);
        assert_eq!(h.unread(), 2);
        h.mark_read();
        assert_eq!(h.unread(), 0);
    }

    #[test]
    fn the_same_id_on_another_server_is_a_different_message() {
        let mut h = History::new(10);
        h.push(note("a", 1));
        let mut other = note("a", 1);
        other.server_id = "s2".into();
        assert!(h.push(other));
    }

    #[test]
    fn the_oldest_are_dropped_at_the_limit() {
        let mut h = History::new(3);
        for i in 0..6 {
            h.push(note(&format!("m{i}"), i));
        }
        let ids: Vec<&str> = h.newest_first().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["m5", "m4", "m3"]);
        h.set_limit(1);
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn it_survives_a_restart_and_a_damaged_file_is_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let mut h = History::new(10);
        h.push(note("a", 1));
        h.save(&path).unwrap();
        assert!(!h.is_dirty());
        let back = History::load(&path, 10);
        assert_eq!(back.len(), 1);
        assert_eq!(back.unread(), 0);

        std::fs::write(&path, "{ not json").unwrap();
        assert!(History::load(&path, 10).is_empty());
        assert!(History::load(&dir.path().join("missing.json"), 10).is_empty());
    }

    #[test]
    fn clearing_empties_everything() {
        let mut h = History::new(10);
        h.push(note("a", 1));
        h.clear();
        assert!(h.is_empty());
        assert_eq!(h.unread(), 0);
        assert!(h.is_dirty());
    }
}
