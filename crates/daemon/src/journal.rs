//! Local write-ahead journal. Every job step is written here (and flushed to
//! disk) before it is sent, so a crash or power loss loses nothing: unsent
//! steps are replayed to the coordinator when the daemon starts again.

use anyhow::Result;
use idlehands_proto::{EventKind, JobEvent, now_ms};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub struct Journal {
    conn: Connection,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LocalLease {
    pub job_id: String,
    pub epoch: u64,
    pub last_note: Option<String>,
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS events(
               job_id TEXT NOT NULL, epoch INTEGER NOT NULL, seq INTEGER NOT NULL, at_ms INTEGER NOT NULL,
               kind_json TEXT NOT NULL, sent INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(job_id, epoch, seq));
             CREATE TABLE IF NOT EXISTS leases(
               job_id TEXT PRIMARY KEY, epoch INTEGER NOT NULL, last_note TEXT, active INTEGER NOT NULL DEFAULT 1);",
        )?;
        Ok(Self { conn })
    }

    /// Append one step; returns its sequence number within (job, epoch).
    pub fn append(&self, job_id: &str, epoch: u64, kind: &EventKind) -> Result<u64> {
        let seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM events WHERE job_id=?1 AND epoch=?2",
            params![job_id, epoch as i64],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO events(job_id, epoch, seq, at_ms, kind_json) VALUES (?1,?2,?3,?4,?5)",
            params![job_id, epoch as i64, seq, now_ms() as i64, serde_json::to_string(kind)?],
        )?;
        if let EventKind::Progress { text } | EventKind::Checkpoint { note: text, .. } = kind {
            self.conn.execute("UPDATE leases SET last_note=?3 WHERE job_id=?1 AND epoch=?2", params![job_id, epoch as i64, text])?;
        }
        Ok(seq as u64)
    }

    /// Unsent steps, oldest first, grouped by (job, epoch).
    pub fn unsent(&self, limit: usize) -> Result<Vec<(String, u64, Vec<JobEvent>)>> {
        let mut st = self.conn.prepare(
            "SELECT job_id, epoch, seq, at_ms, kind_json FROM events WHERE sent=0 ORDER BY job_id, epoch, seq LIMIT ?1",
        )?;
        let rows = st.query_map(params![limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?))
        })?;
        let mut out: Vec<(String, u64, Vec<JobEvent>)> = Vec::new();
        for row in rows {
            let (job, epoch, seq, at, kind) = row?;
            let ev = JobEvent { job_id: job.clone(), epoch: epoch as u64, seq: seq as u64, at_ms: at as u64, kind: serde_json::from_str(&kind)? };
            match out.last_mut() {
                Some((j, e, v)) if *j == job && *e == epoch as u64 => v.push(ev),
                _ => out.push((job, epoch as u64, vec![ev])),
            }
        }
        Ok(out)
    }

    pub fn has_unsent(&self, job_id: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM events WHERE job_id=?1 AND sent=0)", params![job_id], |r| r.get(0))?)
    }

    pub fn mark_sent(&self, job_id: &str, epoch: u64, upto_seq: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE events SET sent=1 WHERE job_id=?1 AND epoch=?2 AND seq<=?3",
            params![job_id, epoch as i64, upto_seq as i64],
        )?;
        Ok(())
    }

    pub fn lease_start(&self, job_id: &str, epoch: u64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO leases(job_id, epoch, last_note, active) VALUES (?1, ?2, NULL, 1)",
            params![job_id, epoch as i64],
        )?;
        Ok(())
    }

    pub fn lease_end(&self, job_id: &str) -> Result<()> {
        self.conn.execute("UPDATE leases SET active=0 WHERE job_id=?1", params![job_id])?;
        Ok(())
    }

    /// Leases that were active when the daemon last stopped (crash / power loss).
    pub fn orphaned_leases(&self) -> Result<Vec<LocalLease>> {
        let mut st = self.conn.prepare("SELECT job_id, epoch, last_note FROM leases WHERE active=1")?;
        let rows = st.query_map([], |r| {
            Ok(LocalLease { job_id: r.get(0)?, epoch: r.get::<_, i64>(1)? as u64, last_note: r.get(2)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn last_note(&self, job_id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT last_note FROM leases WHERE job_id=?1", params![job_id], |r| r.get(0)).optional()?.flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(t: &str) -> EventKind {
        EventKind::Progress { text: t.into() }
    }

    #[test]
    fn sequences_are_per_job_and_epoch() {
        let j = Journal::open_in_memory().unwrap();
        assert_eq!(j.append("a", 1, &progress("x")).unwrap(), 1);
        assert_eq!(j.append("a", 1, &progress("y")).unwrap(), 2);
        assert_eq!(j.append("a", 2, &progress("z")).unwrap(), 1);
        assert_eq!(j.append("b", 1, &progress("z")).unwrap(), 1);
    }

    #[test]
    fn unsent_grouped_and_marked() {
        let j = Journal::open_in_memory().unwrap();
        j.append("a", 1, &progress("1")).unwrap();
        j.append("a", 1, &progress("2")).unwrap();
        j.append("b", 3, &progress("3")).unwrap();
        let u = j.unsent(100).unwrap();
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].2.len(), 2);
        assert!(j.has_unsent("a").unwrap());
        j.mark_sent("a", 1, 2).unwrap();
        assert!(!j.has_unsent("a").unwrap());
        let u = j.unsent(100).unwrap();
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].0, "b");
    }

    #[test]
    fn survives_reopen_like_a_power_loss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.db");
        {
            let j = Journal::open(&path).unwrap();
            j.lease_start("job-1", 4).unwrap();
            j.append("job-1", 4, &progress("tests 40/100")).unwrap();
            // process "dies" here without marking anything sent
        }
        let j = Journal::open(&path).unwrap();
        let u = j.unsent(10).unwrap();
        assert_eq!(u[0].2[0].kind, progress("tests 40/100"));
        let orphans = j.orphaned_leases().unwrap();
        assert_eq!(orphans, vec![LocalLease { job_id: "job-1".into(), epoch: 4, last_note: Some("tests 40/100".into()) }]);
        j.lease_end("job-1").unwrap();
        assert!(j.orphaned_leases().unwrap().is_empty());
    }
}
