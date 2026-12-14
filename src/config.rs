// Config parsing and validation. Everything that crosses the file boundary is
// parsed into a typed model here; the rest of the program trusts these types.

use crate::clientip::{self, IpNet};
use crate::value::Value;
use crate::yaml;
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

// How a job notices a moved branch. A job uses exactly one: poll jobs own a
// timer thread, webhook jobs wait to be named by an authenticated request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Poll,
    Webhook,
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub url: String,
    pub branch: String,
    pub dir: PathBuf,
    pub sync: Sync,
    pub mode: Mode,
    pub commands: Vec<String>,
    pub poll: Duration,
    pub timeout: Duration,
    pub retry: Duration,
    pub max_attempts: u32,
    // Per-job overrides for how long outputs are kept. None means use the config default.
    pub keep_run_logs: Option<u32>,
    pub keep_event_logs: Option<u32>,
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
    pub keep_run_logs: u32,
    pub keep_event_logs: u32,
    // Peers whose forwarding headers are believed. Any other peer is logged as
    // itself, because any caller can set a header.
    pub webhook_trusted_proxies: Vec<IpNet>,
    pub jobs: Vec<Job>,
}

const TOP_KEYS: [&str; 6] =
    ["state_dir", "log_dir", "keep_run_logs", "keep_event_logs", "webhook_trusted_proxies", "jobs"];

pub const SECRET_ENV: &str = "HOOKS_SECRET";
const JOB_KEYS: [&str; 14] = [
    "id",
    "url",
    "branch",
    "dir",
    "sync",
    "clean",
    "mode",
    "run",
    "poll",
    "timeout",
    "retry",
    "max_attempts",
    "keep_run_logs",
    "keep_event_logs",
];

const DEFAULT_POLL: u64 = 60;
const DEFAULT_TIMEOUT: u64 = 1800;
const DEFAULT_RETRY: u64 = 30;
const DEFAULT_MAX_ATTEMPTS: u64 = 5;
const MIN_POLL: u64 = 5;
const DEFAULT_STATE_DIR: &str = ".hooksd";
const DEFAULT_KEEP_RUN_LOGS: u64 = 30;
const DEFAULT_KEEP_EVENT_LOGS: u64 = 90;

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
    let root = yaml::parse(text)?;
    let fields = root
        .fields()
        .ok_or_else(|| format!("config must be a map of keys, got {}", root.kind()))?;
    reject_unknown_keys("config", fields, &TOP_KEYS)?;

    let state_dir = match root.get("state_dir") {
        Some(Value::Str(s)) => resolve(base, s),
        Some(other) => return Err(format!("state_dir must be text, got {}", other.kind())),
        None => resolve(base, DEFAULT_STATE_DIR),
    };
    let log_dir = match root.get("log_dir") {
        Some(Value::Str(s)) => resolve(base, s),
        Some(other) => return Err(format!("log_dir must be text, got {}", other.kind())),
        None => state_dir.join("logs"),
    };
    let keep_run_logs = whole_number(&root, "keep_run_logs", DEFAULT_KEEP_RUN_LOGS)?;
    let keep_event_logs = whole_number(&root, "keep_event_logs", DEFAULT_KEEP_EVENT_LOGS)?;
    if keep_run_logs > u32::MAX as u64 || keep_event_logs > u32::MAX as u64 {
        return Err("log retention is too large".to_string());
    }
    let webhook_trusted_proxies = match root.get("webhook_trusted_proxies") {
        Some(Value::Seq(items)) => {
            let mut nets = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let text = item.as_str().ok_or_else(|| {
                    format!("webhook_trusted_proxies[{}] must be text, got {}", index, item.kind())
                })?;
                let net = IpNet::parse(text).ok_or_else(|| {
                    format!(
                        "webhook_trusted_proxies[{}]: {:?} is not an IP address or CIDR range",
                        index, text
                    )
                })?;
                nets.push(net);
            }
            nets
        }
        Some(other) => {
            return Err(format!(
                "webhook_trusted_proxies must be a list of addresses or CIDR ranges, got {}",
                other.kind()
            ))
        }
        // Default: the reverse proxy a webhook job talks to is on the same host.
        None => clientip::loopback(),
    };
    let raw_jobs = match root.get("jobs") {
        Some(Value::Seq(items)) => items,
        Some(other) => return Err(format!("jobs must be a list, got {}", other.kind())),
        None => return Err("config has no \"jobs\" list".to_string()),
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

    Ok(Config {
        state_dir,
        log_dir,
        keep_run_logs: keep_run_logs as u32,
        keep_event_logs: keep_event_logs as u32,
        webhook_trusted_proxies,
        jobs,
    })
}

