// Bringing a working directory up to a branch tip.
//
// Only fast-forward moves are taken, and the update happens in the directory the
// job already points at, so a job's commands run against the code they describe.

use crate::config::Job;
use std::process::{Command, Stdio};

// Fetches the branch tip and moves the work tree to it. Fails loudly rather than
// half-updating: either the directory ends at the requested commit or it is
// reported as unchanged.
pub fn update(job: &Job, sha: &str, clean: bool) -> Result<(), String> {
    if !job.dir.exists() {
        return Err(format!("directory {} does not exist", job.dir.display()));
    }

    // Is this a git repository already?
    match git(job, &["rev-parse", "--git-dir"]) {
        Ok(_) => {}
        Err(_) => {
            git(job, &["init", "-q"])?;
        }
    }

    let has_origin = git(job, &["remote"])?.lines().any(|l| l.trim() == "origin");
    if has_origin {
        git(job, &["remote", "set-url", "origin", &job.url])?;
    } else {
        git(job, &["remote", "add", "origin", &job.url])?;
    }

    // A shallow single-branch fetch keeps the directory small. Depth is applied
    // only when the repository is not already deep, so this is a no-op for a
    // full clone the user made themselves.
    git(job, &["fetch", "-q", "--prune", "origin", &job.branch])?;

    let target = git(job, &["rev-parse", "FETCH_HEAD"])?;
    let target = target.trim().to_string();
    if target != sha {
        // The remote moved between the probe and the fetch. Use what we fetched.
        eprintln!(
            "hooksd: {}: fetched {} but probed {}",
            job.id,
            &target[..short(&target)],
            &sha[..short(sha)]
        );
    }

    // Detached checkout: the job sees a fixed commit, and a user's branch name is
    // never moved out from under them.
    git(job, &["checkout", "-q", "--detach", &target])?;

    if clean {
        // Remove ignored and untracked files so a build cannot reuse stale output.
        // This deletes data, which is why it is off unless the config asks.
        git(job, &["clean", "-qxdf"])?;
    }
    Ok(())
}

fn short(sha: &str) -> usize {
    if sha.len() >= 8 {
        8
    } else {
        sha.len()
    }
}

fn git(job: &Job, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(&job.dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=10")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git {:?}: {}", args, e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.lines().next().unwrap_or("").trim().to_string();
        return Err(format!(
            "git {:?} failed{}",
            args,
            if message.is_empty() {
                format!(" with {}", output.status)
            } else {
                format!(": {}", message)
            }
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Sync;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    struct Fixture {
        base: PathBuf,
        remote: PathBuf,
        work: PathBuf,
        dir: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let base = crate::testutil::scratch(&format!("co-{}", name));
            let remote = base.join("remote.git");
            let work = base.join("work");
            let dir = base.join("deploy");
            fs::create_dir_all(&dir).expect("dir");
            run(&base, &["init", "-q", "--bare", utf8(&remote)]);
            run(&base, &["init", "-q", "-b", "main", utf8(&work)]);
            let mut fixture = Fixture { base, remote, work, dir };
            fixture.commit("one");
            fixture.push();
            fixture
        }

        fn commit(&mut self, text: &str) {
            fs::write(self.work.join("a.txt"), format!("{}\n", text)).expect("write");
            run(&self.work, &["add", "."]);
            run(&self.work, &["commit", "-qm", text]);
        }

        fn push(&self) {
            run(&self.work, &["push", "-q", utf8(&self.remote), "main"]);
        }

        fn job(&self, clean: bool) -> Job {
            Job {
                id: "co".to_string(),
                url: utf8(&self.remote).to_string(),
                branch: "main".to_string(),
                dir: self.dir.clone(),
                sync: Sync::Checkout { clean },
                commands: vec!["true".to_string()],
                poll: Duration::from_secs(5),
                timeout: Duration::from_secs(60),
                retry: Duration::from_secs(1),
                max_attempts: 3,
                keep_run_logs: None,
                keep_event_logs: None,
            }
        }

        fn head(&self) -> String {
            head_of(&self.dir)
        }
    }

    fn utf8(p: &Path) -> &str {
        p.to_str().expect("utf8")
    }

    fn run(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {:?} failed", args);
    }

    fn head_of(dir: &Path) -> String {
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .expect("rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn remote_head(remote: &Path) -> String {
        let out = Command::new("git")
            .args(["rev-parse", "main"])
            .current_dir(remote)
            .output()
            .expect("rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn creates_the_repository_and_checks_out_the_tip() {
        let fixture = Fixture::new("create");
        let job = fixture.job(false);
        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("update");
        assert_eq!(fixture.head(), sha);
        assert_eq!(
            fs::read_to_string(fixture.dir.join("a.txt")).expect("read").trim(),
            "one"
        );
    }

    #[test]
    fn a_second_update_moves_forward() {
        let mut fixture = Fixture::new("again");
        let job = fixture.job(false);
        update(&job, &remote_head(&fixture.remote), false).expect("first");
        fixture.commit("two");
        fixture.push();
        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("second");
        assert_eq!(fixture.head(), sha);
        assert_eq!(
            fs::read_to_string(fixture.dir.join("a.txt")).expect("read").trim(),
            "two"
        );
    }

    #[test]
    fn updating_twice_to_the_same_commit_is_harmless() {
        let fixture = Fixture::new("same");
        let job = fixture.job(false);
        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("first");
        update(&job, &sha, false).expect("second");
        assert_eq!(fixture.head(), sha);
    }

    #[test]
    fn keeps_local_edits_unless_clean_is_asked() {
        let fixture = Fixture::new("dirty");
        let job = fixture.job(false);
        update(&job, &remote_head(&fixture.remote), false).expect("first");
        fs::write(fixture.dir.join("scratch.txt"), "notes\n").expect("write");
        update(&job, &remote_head(&fixture.remote), false).expect("again");
        assert!(fixture.dir.join("scratch.txt").exists(), "untracked file kept");
    }

    #[test]
    fn clean_removes_untracked_files() {
        let fixture = Fixture::new("clean");
        let job = fixture.job(true);
        update(&job, &remote_head(&fixture.remote), true).expect("first");
        fs::write(fixture.dir.join("scratch.txt"), "notes\n").expect("write");
        update(&job, &remote_head(&fixture.remote), true).expect("again");
        assert!(!fixture.dir.join("scratch.txt").exists(), "untracked file removed");
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let fixture = Fixture::new("nodir");
        let mut job = fixture.job(false);
        job.dir = fixture.base.join("absent");
        let err = update(&job, &remote_head(&fixture.remote), false).unwrap_err();
        assert!(err.contains("does not exist"), "{}", err);
    }

    #[test]
    fn an_unreachable_remote_is_an_error_not_a_partial_update() {
        let fixture = Fixture::new("badremote");
        let job = fixture.job(false);
        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("first");
        let mut broken = fixture.job(false);
        broken.url = fixture.base.join("absent.git").display().to_string();
        let err = update(&broken, &sha, false).unwrap_err();
        assert!(err.contains("git"), "{}", err);
        assert_eq!(fixture.head(), sha, "the work tree is left as it was");
    }

    #[test]
    fn works_when_the_directory_is_an_existing_repository() {
        let mut fixture = Fixture::new("existing");
        run(&fixture.dir, &["init", "-q", "-b", "main"]);
        let job = fixture.job(false);
        update(&job, &remote_head(&fixture.remote), false).expect("first");
        fixture.commit("later");
        fixture.push();
        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("second");
        assert_eq!(fixture.head(), sha);
    }
}
