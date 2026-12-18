//! Session transcripts stored as JSON Lines, under this tool's own directory.
//!
//! Path: `$CLAUDE_CODE_RS_HOME` (default `~/.claude-code-rs`) `/projects/`
//! `<encoded cwd>/<session-id>.jsonl`. The encoded directory replaces every
//! character that is not ASCII alphanumeric or `_` with `-`, so
//! `/home/u/app` becomes `-home-u-app`. Nothing is written under `~/.claude`.
//!
//! Records are one JSON object per line: `meta`, `message` (user or
//! assistant, with content blocks and optional usage) and `compact` (the
//! earlier messages were replaced by a summary; replay clears the history and
//! inserts the summary as a user message).

use crate::types::{Block, Msg, Role, Usage};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Version recorded in the `meta` record.
pub const TRANSCRIPT_VERSION: u32 = 1;

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Seconds since the Unix epoch.
pub fn unix_secs(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Milliseconds since the Unix epoch.
pub fn unix_millis(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Break a Unix timestamp into UTC calendar fields.
///
/// Uses the days-from-civil / civil-from-days day arithmetic (public-domain
/// calendar math) so no date library is needed.
pub fn utc_fields(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    (
        year,
        month as u32,
        day as u32,
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    )
}

/// `2026-12-18` for a Unix timestamp.
pub fn utc_date(secs: u64) -> String {
    let (y, m, d, _, _, _) = utc_fields(secs);
    format!("{y:04}-{m:02}-{d:02}")
}

fn hex_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let count = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos ^ (std::process::id() as u64).rotate_left(17) ^ count.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    format!("{:06x}", x & 0xff_ffff)
}

/// Fresh session id: `YYYYMMDD-HHMMSS-<6 hex>` in UTC.
pub fn new_session_id(now: SystemTime) -> String {
    let secs = unix_secs(now);
    let (y, m, d, hh, mm, ss) = utc_fields(secs);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}-{}", hex_token())
}

/// Encode a working directory into a single directory name.
pub fn encode_cwd(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' })
        .collect()
}

/// Where sessions for one working directory live.
#[derive(Debug, Clone)]
pub struct SessionStore {
    /// Root state directory (`~/.claude-code-rs`).
    pub root: PathBuf,
    /// Working directory the sessions belong to.
    pub cwd: PathBuf,
    /// `<root>/projects/<encoded cwd>`.
    pub dir: PathBuf,
}

/// Summary of a stored session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// Session id (file stem).
    pub id: String,
    /// Transcript path.
    pub path: PathBuf,
    /// Last modification time, seconds since epoch.
    pub modified: u64,
    /// File size in bytes.
    pub bytes: u64,
}

impl SessionStore {
    /// Store for `cwd` under `root`.
    pub fn new(root: &Path, cwd: &Path) -> SessionStore {
        let dir = root.join("projects").join(encode_cwd(cwd));
        SessionStore {
            root: root.to_path_buf(),
            cwd: cwd.to_path_buf(),
            dir,
        }
    }

