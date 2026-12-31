//! Owns the background network work: one task per enabled server, restarted whenever the settings change.

use crate::config::{Config, Server, normalise_url, validate_topic};
use crate::secrets::SecretStore;
use crate::stream::{self, ConnStatus, CoreEvent, Shared, SubscribeSpec};
use anyhow::Result;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub struct Core {
    rt: tokio::runtime::Runtime,
    sh: Arc<Shared>,
    secrets: Arc<dyn SecretStore>,
    running: Vec<(String, CancellationToken)>,
}

impl Core {
    pub fn new(sh: Arc<Shared>, secrets: Arc<dyn SecretStore>) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("ntfy-net").enable_all().build()?;
        Ok(Self { rt, sh, secrets, running: Vec::new() })
    }

    /// Stops every connection and starts the ones the settings ask for.
    pub fn apply(&mut self, cfg: &Config) {
        self.stop();
        for server in &cfg.servers {
            if !server.enabled || server.active_topics().is_empty() {
                self.sh.send(CoreEvent::Status { server_id: server.id.clone(), status: ConnStatus::Stopped });
                continue;
            }
            match self.spec_for(server, None) {
                Ok(spec) => {
                    let token = CancellationToken::new();
                    self.running.push((server.id.clone(), token.clone()));
                    self.rt.spawn(stream::run(spec, self.sh.clone(), token));
                }
                Err(reason) => self.sh.send(CoreEvent::Status { server_id: server.id.clone(), status: ConnStatus::Invalid { reason } }),
            }
        }
    }

    fn spec_for(&self, server: &Server, typed: Option<String>) -> Result<SubscribeSpec, String> {
        build_spec(self.secrets.as_ref(), server, typed)
    }

    pub fn check(&self, server: Server, typed_secret: Option<String>) {
        let id = server.id.clone();
        match self.spec_for(&server, typed_secret) {
            Ok(spec) => {
                let sh = self.sh.clone();
                self.rt.spawn(async move {
                    let (ok, text) = stream::check_server(spec, sh.timing.clone()).await;
                    sh.send(CoreEvent::TestResult { server_id: id, ok, text });
                });
            }
            Err(text) => self.sh.send(CoreEvent::TestResult { server_id: id, ok: false, text }),
        }
    }

    pub fn send_test(&self, server: Server, topic: String, typed_secret: Option<String>) {
        let id = server.id.clone();
        match self.spec_for(&server, typed_secret) {
            Ok(spec) => {
                let sh = self.sh.clone();
                self.rt.spawn(async move {
                    let (ok, text) = stream::send_test(spec, topic, sh.timing.clone()).await;
                    sh.send(CoreEvent::TestResult { server_id: id, ok, text });
                });
            }
            Err(text) => self.sh.send(CoreEvent::TestResult { server_id: id, ok: false, text }),
        }
    }

    pub fn stop(&mut self) {
        for (server_id, token) in self.running.drain(..) {
            token.cancel();
            self.sh.send(CoreEvent::Status { server_id, status: ConnStatus::Stopped });
        }
    }
}

/// `typed` is a sign-in the user has typed but not saved yet. It wins over the saved one.
/// Everything that ends up in a request address is checked here, whatever the settings file says.
fn build_spec(secrets: &dyn SecretStore, server: &Server, typed: Option<String>) -> Result<SubscribeSpec, String> {
    let base = normalise_url(&server.url)?;
    if let Some(t) = server.topics.iter().find(|t| validate_topic(&t.name).is_err()) {
        let shown: String = t.name.chars().filter(|c| !c.is_control()).take(20).collect();
        return Err(format!("the topic '{shown}' is not valid: use only letters, digits, - and _"));
    }
    let secret = match typed {
        Some(s) if !s.is_empty() => Some(s),
        _ => secrets.get(&server.id).map_err(|e| e.to_string())?,
    };
    Ok(SubscribeSpec { server: server.clone(), base, secret })
}

impl Drop for Core {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Topic;
    use crate::secrets::MemoryStore;

    fn server(url: &str, topics: &[&str]) -> Server {
        Server {
            id: "s1".into(),
            url: url.into(),
            topics: topics.iter().map(|n| Topic { name: n.to_string(), ..Topic::default() }).collect(),
            ..Server::default()
        }
    }

    #[test]
    fn a_good_server_gets_a_clean_address_and_its_saved_sign_in() {
        let secrets = MemoryStore::default();
        secrets.set("s1", "saved").unwrap();
        let spec = build_spec(&secrets, &server("https://ntfy.sh/", &["a", "b"]), None).unwrap();
        assert_eq!(spec.base, "https://ntfy.sh");
        assert_eq!(spec.secret.as_deref(), Some("saved"));
        // what was typed but not yet saved wins; an empty box does not wipe the saved one
        assert_eq!(
            build_spec(&secrets, &server("https://ntfy.sh", &["a"]), Some("typed".into())).unwrap().secret.as_deref(),
            Some("typed")
        );
        assert_eq!(build_spec(&secrets, &server("https://ntfy.sh", &["a"]), Some(String::new())).unwrap().secret.as_deref(), Some("saved"));
    }

    #[test]
    fn odd_topic_names_or_addresses_from_a_hand_edited_file_never_reach_a_request() {
        let secrets = MemoryStore::default();
        for bad in ["a/b", "../x", "a,b", "a?x=1", "a b", ""] {
            let err = build_spec(&secrets, &server("https://ntfy.sh", &["ok", bad]), None).unwrap_err();
            assert!(err.contains("not valid"), "{bad}: {err}");
        }
        assert!(build_spec(&secrets, &server("file:///c:/x", &["a"]), None).is_err());
        assert!(build_spec(&secrets, &server("https://user:pw@ntfy.sh", &["a"]), None).is_err());
    }
}
