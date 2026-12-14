// Event log: append-only JSON Lines, one file per day, older files deleted.
//
// A day file is opened once and written to by every job thread, so appends are
// short and the file handle is shared. Rotation happens when the date changes or
// when a writer notices the file it holds is no longer the current one, which
// keeps a long-running daemon from writing yesterday's events into today's file.

use crate::json;
use crate::value::{write_json, Value};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub struct EventLog {
    dir: PathBuf,
    inner: Mutex<Open>,
}

struct Open {
    // The date the current file belongs to.
    day: String,
    writer: Option<BufWriter<std::fs::File>>,
}

impl EventLog {
    pub fn new(dir: &Path) -> EventLog {
        EventLog {
            dir: dir.to_path_buf(),
            inner: Mutex::new(Open { day: String::new(), writer: None }),
        }
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)
    }

    pub fn path_for(&self, unix_seconds: u64) -> PathBuf {
        self.dir.join(format!("{}.jsonl", day_stamp(unix_seconds)))
    }

    // One record per line. A logging failure never stops the daemon; the caller
    // reports it once and carries on.
    pub fn append(&self, record: &Value) -> std::io::Result<()> {
        self.ensure()?;
        let mut line = String::new();
        write_json(record, &mut line);
        line.push('\n');

        let today = day_stamp(crate::state::now());
        let mut open = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // The date changed, or a rotation removed the file underneath us.
        if open.day != today || open.writer.is_none() {
            open.writer = Some(BufWriter::new(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.path_for(crate::state::now()))?,
            ));
            open.day = today;
        }
        let writer = open.writer.as_mut().expect("just opened");
        writer.write_all(line.as_bytes())?;
        writer.flush()
    }

    // Drops the open handle so a rotation can move or delete the current file.
    pub fn close(&self) {
        let mut open = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut writer) = open.writer.take() {
            let _ = writer.flush();
        }
        open.day.clear();
    }

    // Deletes this job's events from days past its own retention, inside the
    // shared day file. Each line is JSON, so a job can be filtered out on its own.
    pub fn prune_job(&self, job_id: &str, keep_days: u32, now_unix: u64) -> std::io::Result<usize> {
        if keep_days == 0 {
            return Ok(0);
        }
        let cutoff = cutoff_stamp(now_unix, keep_days);
        let mut rewritten = 0;
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if parse_day_stamp(stem).is_none() || stem >= cutoff.as_str() {
                continue;
            }
            let text = std::fs::read_to_string(&path)?;
            let mut kept: Vec<&str> = Vec::new();
            let mut dropped = false;
            for line in text.lines() {
                let belongs = json::parse(line)
                    .ok()
                    .and_then(|v| v.get("job").and_then(|j| j.as_str()).map(|j| j == job_id))
                    .unwrap_or(false);
                if belongs {
                    dropped = true;
                } else {
                    kept.push(line);
                }
            }
            if !dropped {
                continue;
            }
            self.close();
            // Rewrite through a temp file so a crash cannot truncate history.
            if kept.is_empty() {
                std::fs::remove_file(&path)?;
            } else {
                let mut body = kept.join("\n");
                body.push('\n');
                crate::state::write_atomic(&path, body.as_bytes())?;
            }
            rewritten += 1;
        }
        Ok(rewritten)
    }

    // Deletes day files older than keep_days and reports how many went.
    pub fn prune(&self, keep_days: u32, now_unix: u64) -> std::io::Result<usize> {
        if keep_days == 0 {
            return Ok(0);
        }
        let cutoff_day = cutoff_stamp(now_unix, keep_days);
        let mut removed = 0;
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // Only names this module produced are eligible.
            if parse_day_stamp(stem).is_none() {
                continue;
            }
            // String compare works because the stamp is zero padded and fixed width.
            if stem < cutoff_day.as_str() {
                match std::fs::remove_file(&path) {
                    Ok(()) => removed += 1,
                    Err(e) => eprintln!("hooksd: cannot remove {}: {}", path.display(), e),
                }
            }
        }
        Ok(removed)
    }
}

const SECONDS_PER_DAY: u64 = 86_400;

// UTC date, so rotation does not depend on the host timezone.
//
// This module owns the conversion between days and seconds. Every retention
// cutoff, directory name and file name goes through here, because the off-by-one
// between "keep N days" and "N-1 days before today" is silent, and it was once
// wrong in one of three copies.
pub fn day_stamp(unix_seconds: u64) -> String {
    let days = (unix_seconds / SECONDS_PER_DAY) as i64;
    let (year, month, day) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}", year, month, day)
}

// The oldest day a retention of keep_days still keeps, as a date stamp.
//
// Keeping N days means today plus the N-1 days before it, so the cutoff is the
// start of the oldest kept day. A retention of 0 or 1 yields today, which makes
// the caller's comparison keep nothing older than the current day.
pub fn cutoff_stamp(now_unix: u64, keep_days: u32) -> String {
    let back = keep_days.saturating_sub(1) as u64;
    day_stamp(now_unix.saturating_sub(back * SECONDS_PER_DAY))
}

