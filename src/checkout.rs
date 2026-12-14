// Bringing a working directory up to a branch tip.
//
// The job owns one branch in the directory it points at, and moves that branch
// forward. It is not a detached HEAD: a directory left behind at a fixed commit
// is how the operator's own branch ends up at an old commit with their new
// commits reachable only through a reflog.
//
// "git pull" is what an operator would type, and this is the same thing spelled
// out: fetch the branch, check it out, fast-forward it. Spelled out because the
// checks below are the part worth keeping out of someone's shell.

use crate::config::Job;
use std::process::{Command, Stdio};

// Returns whether HEAD moved. A directory already at the target has nothing
// new to deploy, which lets the caller skip a run that would repeat work after
// an interrupted self-restart.
pub fn update(job: &Job, sha: &str, clean: bool) -> Result<bool, String> {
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

    // A refspec, not a bare branch name, so FETCH_HEAD names the remote ref that
    // was asked for. A bare name leaves FETCH_HEAD ambiguously recorded when a
    // tag of the same name exists, and the tip read next would be the tag.
    let refspec = format!("refs/heads/{}:{}", job.branch, tracking(&job.branch));
    git(job, &["fetch", "-q", "--prune", "origin", &refspec])?;

    let target = git(job, &["rev-parse", "FETCH_HEAD"])?;
    let target = target.trim().to_string();
    if target != sha {
        // The remote moved between the probe and the fetch. Use what we fetched,
        // because this is the commit sitting on disk.
        eprintln!(
            "hooksd: {}: fetched {} but probed {}",
            job.id,
            crate::probe::short(&target),
            crate::probe::short(sha)
        );
    }

    // The branch may have local commits the remote lacks. Moving it to the remote
    // tip would make those commits unreachable except through the reflog, which is
    // the state this function exists to avoid, so refuse instead. Merging them
    // would be a different program: it has to decide what a conflicted deploy
    // means, and it would leave a merge commit the next poll cannot reproduce.
    let local = read_branch(job, &job.branch);
    if let Some(local) = local.as_deref() {
        if local != target && !is_ancestor(job, local, &target)? {
            return Err(format!(
                "branch {} in {} has commit {} that the remote does not have; \
move it into the remote or delete it, then this job can follow it again",
                job.branch,
                job.dir.display(),
                crate::probe::short(local)
            ));
        }
    }

    let before = head(job);

    // Check out the branch before moving it. On a branch that is already checked
    // out, "git branch -f" refuses to move it, so the fast-forward has to go
    // through the work tree itself. That also keeps the checked-out files exactly
    // the commit they claim to be.
    let named = format!("refs/heads/{}", job.branch);
    let current = git(job, &["symbolic-ref", "-q", "HEAD"]).unwrap_or_default();
    if current.trim() != named {
        git(job, &["checkout", "-q", &job.branch])?;
    }

    // Fast-forward only. A branch that is behind moves; one that has diverged was
    // refused above; one that is ahead cannot happen, because its commits would
    // not be ancestors of the target.
    match git(job, &["merge", "-q", "--ff-only", &target]) {
        Ok(_) => {}
        Err(e) => {
            return Err(format!(
                "cannot fast-forward {} to {}: {}",
                job.branch,
                crate::probe::short(&target),
                e
            ))
        }
    }

    if clean {
        // Remove ignored and untracked files so a build cannot reuse stale output.
        // This deletes data, which is why it is off unless the config asks.
        git(job, &["clean", "-qxdf"])?;
    }
    Ok(before.as_deref() != Some(target.as_str()))
}

// The commit checked out in the job's directory, or None when the directory is
// not a repository or has no commits yet. None rather than a sentinel string, so
// a directory with no HEAD is left out of the record instead of being named.
pub fn head(job: &Job) -> Option<String> {
    git(job, &["rev-parse", "-q", "--verify", "HEAD"])
        .ok()
        .map(|out| out.trim().to_string())
        .filter(|head| !head.is_empty())
}

fn tracking(branch: &str) -> String {
    format!("refs/remotes/origin/{}", branch)
}

// The commit a local branch points at, or None when there is no such branch.
fn read_branch(job: &Job, branch: &str) -> Option<String> {
    git(job, &["rev-parse", "-q", "--verify", &format!("refs/heads/{}", branch)])
        .ok()
        .map(|out| out.trim().to_string())
        .filter(|sha| !sha.is_empty())
}

