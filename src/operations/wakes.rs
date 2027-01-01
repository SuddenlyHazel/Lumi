//! Track the lifetime of each registered boot, including boots shorter than
//! one dashboard interval. A missing end after a crash stays unknown.
use super::*;
use journal::Record;
use std::time::Instant;
use uuid::Uuid;

pub(crate) struct Boot {
    pub id: Uuid,
    pub reason: &'static str,
    pub started: Instant,
}

impl Boot {
    pub(crate) fn new(vm: MachineId, reason: &'static str) -> Self {
        let id = Uuid::new_v4();
        if let Some(tx) = EVENTS.get() {
            let _ = tx.try_send(Record::Wake {
                id,
                vm,
                reason,
                at: now(),
            });
        }
        Self {
            id,
            reason,
            started: Instant::now(),
        }
    }
}

impl Drop for Boot {
    fn drop(&mut self) {
        if let Some(tx) = EVENTS.get() {
            let _ = tx.try_send(Record::End {
                id: self.id,
                elapsed: self.started.elapsed(),
            });
        }
    }
}

pub(super) fn summary(site: &Workspace, id: MachineId, since: i64) -> Result<Value> {
    let db = site.connect()?;
    let mut query = db.prepare(
        "SELECT reason, count(*), count(duration_ms), coalesce(sum(duration_ms),0), max(started)
        FROM ops_wakes WHERE vm=?1 AND started>=?2
        GROUP BY reason ORDER BY count(*) DESC,max(started) DESC,reason",
    )?;
    let mut rows = query.query(params![id, since])?;
    let (mut total, mut finished, mut elapsed) = (0_i64, 0_i64, 0_i64);
    let mut reasons = Vec::new();
    while let Some(row) = rows.next()? {
        let count = row.get::<_, i64>(1)?;
        total += count;
        finished += row.get::<_, i64>(2)?;
        elapsed += row.get::<_, i64>(3)?;
        reasons.push(
            json!({"reason":row.get::<_,String>(0)?,"count":count,"latest":row.get::<_,i64>(4)?}),
        );
    }
    Ok(
        json!({"count":total,"completed":finished,"averageMs":elapsed.checked_div(finished),"reasons":reasons}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frequency_counts_open_boots_but_averages_only_finished_ones() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let site = Workspace::open(dir.path())?;
        let db = site.connect()?;
        let vm = MachineId::ephemeral();
        let other = MachineId::ephemeral();
        for (target, at, reason, duration) in [
            (vm, 1, "expired", Some(300)),
            (other, 10, "other", Some(150)),
            (vm, 10, "app visit", Some(500)),
            (vm, 11, "app visit", Some(3500)),
            (vm, 12, "forwarded connection", None),
        ] {
            let id = Uuid::new_v4();
            Record::Wake {
                id,
                vm: target,
                at,
                reason,
            }
            .insert(&db)?;
            if let Some(ms) = duration {
                Record::End {
                    id,
                    elapsed: Duration::from_millis(ms),
                }
                .insert(&db)?;
            }
        }
        let stats = summary(&site, vm, 10)?;
        assert_eq!(stats["count"], 3);
        assert_eq!(stats["completed"], 2);
        assert_eq!(stats["averageMs"], 2000);
        assert_eq!(
            stats["reasons"][0],
            json!({"reason":"app visit","count":2,"latest":11})
        );
        assert_eq!(summary(&site, vm, 12)?["averageMs"], Value::Null);
        Ok(())
    }
}