    /// Path of a session transcript by id.
    pub fn session_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    /// All sessions for this directory, newest first.
    pub fn list(&self) -> Vec<SessionInfo> {
        let mut out: Vec<SessionInfo> = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let meta = entry.metadata().ok();
            let modified = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(unix_secs)
                .unwrap_or(0);
            let bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            out.push(SessionInfo {
                id: id.to_string(),
                path,
                modified,
                bytes,
            });
        }
        out.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.id.cmp(&a.id)));
        out
    }

    /// Newest session for this directory, if any.
    pub fn latest(&self) -> Option<SessionInfo> {
        self.list().into_iter().next()
    }

    /// Find a session by exact id, unique id prefix, or a path to a `.jsonl` file.
    pub fn find(&self, id_or_prefix: &str) -> Result<SessionInfo, String> {
        let wanted = id_or_prefix.trim();
        if wanted.is_empty() {
            return Err("empty session id".to_string());
        }
        let as_path = PathBuf::from(wanted);
        if as_path.is_file() {
            let id = as_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("session")
                .to_string();
            let meta = std::fs::metadata(&as_path).ok();
            return Ok(SessionInfo {
                id,
                path: as_path,
                modified: meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .map(unix_secs)
                    .unwrap_or(0),
                bytes: meta.map(|m| m.len()).unwrap_or(0),
            });
        }
        let sessions = self.list();
        if let Some(exact) = sessions.iter().find(|s| s.id == wanted) {
            return Ok(exact.clone());
        }
        let matches: Vec<&SessionInfo> = sessions.iter().filter(|s| s.id.starts_with(wanted)).collect();
        match matches.len() {
            0 => Err(format!(
                "no session '{wanted}' in {} (try /resume to list sessions)",
                self.dir.display()
            )),
            1 => Ok(matches[0].clone()),
            _ => {
                let ids: Vec<&str> = matches.iter().take(5).map(|s| s.id.as_str()).collect();
                Err(format!("session id '{wanted}' is ambiguous: {}", ids.join(", ")))
            }
        }
    }
}

/// One line of a transcript file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    /// First line of every transcript.
    Meta {
        /// Session id.
        session_id: String,
        /// Working directory.
        cwd: String,
        /// Model id used at creation.
        model: String,
        /// Transcript format version.
        version: u32,
        /// Creation time, seconds since epoch.
        ts: u64,
    },
    /// A user or assistant message.
    Message {
        /// Author.
        role: Role,
        /// Content blocks.
        content: Vec<Block>,
        /// Token usage of the API call that produced an assistant message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        /// Time the message was appended, seconds since epoch.
        ts: u64,
    },
    /// History was compressed into a summary.
    Compact {
        /// Summary text.
        summary: String,
        /// How many earlier messages were dropped.
        dropped: usize,
        /// Time of compaction, seconds since epoch.
        ts: u64,
    },
}

/// Append handle for one transcript file.
#[derive(Debug)]
pub struct Transcript {
    /// Path of the `.jsonl` file.
    pub path: PathBuf,
    file: File,
}

impl Transcript {
    /// Create a fresh transcript with its `meta` record (truncates an existing file).
    pub fn create(store: &SessionStore, id: &str, cwd: &Path, model: &str) -> Result<Transcript, String> {
        std::fs::create_dir_all(&store.dir).map_err(|err| format!("cannot create {}: {err}", store.dir.display()))?;
        let path = store.session_path(id);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
        let mut transcript = Transcript { path, file };
        let now = unix_secs(SystemTime::now());
        transcript.append(&Record::Meta {
            session_id: id.to_string(),
            cwd: cwd.to_string_lossy().to_string(),
            model: model.to_string(),
            version: TRANSCRIPT_VERSION,
            ts: now,
        })?;
        Ok(transcript)
    }

    /// Open an existing transcript for appending.
    pub fn open_append(path: &Path) -> Result<Transcript, String> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
        Ok(Transcript {
            path: path.to_path_buf(),
            file,
        })
    }

    /// Append one record as a JSON line.
    pub fn append(&mut self, record: &Record) -> Result<(), String> {
        let line = serde_json::to_string(record).map_err(|err| format!("cannot encode record: {err}"))?;
        writeln!(self.file, "{line}").map_err(|err| format!("cannot write {}: {err}", self.path.display()))
    }
}

/// A transcript replayed into memory.
#[derive(Debug, Clone, Default)]
pub struct LoadedSession {
    /// Session id from the file.
    pub session_id: String,
    /// Transcript path.
    pub path: PathBuf,
    /// Messages rebuilt from the records.
    pub messages: Vec<Msg>,
    /// Summed usage of assistant messages.
    pub usage: Usage,
    /// Working directory recorded in `meta`.
    pub cwd: String,
    /// Model recorded in `meta`.
    pub model: String,
    /// True when a compact record was applied.
    pub compacted: bool,
    /// Lines that could not be parsed and were skipped.
    pub skipped_lines: usize,
}

