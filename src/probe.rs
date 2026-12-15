// Remote branch probing. Delegating to the git binary keeps us free of a git
// protocol implementation, and it inherits the machine's credentials, proxies
// and ssh config, which is what users expect.

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum Probe {
    // The branch exists at this commit.
    Sha(String),
    // The branch is not on the remote. Deleted, renamed, or never pushed.
    Gone,
    // Could not tell. Network, auth, or a git that would not answer in time.
    Err(String),
}

// Hard ceiling for one probe. A git that hangs must not stall a whole round.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

pub fn branch(url: &str, refname: &str) -> Probe {
    branch_within(url, refname, PROBE_TIMEOUT)
}

fn branch_within(url: &str, refname: &str, timeout: Duration) -> Probe {
    let mut command = Command::new("git");
    command
        .args(["ls-remote", "--heads", url, refname])
        // Without these, a private repository makes git wait for a password on a
        // terminal that does not exist, and the job hangs forever.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=10")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return Probe::Err(format!("cannot run git: {}", e)),
    };

    // Drain both pipes on their own threads. Waiting first and reading after
    // deadlocks once the child fills a pipe buffer.
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let read_out = thread::spawn(move || read_all(stdout));
    let read_err = thread::spawn(move || read_all(stderr));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            // Waiting for a child git that a webhook just asked for; not idle.
            Ok(None) => thread::sleep(Duration::from_millis(20)), // allow-sleep-waits: waiting for the git child
            Err(e) => return Probe::Err(format!("cannot wait for git: {}", e)),
        }
    };

    let out = read_out.join().unwrap_or_default();
    let err = read_err.join().unwrap_or_default();

    let status = match status {
        Some(status) => status,
        None => return Probe::Err(format!("git ls-remote timed out after {}s", timeout.as_secs())),
    };
    if !status.success() {
        let message = String::from_utf8_lossy(&err);
        let first = message.lines().next().unwrap_or("").trim();
        let detail = if first.is_empty() {
            format!("exit code {:?}", status.code())
        } else {
            first.to_string()
        };
        return Probe::Err(detail);
    }

    parse_heads(&String::from_utf8_lossy(&out), refname)
}

fn read_all(mut pipe: impl Read) -> Vec<u8> {
    let mut buffer = Vec::new();
    let _ = pipe.read_to_end(&mut buffer);
    buffer
}

// git prints "<sha>\t<ref>" per match. An empty result is a success exit code
// with no lines, which is how a deleted branch looks.
fn parse_heads(output: &str, refname: &str) -> Probe {
    for line in output.lines() {
        let mut parts = line.splitn(2, '\t');
        let sha = parts.next().unwrap_or("").trim();
        let name = parts.next().unwrap_or("").trim();
        if name == refname && is_object_id(sha) {
            return Probe::Sha(sha.to_ascii_lowercase());
        }
    }
    Probe::Gone
}

fn is_object_id(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

// The one abbreviation of a commit for humans: eight characters, or the whole
// thing when it is shorter.
//
// Five modules used to slice a sha at eight bytes by hand: four copies of the
// same three-line guard under three names, and one inline
// "8.min(sha.len())" that the others could not reuse. A second copy of "how much
// of a sha do we show" is a second answer to a question nobody asked twice. The
// four copies agreed this time, which is why nothing failed; they could not be
// kept in agreement except by editing all four.
pub fn short(sha: &str) -> &str {
    const KEEP: usize = 8;
    if sha.len() >= KEEP {
        &sha[..KEEP]
    } else {
        sha
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn reads_a_matching_line() {
        let output = format!("{}\trefs/heads/main\n", SHA);
        assert_eq!(parse_heads(&output, "refs/heads/main"), Probe::Sha(SHA.to_string()));
    }

    #[test]
    fn ignores_other_branches() {
        let output = format!("{}\trefs/heads/develop\n{}\trefs/heads/main\n", "a".repeat(40), SHA);
        assert_eq!(parse_heads(&output, "refs/heads/main"), Probe::Sha(SHA.to_string()));
    }

    #[test]
    fn empty_output_means_gone() {
        // This is the trap: git exits 0 with no lines for a branch that is gone.
        assert_eq!(parse_heads("", "refs/heads/main"), Probe::Gone);
        assert_eq!(parse_heads("\n\n", "refs/heads/main"), Probe::Gone);
    }

    #[test]
    fn near_miss_names_do_not_match() {
        let output = format!("{}\trefs/heads/mainline\n", SHA);
        assert_eq!(parse_heads(&output, "refs/heads/main"), Probe::Gone);
    }

    #[test]
    fn rejects_a_malformed_sha() {
        let output = "not-a-sha\trefs/heads/main\n";
        assert_eq!(parse_heads(output, "refs/heads/main"), Probe::Gone);
    }

    #[test]
    fn accepts_sha256_length() {
        let sha256 = "a".repeat(64);
        assert_eq!(
            parse_heads(&format!("{}\trefs/heads/main\n", sha256), "refs/heads/main"),
            Probe::Sha(sha256)
        );
    }

    #[test]
    fn lowercases_the_sha() {
        let upper = "ABCDEF0123456789ABCDEF0123456789ABCDEF01";
        assert_eq!(
            parse_heads(&format!("{}\trefs/heads/main\n", upper), "refs/heads/main"),
            Probe::Sha(upper.to_ascii_lowercase())
        );
    }

    #[test]
    fn a_missing_repository_is_an_error_not_gone() {
        let probe =
            branch_within("/nonexistent/path/repo.git", "refs/heads/main", Duration::from_secs(10));
        match probe {
            Probe::Err(message) => assert!(!message.is_empty()),
            other => panic!("expected an error, got {:?}", other),
        }
    }

    #[test]
    fn a_real_repository_reports_gone_for_an_unknown_branch() {
        let repo = make_repo("probe-gone");
        let probe =
            branch_within(repo.to_str().expect("utf8"), "refs/heads/nope", Duration::from_secs(20));
        assert_eq!(probe, Probe::Gone);
    }

    #[test]
    fn a_real_repository_reports_the_commit() {
        let repo = make_repo("probe-sha");
        let probe =
            branch_within(repo.to_str().expect("utf8"), "refs/heads/main", Duration::from_secs(20));
        match probe {
            Probe::Sha(sha) => assert_eq!(sha.len(), 40),
            other => panic!("expected a sha, got {:?}", other),
        }
    }

    // Builds a bare repository with one commit on main, using git itself.
    fn make_repo(name: &str) -> std::path::PathBuf {
        let base = crate::testutil::scratch(&format!("probe-{}", name));
        let bare = base.join("remote.git");
        let work = base.join("work");
        run(&base, &["git", "init", "-q", "--bare", bare.to_str().expect("utf8")]);
        run(&base, &["git", "init", "-q", "-b", "main", work.to_str().expect("utf8")]);
        run(&work, &["git", "config", "user.email", "t@example.com"]);
        run(&work, &["git", "config", "user.name", "t"]);
        std::fs::write(work.join("a.txt"), "a\n").expect("write");
        run(&work, &["git", "add", "."]);
        run(&work, &["git", "commit", "-qm", "init"]);
        run(&work, &["git", "push", "-q", bare.to_str().expect("utf8"), "main"]);
        bare
    }

    fn run(dir: &std::path::Path, argv: &[&str]) {
        let status =
            Command::new(argv[0]).args(&argv[1..]).current_dir(dir).status().expect("spawn");
        assert!(status.success(), "{:?} failed", argv);
    }
}
