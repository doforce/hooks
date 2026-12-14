// Config parsing and validation. Everything that crosses the file boundary is
// parsed into a typed model here; the rest of the program trusts these types.

use crate::json::{self, Json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum Sync {
    // Only run commands in the directory, leave its files alone.
    Run,
    // Fast-forward the directory to the branch tip before running commands.
    Checkout { clean: bool },
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub url: String,
    pub branch: String,
    pub dir: PathBuf,
    pub sync: Sync,
    pub commands: Vec<String>,
    pub poll: Duration,
    pub timeout: Duration,
    pub retry: Duration,
    pub max_attempts: u32,
}

impl Job {
    pub fn refname(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub state_dir: PathBuf,
    pub log_dir: PathBuf,
    pub jobs: Vec<Job>,
}

const TOP_KEYS: [&str; 3] = ["state_dir", "log_dir", "jobs"];
const JOB_KEYS: [&str; 11] = [
    "id", "url", "branch", "dir", "sync", "clean", "run", "poll", "timeout", "retry", "max_attempts",
];

const DEFAULT_POLL: u64 = 60;
const DEFAULT_TIMEOUT: u64 = 1800;
const DEFAULT_RETRY: u64 = 30;
const DEFAULT_MAX_ATTEMPTS: u64 = 5;
const MIN_POLL: u64 = 5;
const DEFAULT_STATE_DIR: &str = ".hooksd";

pub fn load(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read config {}: {}", path.display(), e))?;
    // Relative paths in the config are resolved against the config file itself,
    // never against the daemon's working directory, and the result is absolute.
    // A relative directory would otherwise be reinterpreted by every child
    // process after it changed its working directory.
    let base = absolute_base(path)?;
    parse(&text, &base)
}

fn absolute_base(config_path: &Path) -> Result<PathBuf, String> {
    let absolute = if config_path.is_absolute() {
        config_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("cannot read the working directory: {}", e))?
            .join(config_path)
    };
    let cleaned = normalize(&absolute);
    Ok(cleaned
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/")))
}

// Collapses "." and ".." without touching the filesystem, so a config is resolved
// the same way whether or not the target exists yet.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn parse(text: &str, base: &Path) -> Result<Config, String> {
    let root = json::parse(text)?;
    let fields = match &root {
        Json::Obj(fields) => fields,
        _ => return Err("config must be a JSON object".to_string()),
    };
    reject_unknown_keys("config", fields, &TOP_KEYS)?;

    let state_dir = match root.get("state_dir") {
        Some(Json::Str(s)) => resolve(base, s),
        Some(other) => return Err(format!("state_dir must be a string, got {}", kind(other))),
        None => resolve(base, DEFAULT_STATE_DIR),
    };
    let log_dir = match root.get("log_dir") {
        Some(Json::Str(s)) => resolve(base, s),
        Some(other) => return Err(format!("log_dir must be a string, got {}", kind(other))),
        None => state_dir.join("logs"),
    };

    let raw_jobs = match root.get("jobs") {
        Some(Json::Arr(items)) => items,
        Some(other) => return Err(format!("jobs must be an array, got {}", kind(other))),
        None => return Err("config has no \"jobs\" array".to_string()),
    };
    if raw_jobs.is_empty() {
        return Err("jobs is empty".to_string());
    }

    let mut jobs = Vec::with_capacity(raw_jobs.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (index, raw) in raw_jobs.iter().enumerate() {
        let job = parse_job(index, raw, base)?;
        if !seen.insert(job.id.clone()) {
            return Err(format!("jobs[{}]: duplicate id {:?}", index, job.id));
        }
        jobs.push(job);
    }

    Ok(Config { state_dir, log_dir, jobs })
}

fn parse_job(index: usize, raw: &Json, base: &Path) -> Result<Job, String> {
    let where_ = format!("jobs[{}]", index);
    let fields = match raw {
        Json::Obj(fields) => fields,
        other => return Err(format!("{}: must be an object, got {}", where_, kind(other))),
    };
    reject_unknown_keys(&where_, fields, &JOB_KEYS)?;

    let id = required_str(&where_, raw, "id")?;
    if id.is_empty() {
        return Err(format!("{}: id is empty", where_));
    }
    let bad_char = id.chars().find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')));
    if let Some(c) = bad_char {
        return Err(format!(
            "{}: id {:?} contains {:?}, only letters, digits, '.', '_' and '-' are allowed",
            where_, id, c
        ));
    }

    let url = required_str(&where_, raw, "url")?;
    if url.is_empty() {
        return Err(format!("{}: url is empty", where_));
    }

    let branch = required_str(&where_, raw, "branch")?;
    if branch.is_empty() {
        return Err(format!("{}: branch is empty", where_));
    }
    if branch.starts_with("refs/") || branch.starts_with('-') {
        return Err(format!("{}: branch {:?} must be a bare branch name like \"main\"", where_, branch));
    }
    if branch.contains(char::is_whitespace) || branch.contains("..") || branch.contains('~') {
        return Err(format!("{}: branch {:?} contains characters git rejects", where_, branch));
    }

    let dir = resolve(base, &required_str(&where_, raw, "dir")?);

    let commands = match raw.get("run") {
        Some(Json::Str(s)) => vec![s.clone()],
        Some(Json::Arr(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (n, item) in items.iter().enumerate() {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return Err(format!("{}: run[{}] must be a string", where_, n)),
                }
            }
            out
        }
        Some(other) => return Err(format!("{}: run must be a string or array, got {}", where_, kind(other))),
        None => return Err(format!("{}: missing \"run\"", where_)),
    };
    if commands.is_empty() {
        return Err(format!("{}: run is empty", where_));
    }
    if let Some(blank) = commands.iter().position(|c| c.trim().is_empty()) {
        return Err(format!("{}: run[{}] is blank", where_, blank));
    }

    let clean = match raw.get("clean") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("{}: clean must be true or false", where_))?,
        None => false,
    };
    let sync = match raw.get("sync") {
        Some(Json::Str(s)) if s == "run" => {
            if clean {
                return Err(format!("{}: clean requires \"sync\": \"checkout\"", where_));
            }
            Sync::Run
        }
        Some(Json::Str(s)) if s == "checkout" => Sync::Checkout { clean },
        Some(other) => {
            return Err(format!(
                "{}: sync must be \"run\" or \"checkout\", got {}",
                where_,
                kind(other)
            ))
        }
        None => {
            if clean {
                return Err(format!("{}: clean requires \"sync\": \"checkout\"", where_));
            }
            Sync::Run
        }
    };

    let poll = seconds(&where_, raw, "poll", DEFAULT_POLL)?;
    if poll < MIN_POLL {
        return Err(format!("{}: poll must be at least {} seconds", where_, MIN_POLL));
    }
    let timeout = seconds(&where_, raw, "timeout", DEFAULT_TIMEOUT)?;
    if timeout == 0 {
        return Err(format!("{}: timeout must be at least 1 second", where_));
    }
    let retry = seconds(&where_, raw, "retry", DEFAULT_RETRY)?;
    let max_attempts = match raw.get("max_attempts") {
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("{}: max_attempts must be a whole number", where_))?,
        None => DEFAULT_MAX_ATTEMPTS,
    };
    if max_attempts == 0 {
        return Err(format!("{}: max_attempts must be at least 1", where_));
    }
    if max_attempts > u32::MAX as u64 {
        return Err(format!("{}: max_attempts is too large", where_));
    }

    Ok(Job {
        id,
        url,
        branch,
        dir,
        sync,
        commands,
        poll: Duration::from_secs(poll),
        timeout: Duration::from_secs(timeout),
        retry: Duration::from_secs(retry),
        max_attempts: max_attempts as u32,
    })
}