// The secret lives in the environment so it does not sit in a world-readable
// config file. A poll-only config needs none; any webhook job refuses to start
// without a non-empty value.
pub fn webhook_secret_for(jobs: &[Job], value: Option<String>) -> Result<Option<String>, String> {
    let needed = jobs.iter().any(|job| job.mode == Mode::Webhook);
    if !needed {
        return Ok(None);
    }
    match value {
        Some(secret) if !secret.trim().is_empty() => Ok(Some(secret)),
        Some(_) => {
            Err(format!("{} must not be empty when any job uses \"mode: webhook\"", SECRET_ENV))
        }
        None => Err(format!("{} is required when any job uses \"mode: webhook\"", SECRET_ENV)),
    }
}

fn parse_job(index: usize, raw: &Value, base: &Path) -> Result<Job, String> {
    let where_ = format!("jobs[{}]", index);
    let fields =
        raw.fields().ok_or_else(|| format!("{}: must be a map, got {}", where_, raw.kind()))?;
    reject_unknown_keys(&where_, fields, &JOB_KEYS)?;

    let id = required_str(&where_, raw, "id")?;
    if id.is_empty() {
        return Err(format!("{}: id is empty", where_));
    }
    let bad_char =
        id.chars().find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')));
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
        return Err(format!(
            "{}: branch {:?} must be a bare branch name like \"main\"",
            where_, branch
        ));
    }
    if branch.contains(char::is_whitespace) || branch.contains("..") || branch.contains('~') {
        return Err(format!("{}: branch {:?} contains characters git rejects", where_, branch));
    }

    let dir = resolve(base, &required_str(&where_, raw, "dir")?);

    let commands = match raw.get("run") {
        Some(Value::Str(s)) => vec![s.clone()],
        Some(Value::Seq(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (n, item) in items.iter().enumerate() {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return Err(format!("{}: run[{}] must be text", where_, n)),
                }
            }
            out
        }
        Some(other) => {
            return Err(format!("{}: run must be text or a list, got {}", where_, other.kind()))
        }
        None => return Err(format!("{}: missing \"run\"", where_)),
    };
    if commands.is_empty() {
        return Err(format!("{}: run is empty", where_));
    }
    if let Some(blank) = commands.iter().position(|c| c.trim().is_empty()) {
        return Err(format!("{}: run[{}] is blank", where_, blank));
    }

    let mode = match raw.get("mode") {
        Some(Value::Str(s)) if s == "poll" => Mode::Poll,
        Some(Value::Str(s)) if s == "webhook" => Mode::Webhook,
        Some(Value::Str(s)) => {
            return Err(format!("{}: mode must be \"poll\" or \"webhook\", got {:?}", where_, s))
        }
        Some(other) => {
            return Err(format!(
                "{}: mode must be \"poll\" or \"webhook\", got {}",
                where_,
                other.kind()
            ))
        }
        None => Mode::Poll,
    };
    if mode == Mode::Webhook {
        for key in ["poll", "retry"] {
            if raw.get(key).is_some() {
                return Err(format!("{}: {} is only valid with \"mode: poll\"", where_, key));
            }
        }
    }

    let clean = match raw.get("clean") {
        Some(v) => v.as_bool().ok_or_else(|| format!("{}: clean must be true or false", where_))?,
        None => false,
    };
    let sync = match raw.get("sync") {
        Some(Value::Str(s)) if s == "run" => {
            if clean {
                return Err(format!("{}: clean requires \"sync\": \"checkout\"", where_));
            }
            Sync::Run
        }
        Some(Value::Str(s)) if s == "checkout" => Sync::Checkout { clean },
        Some(other) => {
            return Err(format!(
                "{}: sync must be \"run\" or \"checkout\", got {}",
                where_,
                other.kind()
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
    let max_attempts = whole_number(raw, "max_attempts", DEFAULT_MAX_ATTEMPTS)?;
    if max_attempts == 0 {
        return Err(format!("{}: max_attempts must be at least 1", where_));
    }
    if max_attempts > u32::MAX as u64 {
        return Err(format!("{}: max_attempts is too large", where_));
    }
    let keep_run_logs = optional_whole_number(raw, "keep_run_logs")?.map(|n| n as u32);
    let keep_event_logs = optional_whole_number(raw, "keep_event_logs")?.map(|n| n as u32);

    Ok(Job {
        id,
        url,
        branch,
        dir,
        sync,
        mode,
        commands,
        poll: Duration::from_secs(poll),
        timeout: Duration::from_secs(timeout),
        retry: Duration::from_secs(retry),
        max_attempts: max_attempts as u32,
        keep_run_logs,
        keep_event_logs,
    })
}

// A typo in a key name would otherwise be silently ignored.
fn reject_unknown_keys(
    where_: &str,
    fields: &[(String, Value)],
    known: &[&str],
) -> Result<(), String> {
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

fn required_str(where_: &str, object: &Value, key: &str) -> Result<String, String> {
    match object.get(key) {
        Some(Value::Str(s)) => Ok(s.clone()),
        Some(other) => Err(format!("{}: {} must be text, got {}", where_, key, other.kind())),
        None => Err(format!("{}: missing {:?}", where_, key)),
    }
}

fn seconds(where_: &str, object: &Value, key: &str, default: u64) -> Result<u64, String> {
    match object.get(key) {
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("{}: {} must be a whole number of seconds", where_, key)),
        None => Ok(default),
    }
}

fn whole_number(object: &Value, key: &str, default: u64) -> Result<u64, String> {
    Ok(optional_whole_number(object, key)?.unwrap_or(default))
}

fn optional_whole_number(object: &Value, key: &str) -> Result<Option<u64>, String> {
    match object.get(key) {
        Some(v) => v.as_u64().map(Some).ok_or_else(|| format!("{} must be a whole number", key)),
        None => Ok(None),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_in(dir: &str) -> Result<Config, String> {
        parse(dir, Path::new("/srv/hooks"))
    }

    const MINIMAL: &str = "\
jobs:
  - id: site
    url: git@example.com:me/site.git
    branch: main
    dir: /srv/site
    run: make build
";

    #[test]
    fn accepts_a_minimal_job() {
        let cfg = parse_in(MINIMAL).expect("valid");
        assert_eq!(cfg.jobs.len(), 1);
        let job = &cfg.jobs[0];
        assert_eq!(job.id, "site");
        assert_eq!(job.refname(), "refs/heads/main");
        assert_eq!(job.commands, vec!["make build".to_string()]);
        assert_eq!(job.sync, Sync::Run);
        assert_eq!(job.mode, Mode::Poll);
        assert_eq!(job.poll, Duration::from_secs(DEFAULT_POLL));
        assert_eq!(job.timeout, Duration::from_secs(DEFAULT_TIMEOUT));
        assert_eq!(job.retry, Duration::from_secs(DEFAULT_RETRY));
        assert_eq!(job.max_attempts, DEFAULT_MAX_ATTEMPTS as u32);
        assert_eq!(cfg.keep_run_logs, DEFAULT_KEEP_RUN_LOGS as u32);
        assert_eq!(cfg.keep_event_logs, DEFAULT_KEEP_EVENT_LOGS as u32);
    }

    #[test]
    fn resolves_relative_paths_against_the_config_file() {
        let cfg = parse_in(
            "\
state_dir: state
jobs:
  - id: a
    url: u
    branch: main
    dir: work
    run: \"true\"
",
        )
        .expect("valid");
        assert_eq!(cfg.state_dir, PathBuf::from("/srv/hooks/state"));
        assert_eq!(cfg.log_dir, PathBuf::from("/srv/hooks/state/logs"));
        assert_eq!(cfg.jobs[0].dir, PathBuf::from("/srv/hooks/work"));
    }

    #[test]
    fn a_relative_config_path_produces_absolute_paths() {
        // The failure this guards: a relative state directory reaches the child
        // process, whose working directory is the job's, so it cannot be found.
        let cfg = load(Path::new("examples/jobs.yaml")).expect("the shipped example must load");
        assert!(cfg.state_dir.is_absolute(), "{:?}", cfg.state_dir);
        assert!(cfg.log_dir.is_absolute(), "{:?}", cfg.log_dir);
        for job in &cfg.jobs {
            assert!(job.dir.is_absolute(), "{}: {:?}", job.id, job.dir);
            assert_eq!(
                job.sync,
                Sync::Checkout { clean: false },
                "{}: the shipped example must model a job that updates its directory",
                job.id
            );
        }
        assert_eq!(cfg.jobs[0].dir, PathBuf::from("/srv/site"));
    }

    #[test]
    fn normalises_dot_dot_in_paths() {
        let cfg = parse_in(
            "\
state_dir: ../state/./x/../y
jobs:
  - id: a
    url: u
    branch: main
    dir: /d
    run: \"true\"
",
        )
        .expect("valid");
        assert_eq!(cfg.state_dir, PathBuf::from("/srv/state/y"));
    }

    #[test]
    fn parses_checkout_sync_with_clean() {
        let cfg = parse_in(
            "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /srv/a
    run: \"true\"
    sync: checkout
    clean: true
",
        )
        .expect("valid");
        assert_eq!(cfg.jobs[0].sync, Sync::Checkout { clean: true });
    }

    #[test]
    fn accepts_a_command_list() {
        let cfg = parse_in(
            "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /srv/a
    run:
      - one
      - two
",
        )
        .expect("valid");
        assert_eq!(cfg.jobs[0].commands, vec!["one".to_string(), "two".to_string()]);
    }

    #[test]
    fn accepts_a_flow_sequence_of_commands() {
        let cfg = parse_in(
            "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /srv/a
    run: [one, \"two words\"]
",
        )
        .expect("valid");
        assert_eq!(cfg.jobs[0].commands, vec!["one".to_string(), "two words".to_string()]);
    }

    #[test]
    fn per_job_log_retention_overrides_the_default() {
        let cfg = parse_in(
            "\
keep_run_logs: 7
jobs:
  - id: a
    url: u
    branch: main
    dir: /d
    run: \"true\"
    keep_run_logs: 2
",
        )
        .expect("valid");
        assert_eq!(cfg.keep_run_logs, 7);
        assert_eq!(cfg.jobs[0].keep_run_logs, Some(2));
        assert_eq!(cfg.jobs[0].keep_event_logs, None, "falls back to the config default");
    }

    #[test]
    fn rejects_unknown_keys() {
        let err = parse_in(
            "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /srv/a
    run: \"true\"
    pol: 30
",
        )
        .unwrap_err();
        assert!(err.contains("unknown key \"pol\""), "{}", err);

        let err = parse_in("job: []\n").unwrap_err();
        assert!(err.contains("unknown key \"job\""), "{}", err);
    }

    #[test]
    fn rejects_duplicate_ids() {
        let err = parse_in(
            "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /d
    run: \"true\"
  - id: a
    url: u
    branch: dev
    dir: /d
    run: \"true\"
",
        )
        .unwrap_err();
        assert!(err.contains("duplicate id \"a\""), "{}", err);
    }

    #[test]
    fn rejects_unsafe_ids() {
        for id in ["a/b", "a b", "", "a:b"] {
            let text = format!(
                "jobs:\n  - id: \"{}\"\n    url: u\n    branch: main\n    dir: /d\n    run: \"true\"\n",
                id
            );
            assert!(parse_in(&text).is_err(), "id {:?} should be rejected", id);
        }
    }

    #[test]
    fn rejects_bad_branch_names() {
        for branch in ["refs/heads/main", "-x", "a b", "a..b", ""] {
            let text = format!(
                "jobs:\n  - id: a\n    url: u\n    branch: \"{}\"\n    dir: /d\n    run: \"true\"\n",
                branch
            );
            assert!(parse_in(&text).is_err(), "branch {:?} should be rejected", branch);
        }
    }

    #[test]
    fn rejects_empty_and_missing_run() {
        let missing = "jobs:\n  - id: a\n    url: u\n    branch: main\n    dir: /d\n";
        assert!(parse_in(missing).unwrap_err().contains("missing \"run\""));
        let empty = "jobs:\n  - id: a\n    url: u\n    branch: main\n    dir: /d\n    run: []\n";
        assert!(parse_in(empty).unwrap_err().contains("run is empty"));
        let blank =
            "jobs:\n  - id: a\n    url: u\n    branch: main\n    dir: /d\n    run: [\"  \"]\n";
        assert!(parse_in(blank).unwrap_err().contains("is blank"));
    }

    #[test]
    fn rejects_clean_without_checkout() {
        let text = "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /d
    run: \"true\"
    clean: true
";
        assert!(parse_in(text).unwrap_err().contains("clean requires"));
    }

    #[test]
    fn rejects_bad_numbers() {
        let zero_poll = "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /d
    run: \"true\"
    poll: 0
";
        assert!(parse_in(zero_poll).unwrap_err().contains("at least 5"));

        let fractional = "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /d
    run: \"true\"
    poll: 1.5
";
        assert!(parse_in(fractional).unwrap_err().contains("whole number"));

        let zero_attempts = "\
jobs:
  - id: a
    url: u
    branch: main
    dir: /d
    run: \"true\"
    max_attempts: 0
";
        assert!(parse_in(zero_attempts).unwrap_err().contains("at least 1"));
    }

    #[test]
    fn rejects_wrong_shapes() {
        assert!(parse_in("jobs: {}\n").unwrap_err().contains("must be a list"));
        assert!(parse_in("jobs: []\n").unwrap_err().contains("jobs is empty"));
        assert!(parse_in("- a\n").unwrap_err().contains("must be a map"));
        let bad_url = "jobs:\n  - id: a\n    url: 5\n    branch: m\n    dir: /d\n    run: x\n";
        assert!(parse_in(bad_url).unwrap_err().contains("url must be text"));
    }

    #[test]
    fn reports_the_line_of_a_yaml_mistake() {
        let err = parse_in("jobs:\n  - id: a\n   run: broken\n").unwrap_err();
        assert!(err.contains("line"), "{}", err);
    }

    #[test]
    fn accepts_a_webhook_job_without_a_secret_in_the_config() {
        let cfg = parse_in(
            "\
jobs:
  - id: site
    mode: webhook
    url: git@example.com:me/site.git
    branch: main
    dir: /srv/site
    run: make build
",
        )
        .expect("valid");
        assert_eq!(cfg.jobs[0].mode, Mode::Webhook);
    }

    #[test]
    fn rejects_webhook_secret_in_the_config() {
        let err = parse_in(
            "\
webhook_secret: s3cret
jobs:
  - id: site
    mode: webhook
    url: u
    branch: main
    dir: /d
    run: \"true\"
",
        )
        .unwrap_err();
        assert!(err.contains("unknown key \"webhook_secret\""), "{}", err);
    }

    #[test]
    fn a_webhook_job_requires_a_secret_from_the_environment() {
        let cfg = parse_in(
            "\
jobs:
  - id: site
    mode: webhook
    url: u
    branch: main
    dir: /d
    run: \"true\"
",
        )
        .expect("valid");
        let err = webhook_secret_for(&cfg.jobs, None).unwrap_err();
        assert!(err.contains("HOOKS_SECRET is required"), "{}", err);
        let err = webhook_secret_for(&cfg.jobs, Some("   ".to_string())).unwrap_err();
        assert!(err.contains("HOOKS_SECRET must not be empty"), "{}", err);
        assert_eq!(
            webhook_secret_for(&cfg.jobs, Some("s3cret".to_string())).expect("secret"),
            Some("s3cret".to_string())
        );
    }

    #[test]
    fn rejects_an_unknown_mode() {
        let err = parse_in(
            "\
jobs:
  - id: site
    mode: both
    url: u
    branch: main
    dir: /d
    run: \"true\"
",
        )
        .unwrap_err();
        assert!(err.contains("mode must be"), "{}", err);
    }

    #[test]
    fn rejects_poll_settings_on_a_webhook_job() {
        for key in ["poll", "retry"] {
            let text = format!(
                "jobs:\n  - id: site\n    mode: webhook\n    url: u\n    branch: main\n    dir: /d\n    run: \"true\"\n    {}: 30\n",
                key
            );
            let err = parse_in(&text).unwrap_err();
            assert!(err.contains("only valid with"), "{}: {}", key, err);
        }
    }

    #[test]
    fn trusted_proxies_default_to_loopback() {
        let cfg = parse_in(MINIMAL).expect("valid");
        assert!(cfg
            .webhook_trusted_proxies
            .iter()
            .any(|net| net.contains("127.0.0.1".parse().unwrap())));
        assert!(!cfg
            .webhook_trusted_proxies
            .iter()
            .any(|net| net.contains("10.0.0.2".parse().unwrap())));
    }

    #[test]
    fn trusted_proxies_accept_addresses_and_cidr_ranges() {
        let cfg = parse_in(&format!(
            "webhook_trusted_proxies:\n  - 203.0.113.5\n  - 10.0.0.0/8\n  - fd00::/8\n{}",
            MINIMAL
        ))
        .expect("valid");
        assert!(cfg
            .webhook_trusted_proxies
            .iter()
            .any(|net| net.contains("203.0.113.5".parse().unwrap())));
        assert!(cfg
            .webhook_trusted_proxies
            .iter()
            .any(|net| net.contains("10.4.5.6".parse().unwrap())));
        assert!(cfg
            .webhook_trusted_proxies
            .iter()
            .any(|net| net.contains("fd12::1".parse().unwrap())));
        assert!(!cfg
            .webhook_trusted_proxies
            .iter()
            .any(|net| net.contains("127.0.0.1".parse().unwrap())));
    }

    #[test]
    fn an_unparseable_trusted_proxy_is_refused() {
        let err =
            parse_in(&format!("webhook_trusted_proxies:\n  - 10.0.0.0/8\n  - nope\n{}", MINIMAL))
                .expect_err("must refuse");
        assert!(err.contains("webhook_trusted_proxies[1]"), "{}", err);

        let not_a_list = parse_in(&format!("webhook_trusted_proxies: 10.0.0.1\n{}", MINIMAL))
            .expect_err("must refuse");
        assert!(not_a_list.contains("must be a list"), "{}", not_a_list);
    }

    #[test]
    fn a_poll_only_config_needs_no_secret() {
        let cfg = parse_in(
            "\
jobs:
  - id: site
    mode: poll
    url: u
    branch: main
    dir: /d
    run: \"true\"
",
        )
        .expect("valid");
        assert_eq!(webhook_secret_for(&cfg.jobs, None).expect("poll jobs need no secret"), None);
    }
}
