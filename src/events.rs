// Append-only event log in JSON Lines form.
//
// One record per line makes the file greppable and safe to append to, and a
// half-written final line is recoverable by ignoring it. One file per day keeps
// any single file small enough to open.

use crate::json::{self, Json};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct EventLog {
    dir: PathBuf,
}

impl EventLog {
    pub fn new(dir: &Path) -> EventLog {
        EventLog { dir: dir.to_path_buf() }
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)
    }

    pub fn path_for(&self, unix_seconds: u64) -> PathBuf {
        self.dir.join(format!("{}.jsonl", day_stamp(unix_seconds)))
    }

    pub fn append(&self, record: &Json) -> std::io::Result<()> {
        self.ensure()?;
        let mut line = String::new();
        json::write(record, &mut line);
        line.push('\n');
        let path = self.path_for(crate::state::now());
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(line.as_bytes())
    }
}

// UTC date, so log rotation does not depend on the host timezone.
fn day_stamp(unix_seconds: u64) -> String {
    let days = (unix_seconds / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}", year, month, day)
}

// Howard Hinnant's days-to-civil algorithm, which avoids needing a date library.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        crate::testutil::scratch(&format!("events-{}", name))
    }

    #[test]
    fn day_stamp_matches_known_dates() {
        assert_eq!(day_stamp(0), "1970-01-01");
        assert_eq!(day_stamp(86_399), "1970-01-01");
        assert_eq!(day_stamp(86_400), "1970-01-02");
        // 2000-03-01 covers the leap-year branch in the algorithm.
        assert_eq!(day_stamp(951_782_400), "2000-02-29");
        assert_eq!(day_stamp(951_868_800), "2000-03-01");
        assert_eq!(day_stamp(1_700_000_000), "2023-11-14");
    }

    #[test]
    fn appends_one_line_per_record() {
        let dir = temp_dir("append");
        let log = EventLog::new(&dir);
        log.append(&Json::Obj(vec![("event".into(), Json::Str("one".into()))])).expect("first");
        log.append(&Json::Obj(vec![("event".into(), Json::Str("two".into()))])).expect("second");
        let files: Vec<_> = std::fs::read_dir(&dir)
            .expect("read")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        assert_eq!(files.len(), 1, "one file per day");
        let text = std::fs::read_to_string(&files[0]).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let parsed = json::parse(line).expect("each line is valid JSON");
            assert!(parsed.get("event").is_some());
        }
    }

    #[test]
    fn creates_the_directory_on_first_write() {
        let dir = temp_dir("mkdir").join("nested");
        let log = EventLog::new(&dir);
        log.append(&Json::Obj(vec![])).expect("append");
        assert!(dir.exists());
    }

    #[test]
    fn a_partial_last_line_does_not_break_earlier_ones() {
        let dir = temp_dir("partial");
        let log = EventLog::new(&dir);
        log.append(&Json::Obj(vec![("n".into(), Json::Num(1.0))])).expect("first");
        let path = log.path_for(crate::state::now());
        let mut file = OpenOptions::new().append(true).open(&path).expect("open");
        file.write_all(b"{\"n\":2").expect("partial"); // simulate a crash mid-write
        let text = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(json::parse(lines[0]).is_ok());
        assert!(json::parse(lines[1]).is_err());
    }
}
