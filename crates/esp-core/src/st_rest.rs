//! Loopback client for the few Syncthing REST endpoints `syncthing cli` does not offer (v2.1.7 `cli`
//! has show/debug/operations/errors/config only): folder status, scan, completion, local changes and
//! the event stream. Documented at https://docs.syncthing.net/dev/rest.html. The daemon listens on
//! 127.0.0.1 only and the API key travels in the `X-API-Key` header, never in a URL or on argv.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::time::Duration;

/// One daemon's REST endpoint: loopback port plus API key.
#[derive(Clone)]
pub struct StRest {
    base: String,
    api_key: String,
    agent: ureq::Agent,
}

/// GET /rest/db/status, the fields the Shared-folder logic reads.
/// https://docs.syncthing.net/rest/db-status-get.html (the docs call this call expensive: use sparingly).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FolderStatus {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub need_total_items: i64,
    #[serde(default)]
    pub receive_only_total_items: i64,
    #[serde(default)]
    pub pull_errors: i64,
    #[serde(default)]
    pub errors: i64,
    #[serde(default)]
    pub error: String,
}

impl FolderStatus {
    /// Idle with nothing left to pull: the gate before a cloud run.
    pub fn settled(&self) -> bool {
        self.state == "idle"
            && self.need_total_items == 0
            && self.pull_errors == 0
            && self.error.is_empty()
    }
}

/// GET /rest/db/completion. https://docs.syncthing.net/rest/db-completion-get.html
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Completion {
    #[serde(default)]
    pub completion: f64,
    #[serde(default)]
    pub need_items: i64,
    #[serde(default)]
    pub need_bytes: i64,
}

/// One entry of GET /rest/events. https://docs.syncthing.net/dev/events.html
#[derive(Debug, Clone, Deserialize)]
pub struct Event {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub data: serde_json::Value,
}

impl StRest {
    pub fn new(port: u16, api_key: &str) -> StRest {
        StRest {
            base: format!("http://127.0.0.1:{port}"),
            api_key: api_key.to_string(),
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
                // Long enough for a long-poll on /rest/events (its own timeout is passed per call).
                .timeout_read(Duration::from_secs(90))
                .build(),
        }
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<serde_json::Value> {
        let mut req = self
            .agent
            .get(&format!("{}{path}", self.base))
            .set("X-API-Key", &self.api_key);
        for (k, v) in query {
            req = req.query(k, v);
        }
        let resp = req
            .call()
            .map_err(|e| anyhow::anyhow!(redact(&e.to_string())))
            .with_context(|| format!("syncthing GET {path}"))?;
        resp.into_json()
            .with_context(|| format!("syncthing GET {path}: reading JSON"))
    }

    fn post(&self, path: &str, query: &[(&str, &str)]) -> Result<()> {
        let mut req = self
            .agent
            .post(&format!("{}{path}", self.base))
            .set("X-API-Key", &self.api_key);
        for (k, v) in query {
            req = req.query(k, v);
        }
        req.call()
            .map_err(|e| anyhow::anyhow!(redact(&e.to_string())))
            .with_context(|| format!("syncthing POST {path}"))?;
        Ok(())
    }

    pub fn folder_status(&self, folder: &str) -> Result<FolderStatus> {
        Ok(serde_json::from_value(
            self.get("/rest/db/status", &[("folder", folder)])?,
        )?)
    }

    /// POST /rest/db/scan: rescan now, so "idle" afterwards includes the latest local edits.
    /// https://docs.syncthing.net/rest/db-scan-post.html
    pub fn scan(&self, folder: &str) -> Result<()> {
        self.post("/rest/db/scan", &[("folder", folder)])
    }

    pub fn completion(&self, folder: &str, device: &str) -> Result<Completion> {
        Ok(serde_json::from_value(self.get(
            "/rest/db/completion",
            &[("folder", folder), ("device", device)],
        )?)?)
    }

    /// GET /rest/db/localchanged: files changed locally in a receive-only folder (the join choice).
    /// https://docs.syncthing.net/rest/db-localchanged-get.html
    pub fn local_changed(&self, folder: &str) -> Result<Vec<String>> {
        let v = self.get(
            "/rest/db/localchanged",
            &[("folder", folder), ("perpage", "100000")],
        )?;
        Ok(names_of(&v))
    }

    /// GET /rest/events long-poll after `since`, filtered to the given types.
    pub fn events(&self, since: i64, types: &[&str], timeout_s: u32) -> Result<Vec<Event>> {
        let since = since.to_string();
        let timeout = timeout_s.to_string();
        let types = types.join(",");
        let v = self.get(
            "/rest/events",
            &[("since", &since), ("events", &types), ("timeout", &timeout)],
        )?;
        Ok(serde_json::from_value(v)?)
    }
}

/// The file names in a /rest/db/localchanged reply: the `files` array of objects with a `name`.
fn names_of(v: &serde_json::Value) -> Vec<String> {
    v.get("files")
        .and_then(|f| f.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.get("name").and_then(|n| n.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// An error text never carries the API key (ureq errors can echo request details).
fn redact(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            if w.len() >= 24 && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                "<redacted>"
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settled_needs_idle_nothing_needed_and_no_errors() {
        let mut s = FolderStatus {
            state: "idle".into(),
            ..Default::default()
        };
        assert!(s.settled());
        s.need_total_items = 1;
        assert!(!s.settled());
        s.need_total_items = 0;
        s.pull_errors = 2;
        assert!(!s.settled());
        s.pull_errors = 0;
        s.state = "scanning".into();
        assert!(!s.settled());
        s.state = "idle".into();
        s.error = "folder marker missing".into();
        assert!(!s.settled());
    }

    #[test]
    fn status_reads_the_documented_field_names() {
        let v = serde_json::json!({"state":"idle","needTotalItems":3,"receiveOnlyTotalItems":2,
            "pullErrors":0,"errors":0,"error":"","globalBytes":10});
        let s: FolderStatus = serde_json::from_value(v).unwrap();
        assert_eq!((s.need_total_items, s.receive_only_total_items), (3, 2));
    }

    #[test]
    fn local_changed_names_are_read_from_files() {
        let v = serde_json::json!({"files":[{"name":"a/b.c9r"},{"name":"d.txt"}],"page":1,"perpage":100});
        assert_eq!(
            names_of(&v),
            vec!["a/b.c9r".to_string(), "d.txt".to_string()]
        );
        assert!(names_of(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn errors_never_carry_a_long_token() {
        let r = redact("bad request key abcdefghijklmnopqrstuvwxyz0123 at /rest/db/status");
        assert!(!r.contains("abcdefghijklmnopqrstuvwxyz0123"));
        assert!(r.contains("/rest/db/status"));
    }
}