/// The user message that stands in for compacted history.
pub fn compact_message(summary: &str) -> Msg {
    Msg::user_text(format!(
        "Summary of the earlier conversation (compacted locally):\n\n{}",
        summary.trim()
    ))
}

/// Read and replay a transcript file.
pub fn load_session(path: &Path) -> Result<LoadedSession, String> {
    let file = File::open(path).map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    let reader = BufReader::new(file);
    let mut loaded = LoadedSession {
        path: path.to_path_buf(),
        session_id: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session")
            .to_string(),
        ..LoadedSession::default()
    };
    for line in reader.lines() {
        let line = match line {
            Ok(line) => line,
            Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
        };
        if line.trim().is_empty() {
            continue;
        }
        let record: Record = match serde_json::from_str(&line) {
            Ok(record) => record,
            Err(_) => {
                loaded.skipped_lines += 1;
                continue;
            }
        };
        match record {
            Record::Meta {
                session_id, cwd, model, ..
            } => {
                if !session_id.is_empty() {
                    loaded.session_id = session_id;
                }
                loaded.cwd = cwd;
                loaded.model = model;
            }
            Record::Message {
                role, content, usage, ..
            } => {
                if let Some(usage) = usage {
                    loaded.usage.add(&usage);
                }
                loaded.messages.push(Msg { role, content });
            }
            Record::Compact { summary, .. } => {
                loaded.messages.clear();
                loaded.messages.push(compact_message(&summary));
                loaded.compacted = true;
            }
        }
    }
    Ok(loaded)
}

/// A live conversation: messages plus the transcript they are logged to.
#[derive(Debug)]
pub struct Conversation {
    /// Session id.
    pub session_id: String,
    /// In-memory history sent to the model.
    pub messages: Vec<Msg>,
    /// Summed usage of this conversation.
    pub usage: Usage,
    /// Number of API calls that reported usage.
    pub requests: u64,
    /// Path of the transcript, once created.
    pub transcript_path: Option<PathBuf>,
    store: Option<SessionStore>,
    cwd: PathBuf,
    model: String,
    transcript: Option<Transcript>,
}

impl Conversation {
    /// A new conversation with a fresh session id; the transcript is created on
    /// the first logged message.
    pub fn new(store: SessionStore, cwd: &Path, model: &str) -> Conversation {
        let id = new_session_id(SystemTime::now());
        Conversation {
            session_id: id,
            messages: Vec::new(),
            usage: Usage::default(),
            requests: 0,
            transcript_path: None,
            store: Some(store),
            cwd: cwd.to_path_buf(),
            model: model.to_string(),
            transcript: None,
        }
    }

    /// A conversation that is never written to disk (subagents, tests).
    pub fn ephemeral() -> Conversation {
        Conversation {
            session_id: "ephemeral".to_string(),
            messages: Vec::new(),
            usage: Usage::default(),
            requests: 0,
            transcript_path: None,
            store: None,
            cwd: PathBuf::new(),
            model: String::new(),
            transcript: None,
        }
    }

    /// Rebuild a conversation from a loaded transcript and keep appending to it.
    pub fn from_loaded(
        store: SessionStore,
        loaded: LoadedSession,
        fallback_model: &str,
    ) -> Result<Conversation, String> {
        let transcript = Transcript::open_append(&loaded.path)?;
        let model = if loaded.model.is_empty() {
            fallback_model.to_string()
        } else {
            loaded.model.clone()
        };
        Ok(Conversation {
            session_id: loaded.session_id,
            messages: loaded.messages,
            usage: loaded.usage,
            requests: 0,
            transcript_path: Some(loaded.path.clone()),
            store: Some(store),
            cwd: PathBuf::new(),
            model,
            transcript: Some(transcript),
        })
    }