// A typo in a key name would otherwise be silently ignored.
fn reject_unknown_keys(where_: &str, fields: &[(String, Json)], known: &[&str]) -> Result<(), String> {
    if let Some((key, _)) = fields.iter().find(|(k, _)| !known.contains(&k.as_str())) {
        let mut sorted: Vec<&str> = known.to_vec();
        sorted.sort_unstable();
        return Err(format!(
            "{}: unknown key {:?}, expected one of {}",
            where_,
            key,
            sorted.join(", ")
        ));
    }
    Ok(())
}

fn required_str(where_: &str, object: &Json, key: &str) -> Result<String, String> {
    match object.get(key) {
        Some(Json::Str(s)) => Ok(s.clone()),
        Some(other) => Err(format!("{}: {} must be a string, got {}", where_, key, kind(other))),
        None => Err(format!("{}: missing {:?}", where_, key)),
    }
}

fn seconds(where_: &str, object: &Json, key: &str, default: u64) -> Result<u64, String> {
    match object.get(key) {
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("{}: {} must be a whole number of seconds", where_, key)),
        None => Ok(default),
    }
}

fn resolve(base: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        normalize(p)
    } else {
        normalize(&base.join(p))
    }
}

fn kind(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "a boolean",
        Json::Num(_) => "a number",
        Json::Str(_) => "a string",
        Json::Arr(_) => "an array",
        Json::Obj(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_in(dir: &str) -> Result<Config, String> {
        parse(dir, Path::new("/srv/hooks"))
    }

    const MINIMAL: &str = r#"{
      "jobs": [
        {"id": "site", "url": "git@example.com:me/site.git", "branch": "main",
         "dir": "/srv/site", "run": "make build"}
      ]
    }"#;

    #[test]
    fn accepts_a_minimal_job() {
        let cfg = parse_in(MINIMAL).expect("valid");
        assert_eq!(cfg.jobs.len(), 1);
        let job = &cfg.jobs[0];
        assert_eq!(job.id, "site");
        assert_eq!(job.refname(), "refs/heads/main");
        assert_eq!(job.commands, vec!["make build".to_string()]);
        assert_eq!(job.sync, Sync::Run);
        assert_eq!(job.poll, Duration::from_secs(DEFAULT_POLL));
        assert_eq!(job.timeout, Duration::from_secs(DEFAULT_TIMEOUT));
        assert_eq!(job.retry, Duration::from_secs(DEFAULT_RETRY));
        assert_eq!(job.max_attempts, DEFAULT_MAX_ATTEMPTS as u32);
    }

    #[test]
    fn resolves_relative_paths_against_the_config_file() {
        let cfg = parse_in(r#"{"state_dir": "state", "jobs": [
            {"id": "a", "url": "u", "branch": "main", "dir": "work", "run": "true"}]}"#)
        .expect("valid");
        assert_eq!(cfg.state_dir, PathBuf::from("/srv/hooks/state"));
        assert_eq!(cfg.log_dir, PathBuf::from("/srv/hooks/state/logs"));
        assert_eq!(cfg.jobs[0].dir, PathBuf::from("/srv/hooks/work"));
    }

    #[test]
    fn a_relative_config_path_produces_absolute_paths() {
        // The failure this guards: a relative state directory reaches the child
        // process, whose working directory is the job's, so it cannot be found.
        let cwd = std::env::current_dir().expect("cwd");
        let cfg = load(Path::new("examples/jobs.json")).expect("the shipped example must load");
        assert!(cfg.state_dir.is_absolute(), "{:?}", cfg.state_dir);
        assert!(cfg.log_dir.is_absolute(), "{:?}", cfg.log_dir);
        for job in &cfg.jobs {
            assert!(job.dir.is_absolute(), "{}: {:?}", job.id, job.dir);
        }
        assert_eq!(cfg.jobs[0].dir, PathBuf::from("/srv/site"));
        let _ = cwd;
    }

    #[test]
    fn normalises_dot_dot_in_paths() {
        let cfg = parse_in(r#"{"state_dir": "../state/./x/../y", "jobs": [
            {"id": "a", "url": "u", "branch": "main", "dir": "/d", "run": "true"}]}"#)
        .expect("valid");
        assert_eq!(cfg.state_dir, PathBuf::from("/srv/state/y"));
    }

    #[test]
    fn keeps_absolute_paths() {
        let cfg = parse_in(MINIMAL).expect("valid");
        assert_eq!(cfg.state_dir, PathBuf::from("/srv/hooks/.hooksd"));
        assert_eq!(cfg.jobs[0].dir, PathBuf::from("/srv/site"));
    }

    #[test]
    fn parses_checkout_sync_with_clean() {
        let cfg = parse_in(r#"{"jobs": [{"id": "a", "url": "u", "branch": "main",
            "dir": "/srv/a", "run": "true", "sync": "checkout", "clean": true}]}"#)
        .expect("valid");
        assert_eq!(cfg.jobs[0].sync, Sync::Checkout { clean: true });
    }

    #[test]
    fn accepts_a_command_array() {
        let cfg = parse_in(r#"{"jobs": [{"id": "a", "url": "u", "branch": "main",
            "dir": "/srv/a", "run": ["one", "two"]}]}"#)
        .expect("valid");
        assert_eq!(cfg.jobs[0].commands, vec!["one".to_string(), "two".to_string()]);
    }

    #[test]
    fn rejects_unknown_keys() {
        let err = parse_in(r#"{"jobs": [{"id": "a", "url": "u", "branch": "main",
            "dir": "/srv/a", "run": "true", "pol": 30}]}"#)
        .unwrap_err();
        assert!(err.contains("unknown key \"pol\""), "{}", err);

        let err = parse_in(r#"{"job": []}"#).unwrap_err();
        assert!(err.contains("unknown key \"job\""), "{}", err);
    }

    #[test]
    fn rejects_duplicate_ids() {
        let err = parse_in(r#"{"jobs": [
            {"id": "a", "url": "u", "branch": "main", "dir": "/d", "run": "true"},
            {"id": "a", "url": "u", "branch": "dev", "dir": "/d", "run": "true"}]}"#)
        .unwrap_err();
        assert!(err.contains("duplicate id \"a\""), "{}", err);
    }

    #[test]
    fn rejects_unsafe_ids() {
        for id in ["a/b", "a b", "", "a:b"] {
            let text = format!(
                r#"{{"jobs": [{{"id": "{}", "url": "u", "branch": "main", "dir": "/d", "run": "true"}}]}}"#,
                id
            );
            assert!(parse_in(&text).is_err(), "id {:?} should be rejected", id);
        }
    }

    #[test]
    fn rejects_bad_branch_names() {
        for branch in ["refs/heads/main", "-x", "a b", "a..b", ""] {
            let text = format!(
                r#"{{"jobs": [{{"id": "a", "url": "u", "branch": "{}", "dir": "/d", "run": "true"}}]}}"#,
                branch
            );
            assert!(parse_in(&text).is_err(), "branch {:?} should be rejected", branch);
        }
    }

    #[test]
    fn rejects_empty_and_missing_run() {
        let missing = r#"{"jobs": [{"id": "a", "url": "u", "branch": "main", "dir": "/d"}]}"#;
        assert!(parse_in(missing).unwrap_err().contains("missing \"run\""));
        let empty = r#"{"jobs": [{"id": "a", "url": "u", "branch": "main", "dir": "/d", "run": []}]}"#;
        assert!(parse_in(empty).unwrap_err().contains("run is empty"));
        let blank = r#"{"jobs": [{"id": "a", "url": "u", "branch": "main", "dir": "/d", "run": ["  "]}]}"#;
        assert!(parse_in(blank).unwrap_err().contains("is blank"));
    }

    #[test]
    fn rejects_clean_without_checkout() {
        let text = r#"{"jobs": [{"id": "a", "url": "u", "branch": "main", "dir": "/d",
            "run": "true", "clean": true}]}"#;
        assert!(parse_in(text).unwrap_err().contains("clean requires"));
    }

    #[test]
    fn rejects_bad_numbers() {
        let zero_poll = r#"{"jobs": [{"id": "a", "url": "u", "branch": "main", "dir": "/d",
            "run": "true", "poll": 0}]}"#;
        assert!(parse_in(zero_poll).unwrap_err().contains("at least 5"));

        let fractional = r#"{"jobs": [{"id": "a", "url": "u", "branch": "main", "dir": "/d",
            "run": "true", "poll": 1.5}]}"#;
        assert!(parse_in(fractional).unwrap_err().contains("whole number"));

        let zero_attempts = r#"{"jobs": [{"id": "a", "url": "u", "branch": "main", "dir": "/d",
            "run": "true", "max_attempts": 0}]}"#;
        assert!(parse_in(zero_attempts).unwrap_err().contains("at least 1"));
    }

    #[test]
    fn rejects_wrong_types() {
        assert!(parse_in(r#"{"jobs": {}}"#).unwrap_err().contains("must be an array"));
        assert!(parse_in(r#"{"jobs": []}"#).unwrap_err().contains("jobs is empty"));
        assert!(parse_in(r#"[]"#).unwrap_err().contains("must be a JSON object"));
        assert!(parse_in(r#"{"jobs": [{"id": "a", "url": 5, "branch": "m", "dir": "/d", "run": "x"}]}"#)
            .unwrap_err()
            .contains("url must be a string"));
    }

    #[test]
    fn reports_the_json_position() {
        let err = parse_in(r#"{"jobs": [ }"#).unwrap_err();
        assert!(err.contains("byte"), "{}", err);
    }
}