fn is_ancestor(job: &Job, ancestor: &str, descendant: &str) -> Result<bool, String> {
    let status = Command::new("git")
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(&job.dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git merge-base: {}", e))?;
    match status.status.code() {
        Some(0) => Ok(true),
        // 1 is the answer "no", which is a fact rather than a failure to ask.
        Some(1) => Ok(false),
        _ => {
            let stderr = String::from_utf8_lossy(&status.stderr);
            Err(stderr.lines().next().unwrap_or("merge-base failed").to_string())
        }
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
    use crate::config::{Mode, Sync};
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
                mode: Mode::Poll,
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

        // The branch the directory is on, or None when HEAD is detached. This is
        // the assertion the old design could not make.
        fn current_branch(&self) -> Option<String> {
            let out = Command::new("git")
                .args(["symbolic-ref", "-q", "--short", "HEAD"])
                .current_dir(&self.dir)
                .output()
                .expect("symbolic-ref");
            if out.status.success() {
                Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
            } else {
                None
            }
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
    fn the_directory_head_is_the_commit_it_has_checked_out() {
        let fixture = Fixture::new("head");
        let job = fixture.job(false);
        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("update");
        assert_eq!(head(&job).as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn a_directory_that_is_not_a_repository_has_no_head() {
        let fixture = Fixture::new("nohead");
        let job = fixture.job(false);
        assert_eq!(head(&job), None, "{} is not a repository", fixture.dir.display());
    }

    #[test]
    fn creates_the_repository_and_checks_out_the_branch() {
        let fixture = Fixture::new("create");
        let job = fixture.job(false);
        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("update");
        assert_eq!(fixture.head(), sha);
        assert_eq!(
            fixture.current_branch().as_deref(),
            Some("main"),
            "the directory is on the branch it follows, not on a fixed commit"
        );
        assert_eq!(fs::read_to_string(fixture.dir.join("a.txt")).expect("read").trim(), "one");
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
        assert_eq!(fixture.current_branch().as_deref(), Some("main"));
        assert_eq!(fs::read_to_string(fixture.dir.join("a.txt")).expect("read").trim(), "two");
    }

    #[test]
    fn updating_twice_to_the_same_commit_is_harmless() {
        let fixture = Fixture::new("same");
        let job = fixture.job(false);
        let sha = remote_head(&fixture.remote);
        assert!(update(&job, &sha, false).expect("first"), "first update moves HEAD");
        assert!(
            !update(&job, &sha, false).expect("second"),
            "second update leaves HEAD where it was"
        );
        assert_eq!(fixture.head(), sha);
        assert_eq!(fixture.current_branch().as_deref(), Some("main"));
    }

    // The failure this guards: a deploy directory left on a detached HEAD, so the
    // operator's own commits pile up outside every branch and only the reflog
    // remembers them.
    #[test]
    fn a_directory_sitting_on_a_fixed_commit_is_moved_onto_the_branch() {
        let mut fixture = Fixture::new("detached");
        let job = fixture.job(false);
        update(&job, &remote_head(&fixture.remote), false).expect("first");
        run(&fixture.dir, &["checkout", "-q", "--detach", "HEAD"]);
        assert_eq!(fixture.current_branch(), None, "detached to begin with");

        fixture.commit("two");
        fixture.push();
        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("update from a detached directory");
        assert_eq!(fixture.current_branch().as_deref(), Some("main"));
        assert_eq!(fixture.head(), sha);
    }

    // Moving the branch would strand these commits, so the update stops and says
    // so. The alternative, a silent reset, is how work gets lost.
    #[test]
    fn a_local_commit_the_remote_lacks_stops_the_update() {
        let mut fixture = Fixture::new("ahead");
        let job = fixture.job(false);
        update(&job, &remote_head(&fixture.remote), false).expect("first");

        fs::write(fixture.dir.join("local.txt"), "mine\n").expect("write");
        run(&fixture.dir, &["add", "."]);
        run(&fixture.dir, &["commit", "-qm", "local only"]);
        let local = fixture.head();

        fixture.commit("two");
        fixture.push();
        let err = update(&job, &remote_head(&fixture.remote), false).unwrap_err();
        assert!(err.contains("does not have"), "{}", err);
        assert_eq!(fixture.head(), local, "the local commit is still where it was");
        assert_eq!(fixture.current_branch().as_deref(), Some("main"));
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
        assert_eq!(fixture.current_branch().as_deref(), Some("main"));
    }

    // A branch that is behind the remote must still move forward, which is the
    // case a checked-out branch makes awkward for "git branch -f".
    #[test]
    fn a_branch_behind_the_remote_is_fast_forwarded() {
        let mut fixture = Fixture::new("behind");
        let job = fixture.job(false);
        update(&job, &remote_head(&fixture.remote), false).expect("first");
        // Move the local branch back to a commit the remote also has.
        let first = fixture.head();
        fixture.commit("two");
        fixture.push();
        run(&fixture.dir, &["reset", "-q", "--hard", &first]);
        assert_eq!(fixture.head(), first);

        let sha = remote_head(&fixture.remote);
        update(&job, &sha, false).expect("update");
        assert_eq!(fixture.head(), sha);
    }
}