    /// Model recorded for the transcript.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Change the model used for new transcript `meta` records.
    pub fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
    }

    fn ensure_transcript(&mut self) -> Result<(), String> {
        if self.transcript.is_some() {
            return Ok(());
        }
        let Some(store) = &self.store else {
            return Ok(());
        };
        let transcript = Transcript::create(store, &self.session_id, &self.cwd, &self.model)?;
        self.transcript_path = Some(transcript.path.clone());
        self.transcript = Some(transcript);
        Ok(())
    }

    /// Append a message to the history and to the transcript. The in-memory
    /// message is kept even when logging fails; the error reports the log
    /// failure.
    pub fn log_message(&mut self, msg: Msg, usage: Option<&Usage>) -> Result<(), String> {
        if let Some(usage) = usage {
            self.usage.add(usage);
            self.requests = self.requests.saturating_add(1);
        }
        let mut log_error = None;
        if self.store.is_some() {
            match self.ensure_transcript() {
                Ok(()) => {
                    if let Some(transcript) = &mut self.transcript {
                        let record = Record::Message {
                            role: msg.role,
                            content: msg.content.clone(),
                            usage: usage.copied(),
                            ts: unix_secs(SystemTime::now()),
                        };
                        if let Err(err) = transcript.append(&record) {
                            log_error = Some(err);
                        }
                    }
                }
                Err(err) => log_error = Some(err),
            }
        }
        self.messages.push(msg);
        match log_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Replace the history with a summary followed by `keep`, and log the
    /// compaction plus the kept messages so a resume replays the same state.
    pub fn apply_compaction(&mut self, summary: &str, dropped: usize, keep: Vec<Msg>) -> Result<(), String> {
        let mut log_error = None;
        if self.store.is_some() {
            match self.ensure_transcript() {
                Ok(()) => {
                    if let Some(transcript) = &mut self.transcript {
                        let ts = unix_secs(SystemTime::now());
                        let compact = Record::Compact {
                            summary: summary.to_string(),
                            dropped,
                            ts,
                        };
                        if let Err(err) = transcript.append(&compact) {
                            log_error = Some(err);
                        }
                        for msg in &keep {
                            let record = Record::Message {
                                role: msg.role,
                                content: msg.content.clone(),
                                usage: None,
                                ts,
                            };
                            if let Err(err) = transcript.append(&record) {
                                log_error = Some(err);
                                break;
                            }
                        }
                    }
                }
                Err(err) => log_error = Some(err),
            }
        }
        let mut next = Vec::with_capacity(keep.len() + 1);
        next.push(compact_message(summary));
        next.extend(keep);
        self.messages = next;
        match log_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Reset to a brand-new session (used by /clear and /resume).
    pub fn reset(&mut self) {
        self.session_id = new_session_id(SystemTime::now());
        self.messages.clear();
        self.usage = Usage::default();
        self.requests = 0;
        self.transcript = None;
        self.transcript_path = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-sess-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn calendar_fields() {
        // 2023-11-14 22:13:20 UTC
        assert_eq!(utc_fields(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        // 2026-12-18 00:00:00 UTC
        let (y, m, d, hh, mm, ss) = utc_fields(1_797_552_000);
        assert_eq!((y, m, d, hh, mm, ss), (2026, 12, 18, 0, 0, 0));
        assert_eq!(utc_date(1_797_552_000), "2026-12-18");
    }

    #[test]
    fn encode_cwd_is_stable() {
        assert_eq!(encode_cwd(Path::new("/home/u/app")), "-home-u-app");
        assert_eq!(encode_cwd(Path::new("/a_b/c.d")), "-a_b-c-d");
        assert!(new_session_id(SystemTime::now()).len() >= 20);
    }

    #[test]
    fn transcript_roundtrip_and_resume_append() {
        let root = tmp("round");
        let cwd = Path::new("/work/demo");
        let store = SessionStore::new(&root, cwd);
        let mut conv = Conversation::new(store.clone(), cwd, "claude-sonnet-5-5");
        let usage = Usage {
            input_tokens: 11,
            output_tokens: 7,
            cache_creation_input_tokens: 3,
            cache_read_input_tokens: 5,
        };
        conv.log_message(Msg::user_text("hello"), None).unwrap();
        conv.log_message(
            Msg::assistant(vec![
                Block::text("hi there"),
                Block::tool_use("t1", "Read", serde_json::json!({"file_path":"a"})),
            ]),
            Some(&usage),
        )
        .unwrap();
        conv.log_message(
            Msg {
                role: Role::User,
                content: vec![Block::tool_result("t1", "file body", false)],
            },
            None,
        )
        .unwrap();
        let path = conv.transcript_path.clone().unwrap();
        assert!(path.ends_with(format!("{}.jsonl", conv.session_id)));
        assert_eq!(conv.usage, usage);
        assert_eq!(conv.requests, 1);

        let loaded = load_session(&path).unwrap();
        assert_eq!(loaded.session_id, conv.session_id);
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.messages, conv.messages);
        assert_eq!(loaded.usage, usage);
        assert_eq!(loaded.cwd, "/work/demo");
        assert_eq!(loaded.model, "claude-sonnet-5-5");
        assert_eq!(loaded.skipped_lines, 0);

        let mut resumed = Conversation::from_loaded(store.clone(), loaded, "fallback").unwrap();
        resumed.log_message(Msg::user_text("next"), None).unwrap();
        let again = load_session(&path).unwrap();
        assert_eq!(again.messages.len(), 4);
        assert_eq!(again.messages[3], Msg::user_text("next"));
    }

    #[test]
    fn compaction_record_replays_to_summary_plus_tail() {
        let root = tmp("compact");
        let cwd = Path::new("/work/demo");
        let store = SessionStore::new(&root, cwd);
        let mut conv = Conversation::new(store.clone(), cwd, "m");
        conv.log_message(Msg::user_text("one"), None).unwrap();
        conv.log_message(Msg::assistant(vec![Block::text("two")]), None)
            .unwrap();
        conv.log_message(Msg::user_text("three"), None).unwrap();
        let keep = conv.messages[2..].to_vec();
        conv.apply_compaction("we talked about one and two", 2, keep).unwrap();
        assert_eq!(conv.messages.len(), 2);
        assert!(conv.messages[0].text().contains("we talked about one and two"));
        assert_eq!(conv.messages[1], Msg::user_text("three"));
        let path = conv.transcript_path.clone().unwrap();
        let loaded = load_session(&path).unwrap();
        assert!(loaded.compacted);
        assert_eq!(loaded.messages, conv.messages);
        assert_eq!(loaded.skipped_lines, 0);
    }

    #[test]
    fn list_latest_and_find() {
        let root = tmp("list");
        let cwd = Path::new("/work/demo");
        let store = SessionStore::new(&root, cwd);
        assert!(store.latest().is_none());
        assert!(store.find("nope").is_err());
        let mut a = Conversation::new(store.clone(), cwd, "m");
        a.log_message(Msg::user_text("a"), None).unwrap();
        let mut b = Conversation::new(store.clone(), cwd, "m");
        b.log_message(Msg::user_text("b"), None).unwrap();
        let listed = store.list();
        assert_eq!(listed.len(), 2);
        assert!(store.latest().is_some());
        let found = store.find(&b.session_id[..22]).unwrap();
        assert_eq!(found.id, b.session_id);
        assert!(store.find("/tmp").is_err());
    }

    #[test]
    fn skipped_bad_lines_are_counted() {
        let root = tmp("badline");
        let path = root.join("s.jsonl");
        std::fs::write(&path, "not json\n{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],\"ts\":1}\n").unwrap();
        let loaded = load_session(&path).unwrap();
        assert_eq!(loaded.skipped_lines, 1);
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].text(), "ok");
    }
}