// HHMMSS in UTC, matching the date directories the stamp is written into.
pub fn clock_stamp(unix_seconds: u64) -> String {
    let secs = unix_seconds % SECONDS_PER_DAY;
    format!("{:02}{:02}{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

// YYYY-MM-DD HH:mm:ss in the host's local time, for lines a human reads directly.
//
// Local, not UTC, because the console line appears in a journal whose own prefix
// is local. Two clocks eight hours apart on one line reads as a bug in this
// program, and the reader would be right to think so.
//
// File names and retention stay UTC (see day_stamp): those are keys that get
// compared and sorted, and a name that shifted with the host timezone would
// reorder one day's logs against another's.
pub fn time_stamp(unix_seconds: u64) -> String {
    time_stamp_at(unix_seconds, local_offset(unix_seconds))
}

// The civil conversion on its own, so the arithmetic is assertable without
// depending on the host's timezone.
fn time_stamp_at(unix_seconds: u64, offset_seconds: i64) -> String {
    let local = unix_seconds as i64 + offset_seconds;
    let days = local.div_euclid(SECONDS_PER_DAY as i64);
    let secs = local.rem_euclid(SECONDS_PER_DAY as i64) as u64;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        year,
        month,
        day,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

// How far the host's wall clock is from UTC at this instant, daylight saving
// included.
//
// std has no timezone database and a zone table is not worth a crate, but the C
// library this process already links against has one. Only the nine int fields
// of struct tm are read, because those are the ones glibc and musl agree on; the
// offset is then derived by converting the broken-down time back, rather than
// trusting whatever follows those fields on this platform.
fn local_offset(unix_seconds: u64) -> i64 {
    #[repr(C)]
    struct Tm {
        sec: i32,
        min: i32,
        hour: i32,
        mday: i32,
        mon: i32,
        year: i32,
        wday: i32,
        yday: i32,
        isdst: i32,
    }
    extern "C" {
        fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
    }
    let time = unix_seconds as i64;
    let mut tm =
        Tm { sec: 0, min: 0, hour: 0, mday: 0, mon: 0, year: 0, wday: 0, yday: 0, isdst: 0 };
    // A null return means the library could not convert it; UTC is the fallback,
    // because a plainly labelled UTC time beats a guess.
    if unsafe { localtime_r(&time, &mut tm) }.is_null() {
        return 0;
    }
    let days = days_from_civil(tm.year as i64 + 1900, tm.mon as u32 + 1, tm.mday as u32);
    let local =
        days * SECONDS_PER_DAY as i64 + tm.hour as i64 * 3600 + tm.min as i64 * 60 + tm.sec as i64;
    local - time
}

// Whether a file or directory name is a day stamp this program produced.
//
// Retention deletes by name, so "does this look like a date" is the guard that
// keeps a rotation from deleting a directory it did not create. It lives here
// with the stamp it recognises: a second copy is how a name one module writes
// stops being a name the other recognises.
pub fn is_day_stamp(text: &str) -> bool {
    parse_day_stamp(text).is_some()
}

fn parse_day_stamp(text: &str) -> Option<(i64, u32, u32)> {
    let mut parts = text.split('-');
    let year = parts.next()?.parse::<i64>().ok()?;
    let month = parts.next()?.parse::<u32>().ok()?;
    let day = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

// The inverse of civil_from_days, needed to read a struct tm back into an instant.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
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

    const BASE: u64 = 1_700_000_000; // 2023-11-14

    #[test]
    fn day_stamp_matches_known_dates() {
        assert_eq!(day_stamp(0), "1970-01-01");
        assert_eq!(day_stamp(86_399), "1970-01-01");
        assert_eq!(day_stamp(86_400), "1970-01-02");
        assert_eq!(day_stamp(951_782_400), "2000-02-29");
        assert_eq!(day_stamp(951_868_800), "2000-03-01");
        assert_eq!(day_stamp(1_700_000_000), "2023-11-14");
    }

    #[test]
    fn time_stamp_is_readable_and_shifts_with_the_offset() {
        assert_eq!(time_stamp_at(0, 0), "1970-01-01 00:00:00");
        assert_eq!(time_stamp_at(86_399, 0), "1970-01-01 23:59:59");
        assert_eq!(time_stamp_at(BASE, 0), "2023-11-14 22:13:20");
        assert_eq!(time_stamp_at(BASE, 8 * 3600), "2023-11-15 06:13:20");
        // A negative offset has to cross back over midnight, not underflow.
        assert_eq!(time_stamp_at(86_400, -3600), "1970-01-01 23:00:00");
    }

    // The two civil conversions are inverses, which is what lets the offset be
    // derived from a struct tm instead of a platform-specific field.
    #[test]
    fn days_round_trip_through_civil_time() {
        for days in [-1_000_000i64, -719_468, 0, 1, 11_016, 20_801, 2_932_896] {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days, "{}-{}-{}", year, month, day);
        }
    }

    // The C library is trusted for the zone, not for the layout: a wrong struct
    // would put the local time somewhere no real zone is.
    #[test]
    fn the_local_time_is_a_real_zone_offset() {
        let now = crate::state::now();
        let offset = local_offset(now);
        assert!(offset % 900 == 0, "no zone is off by a fraction of a quarter hour: {}", offset);
        assert!((-12 * 3600..=14 * 3600).contains(&offset), "offset {} is not a real zone", offset);
        let rendered = time_stamp(now);
        assert_eq!(rendered.len(), 19, "{}", rendered);
        assert_eq!(rendered.as_bytes()[10], b' ');
    }

    #[test]
    fn stamps_round_trip() {
        assert_eq!(parse_day_stamp("2023-11-14"), Some((2023, 11, 14)));
        assert_eq!(parse_day_stamp("not-a-date"), None);
        assert_eq!(parse_day_stamp("2023-13-01"), None);
        assert_eq!(parse_day_stamp("2023-01"), None);
    }

    #[test]
    fn appends_one_line_per_record() {
        let dir = temp_dir("append");
        let log = EventLog::new(&dir);
        log.append(&Value::Map(vec![("event".into(), Value::Str("one".into()))])).expect("first");
        log.append(&Value::Map(vec![("event".into(), Value::Str("two".into()))])).expect("second");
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
        log.append(&Value::Map(vec![])).expect("append");
        assert!(dir.exists());
    }

    #[test]
    fn a_partial_last_line_does_not_break_earlier_ones() {
        let dir = temp_dir("partial");
        let log = EventLog::new(&dir);
        log.append(&Value::Map(vec![("n".into(), Value::Num(1.0))])).expect("first");
        let path = log.path_for(crate::state::now());
        log.close();
        let mut file = OpenOptions::new().append(true).open(&path).expect("open");
        file.write_all(b"{\"n\":2").expect("partial"); // a crash mid-write
        let text = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(json::parse(lines[0]).is_ok());
        assert!(json::parse(lines[1]).is_err());
    }

    #[test]
    fn pruning_removes_old_days_and_keeps_recent_ones() {
        let dir = temp_dir("prune");
        let log = EventLog::new(&dir);
        log.ensure().expect("ensure");
        let day = 86_400u64;
        for offset in 0..10u64 {
            let stamp = day_stamp(BASE - offset * day);
            std::fs::write(dir.join(format!("{}.jsonl", stamp)), "{}\n").expect("write");
        }
        // Keep three days, measured from today.
        let removed = log.prune(3, BASE).expect("prune");
        assert_eq!(removed, 7, "ten files, three kept");

        let mut remaining: Vec<String> = std::fs::read_dir(&dir)
            .expect("read")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        remaining.sort();
        assert_eq!(remaining.len(), 3);
        assert!(remaining.contains(&format!("{}.jsonl", day_stamp(BASE))));
        assert!(remaining.contains(&format!("{}.jsonl", day_stamp(BASE - 2 * day))));
        assert!(!remaining.contains(&format!("{}.jsonl", day_stamp(BASE - 3 * day))));
    }

    #[test]
    fn pruning_leaves_files_it_did_not_create() {
        let dir = temp_dir("foreign");
        let log = EventLog::new(&dir);
        log.ensure().expect("ensure");
        std::fs::write(dir.join("notes.txt"), "keep me").expect("write");
        std::fs::write(dir.join("2023-01-01.jsonl"), "{}\n").expect("write");
        log.prune(1, BASE).expect("prune");
        assert!(dir.join("notes.txt").exists());
        assert!(!dir.join("2023-01-01.jsonl").exists());
    }

    #[test]
    fn keeping_zero_days_disables_pruning() {
        let dir = temp_dir("keepzero");
        let log = EventLog::new(&dir);
        log.ensure().expect("ensure");
        std::fs::write(dir.join("2023-01-01.jsonl"), "{}\n").expect("write");
        assert_eq!(log.prune(0, BASE).expect("prune"), 0);
        assert!(dir.join("2023-01-01.jsonl").exists());
    }

    #[test]
    fn pruning_a_missing_directory_is_not_an_error() {
        let dir = temp_dir("absent").join("nowhere");
        let log = EventLog::new(&dir);
        assert_eq!(log.prune(7, BASE).expect("prune"), 0);
    }

    #[test]
    fn the_writer_follows_the_date() {
        // Simulate a day change by pointing the log at a file from a fixed date,
        // then appending: the new record must go to today's file, not that one.
        let dir = temp_dir("follow");
        let log = EventLog::new(&dir);
        log.ensure().expect("ensure");
        let yesterday = log.path_for(BASE);
        std::fs::write(&yesterday, "{\"old\":1}\n").expect("write");
        {
            let mut open = log.inner.lock().expect("lock");
            open.day = day_stamp(BASE);
            open.writer = Some(BufWriter::new(
                OpenOptions::new().append(true).open(&yesterday).expect("open"),
            ));
        }
        log.append(&Value::Map(vec![("n".into(), Value::Num(2.0))])).expect("append");
        let today_text = std::fs::read_to_string(log.path_for(crate::state::now())).expect("read");
        assert!(today_text.contains("\"n\":2"), "{}", today_text);
    }
}
