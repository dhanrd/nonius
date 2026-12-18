//! At five probes per second, saving every probe would add 432,000 rows
//! per day for each peer. Instead we write one row when an incident ends.
//! This keeps disk writes rare on a quiet path. The trade-off is that a
//! crash can lose an incident that's still in progress.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;

const MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;
// The age limit alone won't keep the table small on a very noisy path.
const MAX_ROWS: i64 = 10_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Incident {
    /// The time the monitor closed the incident, in Unix seconds.
    pub at: i64,
    pub peer: String,
    pub kind: String,
    /// Peak increase on one leg for a spike, or on the whole path for a trend.
    pub delta_ms: f64,
    pub duration_ms: u64,
}

pub struct History {
    conn: Connection,
    max_age_secs: i64,
}

impl History {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open history db at {}", path.display()))?;

        // A user can read the history from another terminal while the
        // monitor is writing an incident. WAL lets those operations overlap.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS incidents (
                id           INTEGER PRIMARY KEY,
                at           INTEGER NOT NULL,
                peer         TEXT    NOT NULL,
                kind         TEXT    NOT NULL,
                delta_ms     REAL    NOT NULL,
                duration_ms  INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_incidents_at ON incidents (at);",
        )?;

        Ok(Self {
            conn,
            max_age_secs: MAX_AGE_SECS,
        })
    }

    pub fn set_retention(&mut self, days: u32) -> Result<()> {
        self.max_age_secs = i64::from(days) * 86400;
        self.conn.execute(
            "DELETE FROM incidents WHERE at < ?1",
            [crate::epoch_secs() - self.max_age_secs],
        )?;
        Ok(())
    }

    pub fn line(&self, event: &Incident) -> Result<String> {
        let date: String =
            self.conn
                .query_row("SELECT datetime(?1,'unixepoch')", [event.at], |r| r.get(0))?;
        let peak = if event.delta_ms > 0. {
            format!("+{:.2}ms", event.delta_ms)
        } else {
            "--".into()
        };
        Ok(format!(
            "{date}  {:<14} {:>6}ms {:>10}   {}",
            event.kind, event.duration_ms, peak, event.peer
        ))
    }

    /// Insert and prune in one transaction so readers never see a partial update.
    pub fn record(&self, event: &Incident) -> Result<()> {
        let conn = self.conn.unchecked_transaction()?;
        conn.execute(
            "INSERT INTO incidents (at, peer, kind, delta_ms, duration_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                event.at,
                event.peer,
                event.kind,
                event.delta_ms,
                event.duration_ms
            ],
        )?;

        let now = crate::epoch_secs();
        conn.execute(
            "DELETE FROM incidents WHERE at < ?1",
            [now.saturating_sub(self.max_age_secs)],
        )?;

        // Several incidents can end in the same second. Use insertion order
        // for the row limit so a tie doesn't remove extra incidents.
        conn.execute(
            "DELETE FROM incidents
             WHERE id <= (SELECT id FROM incidents ORDER BY id DESC LIMIT 1 OFFSET ?1)",
            [MAX_ROWS],
        )?;

        conn.commit()?;
        Ok(())
    }

    /// Return the most recent incidents first, including those closed at `since`.
    pub fn list(&self, since: i64, limit: usize) -> Result<Vec<Incident>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut stmt = self.conn.prepare(
            "SELECT at, peer, kind, delta_ms, duration_ms
             FROM incidents
             WHERE at >= ?1
             ORDER BY at DESC, id DESC
             LIMIT ?2",
        )?;

        let rows = stmt.query_map(
            rusqlite::params![since, limit.min(MAX_ROWS as usize) as i64],
            |row| {
                Ok(Incident {
                    at: row.get(0)?,
                    peer: row.get(1)?,
                    kind: row.get(2)?,
                    delta_ms: row.get(3)?,
                    duration_ms: row.get::<_, i64>(4)?.max(0) as u64,
                })
            },
        )?;

        rows.collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read incident history")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(name: &str) -> std::path::PathBuf {
        // Remove any leftover file from a previous test run so tests start clean.
        let path =
            std::env::temp_dir().join(format!("nonius-history-{}-{}.db", std::process::id(), name));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn incident(at: i64, peer: &str) -> Incident {
        Incident {
            at,
            peer: peer.to_string(),
            kind: "latency_spike".to_string(),
            delta_ms: 42.5,
            duration_ms: 150,
        }
    }

    fn now_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[test]
    fn roundtrip_preserves_fields() {
        let path = temp_db("roundtrip");
        let h = History::open(&path).unwrap();
        let ev = incident(now_secs(), "alpha");
        h.record(&ev).unwrap();

        let got = h.list(0, 10).unwrap();
        assert_eq!(got, vec![ev]);
    }

    #[test]
    fn list_orders_newest_first() {
        let path = temp_db("order");
        let now = now_secs();
        let h = History::open(&path).unwrap();
        h.record(&incident(now - 200, "a")).unwrap();
        h.record(&incident(now, "c")).unwrap();
        h.record(&incident(now - 100, "b")).unwrap();

        let peers: Vec<String> = h.list(0, 10).unwrap().into_iter().map(|e| e.peer).collect();
        assert_eq!(peers, vec!["c", "b", "a"]);
    }

    #[test]
    fn list_filters_by_since_and_limit() {
        let path = temp_db("filter");
        let now = now_secs();
        let h = History::open(&path).unwrap();
        for off in [400, 300, 200, 100] {
            h.record(&incident(now - off, &off.to_string())).unwrap();
        }

        let got = h.list(now - 300, 10).unwrap();
        assert_eq!(
            got.iter().map(|e| e.at).collect::<Vec<_>>(),
            vec![now - 100, now - 200, now - 300]
        );

        let got = h.list(0, 2).unwrap();
        assert_eq!(
            got.iter().map(|e| e.at).collect::<Vec<_>>(),
            vec![now - 100, now - 200]
        );

        assert!(h.list(now + 1, 10).unwrap().is_empty());
        assert!(h.list(0, 0).unwrap().is_empty());
    }

    #[test]
    fn retention_drops_rows_older_than_max_age() {
        let path = temp_db("age");
        let h = History::open(&path).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // Just inside the window: kept.
        h.record(&incident(now - MAX_AGE_SECS + 1, "fresh"))
            .unwrap();
        // Just outside the window: evicted by the same write.
        h.record(&incident(now - MAX_AGE_SECS - 1, "stale"))
            .unwrap();

        let peers: Vec<String> = h.list(0, 10).unwrap().into_iter().map(|e| e.peer).collect();
        assert_eq!(peers, vec!["fresh"]);
    }

    #[test]
    fn retention_keeps_at_most_max_rows() {
        let path = temp_db("maxrows");
        let now = now_secs();
        let h = History::open(&path).unwrap();
        // MAX_ROWS + 5 distinct timestamps, oldest first, all inside the
        // age window; the row-count rule must evict the earliest five.
        for off in 0..MAX_ROWS + 5 {
            h.record(&incident(now - (MAX_ROWS + 4) + off, "p"))
                .unwrap();
        }

        let total: i64 = h
            .conn
            .query_row("SELECT COUNT(*) FROM incidents", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, MAX_ROWS);
        let got = h.list(0, usize::MAX).unwrap();
        assert_eq!(got.len() as i64, MAX_ROWS);
        assert_eq!(got.first().unwrap().at, now);
        assert_eq!(got.last().unwrap().at, now - (MAX_ROWS - 1));
    }

    #[test]
    fn reopen_reuses_existing_db() {
        let path = temp_db("reopen");
        let ev = incident(now_secs(), "alpha");
        {
            let h = History::open(&path).unwrap();
            h.record(&ev).unwrap();
        }
        let h = History::open(&path).unwrap();
        assert_eq!(h.list(0, 10).unwrap(), vec![ev]);
    }
}
