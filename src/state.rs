// Per-job state on disk.
//
// One file per job, written atomically (temp file then rename), so no two actors
// ever write the same file and a crash mid-write cannot corrupt a record.

use crate::json::{self, Json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq)]
pub struct JobState {
    // Last commit this job was fully processed for. The single source of truth
    // for "has anything changed".
    pub acked: Option<String>,
    // Consecutive failed attempts at the current tip, reset when the tip moves.
    pub attempts: u32,
    // Tip that attempts refers to.
    pub failed_sha: Option<String>,
    // When the job last did a thing, in unix seconds, for humans reading the file.
    pub updated_at: u64,
}

impl Default for JobState {
    fn default() -> Self {
        JobState { acked: None, attempts: 0, failed_sha: None, updated_at: now() }
    }
}

impl JobState {
    // A new tip means the old failure count no longer describes the work.
    pub fn note_tip(&mut self, sha: &str) {
        if self.failed_sha.as_deref() != Some(sha) {
            self.failed_sha = Some(sha.to_string());
            self.attempts = 0;
        }
    }

    pub fn exhausted(&self, max_attempts: u32) -> bool {
        self.attempts >= max_attempts
    }

    pub fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("acked".to_string(), opt_str(&self.acked)),
            ("attempts".to_string(), Json::Num(self.attempts as f64)),
            ("failed_sha".to_string(), opt_str(&self.failed_sha)),
            ("updated_at".to_string(), Json::Num(self.updated_at as f64)),
        ])
    }

    pub fn from_json(value: &Json) -> Result<JobState, String> {
        let acked = optional_string(value, "acked")?;
        let failed_sha = optional_string(value, "failed_sha")?;
        let attempts = match value.get("attempts") {
            Some(v) => v
                .as_u64()
                .ok_or_else(|| "attempts must be a whole number".to_string())?
                .min(u32::MAX as u64) as u32,
            None => 0,
        };
        let updated_at = value.get("updated_at").and_then(|v| v.as_u64()).unwrap_or_else(now);
        Ok(JobState { acked, attempts, failed_sha, updated_at })
    }
}

fn opt_str(value: &Option<String>) -> Json {
    match value {
        Some(s) => Json::Str(s.clone()),
        None => Json::Null,
    }
}

fn optional_string(value: &Json, key: &str) -> Result<Option<String>, String> {
    match value.get(key) {
        Some(Json::Str(s)) => Ok(Some(s.clone())),
        Some(v) if v.is_null() => Ok(None),
        Some(other) => Err(format!("{} must be a string, got {:?}", key, other)),
        None => Ok(None),
    }
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: &Path) -> Store {
        Store { dir: dir.join("state") }
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.dir)
    }

    pub fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}.json", id))
    }

    // A missing or unreadable record means "nothing has been processed yet".
    // Reporting it as an error would make a single corrupt file stop the daemon.
    pub fn load(&self, id: &str) -> JobState {
        let path = self.path(id);
        match fs::read_to_string(&path) {
            Ok(text) => match json::parse(&text) {
                Ok(value) => match JobState::from_json(&value) {
                    Ok(state) => state,
                    Err(e) => {
                        eprintln!("hooksd: {}: ignoring unreadable state: {}", path.display(), e);
                        JobState::default()
                    }
                },
                Err(e) => {
                    eprintln!("hooksd: {}: ignoring malformed state: {}", path.display(), e);
                    JobState::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => JobState::default(),
            Err(e) => {
                eprintln!("hooksd: {}: cannot read state: {}", path.display(), e);
                JobState::default()
            }
        }
    }

    pub fn save(&self, id: &str, state: &JobState) -> std::io::Result<()> {
        let mut state = state.clone();
        state.updated_at = now();
        let mut text = String::new();
        json::write(&state.to_json(), &mut text);
        text.push('\n');
        write_atomic(&self.path(id), text.as_bytes())
    }
}

// Temp file plus rename. A reader sees either the old file or the new one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hooksd-state-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn missing_state_reads_as_default() {
        let dir = temp_dir("missing");
        let store = Store::new(&dir);
        store.ensure().expect("ensure");
        assert_eq!(store.load("nobody"), JobState::default());
    }

    #[test]
    fn writes_and_reads_back() {
        let dir = temp_dir("roundtrip");
        let store = Store::new(&dir);
        store.ensure().expect("ensure");
        let state = JobState {
            acked: Some("a".repeat(40)),
            attempts: 2,
            failed_sha: Some("b".repeat(40)),
            updated_at: 1,
        };
        store.save("job", &state).expect("save");
        let back = store.load("job");
        assert_eq!(back.acked, state.acked);
        assert_eq!(back.attempts, 2);
        assert_eq!(back.failed_sha, state.failed_sha);
        assert!(back.updated_at > 1, "save should refresh the timestamp");
    }

    #[test]
    fn one_file_per_job() {
        let dir = temp_dir("perfile");
        let store = Store::new(&dir);
        store.ensure().expect("ensure");
        store.save("alpha", &JobState::default()).expect("save a");
        store.save("beta", &JobState::default()).expect("save b");
        assert!(store.path("alpha").exists());
        assert!(store.path("beta").exists());
        assert_ne!(store.path("alpha"), store.path("beta"));
        assert!(!dir.join("state/state.json").exists(), "no shared file");
    }

    #[test]
    fn corrupt_state_is_ignored_not_fatal() {
        let dir = temp_dir("corrupt");
        let store = Store::new(&dir);
        store.ensure().expect("ensure");
        fs::write(store.path("job"), "{not json").expect("write");
        assert_eq!(store.load("job"), JobState::default());
    }

    #[test]
    fn save_leaves_no_temp_files() {
        let dir = temp_dir("tmpclean");
        let store = Store::new(&dir);
        store.ensure().expect("ensure");
        store.save("job", &JobState::default()).expect("save");
        let leftovers: Vec<_> = fs::read_dir(dir.join("state"))
            .expect("read")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
    }

    #[test]
    fn rounds_trip_through_json() {
        let state = JobState {
            acked: Some("abc".to_string()),
            attempts: 3,
            failed_sha: None,
            updated_at: 42,
        };
        let value = state.to_json();
        let back = JobState::from_json(&value).expect("parse");
        assert_eq!(back.acked, state.acked);
        assert_eq!(back.attempts, 3);
        assert_eq!(back.failed_sha, None);
        assert_eq!(back.updated_at, 42);
    }

    #[test]
    fn a_new_tip_resets_the_attempt_count() {
        let mut state = JobState { attempts: 4, failed_sha: Some("old".to_string()), ..Default::default() };
        state.note_tip("old");
        assert_eq!(state.attempts, 4, "same tip keeps the count");
        state.note_tip("new");
        assert_eq!(state.attempts, 0, "new tip resets the count");
        assert_eq!(state.failed_sha.as_deref(), Some("new"));
    }

    #[test]
    fn exhausted_only_at_the_limit() {
        let state = JobState { attempts: 2, ..Default::default() };
        assert!(!state.exhausted(3));
        assert!(state.exhausted(2));
        assert!(state.exhausted(1));
    }
}
