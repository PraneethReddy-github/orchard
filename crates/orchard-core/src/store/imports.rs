//! Scans, archives and the durable import queue.

use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use super::{Store, StoreError};
use crate::copy::{Copied, OnConflict, Outcome};
use crate::media::{Part, group};
use crate::photos::Hints;
use crate::scan::Scan;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Ready to run as soon as its device and drive are there.
    Queued,
    Running,
    /// Stopped by the person until they resume it.
    Paused,
    /// Continues by itself once what it waits for is there.
    Waiting,
    /// Every item arrived and was verified, or was skipped because the person asked for that.
    Done,
    /// Finished, but some items need attention.
    Incomplete,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    Waiting,
    Imported,
    AlreadyPresent,
    /// A different file has this name, and the person chose to skip those.
    Skipped,
    Failed,
}

/// What a waiting import needs before it continues by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum WaitFor {
    Device,
    Unlock,
    /// The archive's drive is not connected.
    Drive,
    /// Something else is mounted where the archive should be.
    RightDrive,
    Space,
    /// The drive refuses to be written.
    Writable,
}

/// Which files an import covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", content = "assets", rename_all = "snake_case")]
pub enum Selection {
    /// Everything the archive has no evidence of.
    New,
    /// Every part of the named assets, unless it already arrived.
    Assets(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: i64,
    pub source_path: String,
    pub size: u64,
    pub modified_ns: i64,
    pub target: String,
    pub attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ImportTotals {
    pub imports: u64,
    /// Files that were written, without those that were there already.
    pub files: u64,
    pub bytes: u64,
    pub failed: u64,
}

/// What became of one file of an import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ReportItem {
    pub id: i64,
    pub source: String,
    /// In the archive.
    pub path: String,
    pub size: u64,
    pub modified_ns: i64,
    pub state: ItemState,
    pub note: Option<String>,
    /// Read back from the drive. Missing if another file has that place now.
    pub sha256: Option<String>,
    pub verified: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct JobSummary {
    pub id: i64,
    pub device: String,
    pub archive: String,
    pub state: JobState,
    /// Set only while the state is `waiting`.
    pub waiting_for: Option<WaitFor>,
    pub created: i64,
    pub finished: Option<i64>,
    pub files: u64,
    pub bytes: u64,
    pub settled_files: u64,
    pub settled_bytes: u64,
    pub imported: u64,
    pub already_present: u64,
    pub skipped: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Failed {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ArchiveRecord {
    pub id: String,
    pub path: String,
}

/// What is known about a device's media, from its last scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Library {
    pub scanned: i64,
    /// Entries that could not be read. The counts below are a lower bound while any remain.
    pub unread: u64,
    pub assets: u64,
    pub files: u64,
    pub bytes: u64,
    pub new_assets: u64,
    pub new_files: u64,
    pub new_bytes: u64,
    /// Unix milliseconds of the oldest and newest file.
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
    /// Absent while the device's own Photos library could not be read.
    pub hints: Option<Hints>,
}

/// A file counts as archived only if this exact version was verified there.
const IS_NEW: &str = "NOT EXISTS (
    SELECT 1 FROM archived_file a
    WHERE a.archive = :archive AND a.device = f.device AND a.source_path = f.path
      AND a.size = f.size AND a.modified_ns = f.modified_ns)";

impl Store {
    pub fn catalog_revision(&self) -> u64 {
        self.revision.get()
    }

    pub(super) fn changed(&self) {
        self.revision.set(self.revision.get() + 1);
    }

    /// Adding an archive again makes it the latest one, which new imports go to.
    pub fn add_archive(&self, id: &str, path: &str, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO archive (id, path, added) VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET path = excluded.path, added = excluded.added",
            params![id, path, now],
        )?;
        Ok(())
    }

    pub fn archives(&self) -> Result<Vec<ArchiveRecord>, StoreError> {
        let mut query = self
            .db
            .prepare("SELECT id, path FROM archive ORDER BY added DESC, id")?;
        let rows = query.query_map([], |r| {
            Ok(ArchiveRecord {
                id: r.get(0)?,
                path: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn save_scan(&mut self, device: &str, scan: &Scan, now: i64) -> Result<(), StoreError> {
        let assets = group(scan.files.iter().map(|f| f.path.as_str()));
        let parts: std::collections::HashMap<&str, (&str, Part)> = assets
            .iter()
            .flat_map(|(asset, parts)| {
                parts
                    .iter()
                    .map(move |(part, path)| (*path, (asset.as_str(), *part)))
            })
            .collect();
        let unread = serde_json::to_string(
            &scan
                .unread
                .iter()
                .map(|u| (&u.path, &u.reason))
                .collect::<Vec<_>>(),
        )?;

        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO scan (device, finished, files, unread) VALUES (?1, ?2, ?3, ?4)",
            params![device, now, scan.files.len() as i64, unread],
        )?;
        let id = tx.last_insert_rowid();
        {
            let mut insert = tx.prepare(
                "INSERT INTO source_file (device, path, size, modified_ns, asset, part, scan)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (device, path) DO UPDATE SET
                   size = excluded.size, modified_ns = excluded.modified_ns,
                   asset = excluded.asset, part = excluded.part, scan = excluded.scan",
            )?;
            for file in &scan.files {
                let (asset, part) = parts[file.path.as_str()];
                insert.execute(params![
                    device,
                    file.path,
                    file.size as i64,
                    file.modified_ns,
                    asset,
                    text(&part)?,
                    id
                ])?;
            }
        }
        // Only a complete scan proves that a file is gone from the device.
        if scan.is_complete() {
            tx.execute(
                "DELETE FROM source_file WHERE device = ?1 AND scan != ?2",
                params![device, id],
            )?;
        }
        tx.execute(
            "DELETE FROM scan WHERE device = ?1 AND id != ?2",
            params![device, id],
        )?;
        tx.commit()?;
        self.changed();
        Ok(())
    }

    /// Returns `None` until the device was scanned once.
    pub fn library(
        &self,
        device: &str,
        archive: Option<&str>,
    ) -> Result<Option<Library>, StoreError> {
        let scan: Option<(i64, String, Option<String>)> = self
            .db
            .query_row(
                "SELECT finished, unread, hints FROM scan WHERE device = ?1",
                [device],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((scanned, unread, hints)) = scan else {
            return Ok(None);
        };
        let unread = serde_json::from_str::<Vec<(String, String)>>(&unread)?.len() as u64;
        let hints = hints.map(|h| serde_json::from_str(&h)).transpose()?;
        let sql = format!(
            "SELECT count(*), coalesce(sum(size), 0), count(DISTINCT asset),
                    count(*) FILTER (WHERE new), coalesce(sum(size) FILTER (WHERE new), 0),
                    count(DISTINCT asset) FILTER (WHERE new),
                    min(nullif(modified_ns, 0)) / 1000000,
                    max(nullif(modified_ns, 0)) / 1000000
             FROM (SELECT f.*, {IS_NEW} AS new FROM source_file f WHERE f.device = :device)"
        );
        Ok(Some(self.db.query_row(
            &sql,
            rusqlite::named_params! { ":device": device, ":archive": archive },
            |r| {
                Ok(Library {
                    scanned,
                    unread,
                    files: unsigned(r, 0)?,
                    bytes: unsigned(r, 1)?,
                    assets: unsigned(r, 2)?,
                    new_files: unsigned(r, 3)?,
                    new_bytes: unsigned(r, 4)?,
                    new_assets: unsigned(r, 5)?,
                    oldest: r.get(6)?,
                    newest: r.get(7)?,
                    hints,
                })
            },
        )?))
    }

    pub fn files(&self, device: &str) -> Result<Vec<(String, u64)>, StoreError> {
        let mut query = self
            .db
            .prepare("SELECT path, size FROM source_file WHERE device = ?1")?;
        let rows = query.query_map([device], |r| Ok((r.get(0)?, unsigned(r, 1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The key of the item that a file on a device belongs to.
    pub fn asset_at(&self, device: &str, path: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT asset FROM source_file WHERE device = ?1 AND path = ?2",
                [device, path],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn save_hints(&self, device: &str, hints: &Hints) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE scan SET hints = ?2 WHERE device = ?1",
            params![device, serde_json::to_string(hints)?],
        )?;
        Ok(())
    }

    /// Queues an import. Returns `None` if there is nothing to copy.
    pub fn create_job(
        &mut self,
        device: &str,
        archive: &str,
        folder: &str,
        selection: &Selection,
        on_conflict: OnConflict,
        now: i64,
    ) -> Result<Option<i64>, StoreError> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO job (device, archive, on_conflict, state, created)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                device,
                archive,
                text(&on_conflict)?,
                text(&JobState::Queued)?,
                now
            ],
        )?;
        let job = tx.last_insert_rowid();
        let assets = match selection {
            Selection::New => None,
            Selection::Assets(assets) => Some(serde_json::to_string(assets)?),
        };
        // Files another unfinished import already covers are left to that import.
        let count = tx.execute(
            &format!(
                "INSERT INTO job_item (job, source_path, size, modified_ns, target, state)
                 SELECT :job, f.path, f.size, f.modified_ns, :folder || '/' || f.path, :waiting
                 FROM source_file f
                 WHERE f.device = :device AND {IS_NEW}
                   AND (:assets IS NULL OR f.asset IN (SELECT value FROM json_each(:assets)))
                   AND NOT EXISTS (
                     SELECT 1 FROM job_item i JOIN job j ON j.id = i.job
                     WHERE j.device = f.device AND j.archive = :archive AND i.source_path = f.path
                       AND i.size = f.size AND i.modified_ns = f.modified_ns
                       AND i.state = :waiting
                       AND j.state IN ('queued', 'running', 'paused', 'waiting'))
                 ORDER BY f.modified_ns DESC, f.path"
            ),
            rusqlite::named_params! {
                ":job": job,
                ":folder": folder,
                ":waiting": text(&ItemState::Waiting)?,
                ":device": device,
                ":archive": archive,
                ":assets": assets,
            },
        )?;
        if count == 0 {
            return Ok(None);
        }
        tx.commit()?;
        Ok(Some(job))
    }

    /// The most recent imports, and every unfinished one however old it is.
    pub fn jobs(&self) -> Result<Vec<JobSummary>, StoreError> {
        self.select_jobs(
            "WHERE state IN ('queued', 'running', 'paused', 'waiting')
                OR id IN (SELECT id FROM job ORDER BY id DESC LIMIT 50)
             ORDER BY id DESC",
            [],
        )
    }

    fn select_jobs(
        &self,
        rest: &str,
        values: impl rusqlite::Params,
    ) -> Result<Vec<JobSummary>, StoreError> {
        let mut query = self.db.prepare(&format!(
            "SELECT id, device, archive, state, waiting_for, created, finished,
                    files, bytes, settled_files, settled_bytes,
                    imported, already_present, skipped, failed
             FROM job {rest}"
        ))?;
        let mut rows = query.query(values)?;
        let mut jobs = Vec::new();
        while let Some(r) = rows.next()? {
            jobs.push(JobSummary {
                id: r.get(0)?,
                device: r.get(1)?,
                archive: r.get(2)?,
                state: parse(&r.get::<_, String>(3)?)?,
                waiting_for: r
                    .get::<_, Option<String>>(4)?
                    .map(|t| parse(&t))
                    .transpose()?,
                created: r.get(5)?,
                finished: r.get(6)?,
                files: unsigned(r, 7)?,
                bytes: unsigned(r, 8)?,
                settled_files: unsigned(r, 9)?,
                settled_bytes: unsigned(r, 10)?,
                imported: unsigned(r, 11)?,
                already_present: unsigned(r, 12)?,
                skipped: unsigned(r, 13)?,
                failed: unsigned(r, 14)?,
            });
        }
        Ok(jobs)
    }

    pub fn on_conflict(&self, job: i64) -> Result<OnConflict, StoreError> {
        let raw: String =
            self.db
                .query_row("SELECT on_conflict FROM job WHERE id = ?1", [job], |r| {
                    r.get(0)
                })?;
        parse(&raw)
    }

    pub fn set_job_state(&self, job: i64, state: JobState, now: i64) -> Result<(), StoreError> {
        let ended = matches!(
            state,
            JobState::Done | JobState::Incomplete | JobState::Cancelled
        );
        self.db.execute(
            "UPDATE job SET state = ?2, waiting_for = NULL, finished = ?3 WHERE id = ?1",
            params![job, text(&state)?, ended.then_some(now)],
        )?;
        Ok(())
    }

    /// Only a job that would otherwise be running can start to wait.
    pub fn wait(&self, job: i64, waiting_for: WaitFor) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE job SET state = 'waiting', waiting_for = ?2
             WHERE id = ?1 AND state IN ('queued', 'running', 'waiting')
               AND (state <> 'waiting' OR waiting_for IS NOT ?2)",
            params![job, text(&waiting_for)?],
        )?;
        Ok(())
    }

    pub fn job(&self, id: i64) -> Result<Option<JobSummary>, StoreError> {
        Ok(self.select_jobs("WHERE id = ?1", [id])?.pop())
    }

    /// Imports that could go on. Those that already wait for something come last, so
    /// that they never hold up the others.
    pub fn due_jobs(&self, device: &str) -> Result<Vec<JobSummary>, StoreError> {
        self.select_jobs(
            "WHERE device = ?1 AND state IN ('queued', 'waiting') ORDER BY state = 'waiting', priority DESC, id",
            [device],
        )
    }

    /// The folder a device already uses in an archive, so renaming it does not split it.
    pub fn device_folder(&self, device: &str, archive: &str) -> Result<Option<String>, StoreError> {
        let target: Option<String> = self
            .db
            .query_row(
                "SELECT i.target FROM job_item i JOIN job j ON j.id = i.job
                 WHERE j.device = ?1 AND j.archive = ?2 ORDER BY i.id LIMIT 1",
                [device, archive],
                |r| r.get(0),
            )
            .optional()?;
        Ok(target.and_then(|t| t.split_once('/').map(|(folder, _)| folder.to_owned())))
    }

    /// A job that is marked running although nothing runs it was cut off, so it is due
    /// again. Without a device this covers all of them.
    pub fn requeue_interrupted(&self, device: Option<&str>) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE job SET state = 'queued'
             WHERE state = 'running' AND device = coalesce(?1, device)",
            [device],
        )?;
        Ok(())
    }

    pub fn next_item(&self, job: i64) -> Result<Option<Item>, StoreError> {
        self.next_item_except(job, &[])
    }

    /// Passes over items that were copied but are not finished yet.
    pub fn next_item_except(&self, job: i64, done: &[i64]) -> Result<Option<Item>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT id, source_path, size, modified_ns, target, attempts FROM job_item
                 WHERE job = ?1 AND state = 'waiting'
                   AND id NOT IN (SELECT value FROM json_each(?2))
                 ORDER BY attempts, id LIMIT 1",
                params![job, serde_json::to_string(done)?],
                |r| {
                    Ok(Item {
                        id: r.get(0)?,
                        source_path: r.get(1)?,
                        size: unsigned(r, 2)?,
                        modified_ns: r.get(3)?,
                        target: r.get(4)?,
                        attempts: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// Records the result and its evidence together, so neither exists without the other.
    pub fn finish_item(
        &mut self,
        device: &str,
        archive: &str,
        item: &Item,
        copied: &Copied,
        now: i64,
    ) -> Result<(), StoreError> {
        self.finish_items(device, archive, [(item, copied)], now)
    }

    /// The same for many, which costs one flush of the disk instead of one for each.
    pub fn finish_items<'a>(
        &mut self,
        device: &str,
        archive: &str,
        items: impl IntoIterator<Item = (&'a Item, &'a Copied)>,
        now: i64,
    ) -> Result<(), StoreError> {
        let tx = self.db.transaction()?;
        for (item, copied) in items {
            let state = match copied.outcome {
                Outcome::Imported => ItemState::Imported,
                Outcome::AlreadyPresent => ItemState::AlreadyPresent,
                Outcome::Skipped => ItemState::Skipped,
            };
            tx.execute(
                "UPDATE job_item SET state = ?2, target = ?3, note = NULL WHERE id = ?1",
                params![item.id, text(&state)?, copied.path],
            )?;
            if state != ItemState::Skipped {
                // Whatever was known to be there before is not there any more.
                tx.execute(
                    "DELETE FROM archived_file WHERE archive = ?1 AND path = ?2 AND sha256 != ?3",
                    params![archive, copied.path, copied.sha256],
                )?;
                tx.execute(
                    "INSERT INTO archived_file
                   (archive, device, source_path, size, modified_ns, path, sha256, verified)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (archive, device, source_path, size, modified_ns) DO UPDATE SET
                   path = excluded.path, sha256 = excluded.sha256, verified = excluded.verified",
                    params![
                        archive,
                        device,
                        item.source_path,
                        item.size as i64,
                        item.modified_ns,
                        copied.path,
                        copied.sha256,
                        now
                    ],
                )?;
            }
        }
        tx.commit()?;
        self.changed();
        Ok(())
    }

    /// Keeps the item in the queue for another attempt, or settles it as failed.
    pub fn fail_item(&self, item: i64, reason: &str, again: bool) -> Result<(), StoreError> {
        let state = if again {
            ItemState::Waiting
        } else {
            ItemState::Failed
        };
        self.db.execute(
            "UPDATE job_item SET state = ?2, note = ?3, attempts = attempts + 1 WHERE id = ?1",
            params![item, text(&state)?, reason],
        )?;
        Ok(())
    }

    /// The next import of this device, after the one that runs.
    pub fn put_first(&self, job: i64) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE job SET priority = (
               SELECT max(o.priority) + 1 FROM job o WHERE o.device = job.device
             ) WHERE id = ?1",
            [job],
        )?;
        Ok(())
    }

    pub fn import_totals(&self) -> Result<ImportTotals, StoreError> {
        Ok(self.db.query_row(
            "SELECT (SELECT count(*) FROM job), count(*), coalesce(sum(size), 0),
                    (SELECT coalesce(sum(failed), 0) FROM job)
             FROM job_item WHERE state = 'imported'",
            [],
            |r| {
                Ok(ImportTotals {
                    imports: unsigned(r, 0)?,
                    files: unsigned(r, 1)?,
                    bytes: unsigned(r, 2)?,
                    failed: unsigned(r, 3)?,
                })
            },
        )?)
    }

    /// Every file of an import in parts of up to 1000. `after` is the last one of the part before.
    pub fn import_report(&self, job: i64, after: i64) -> Result<Vec<ReportItem>, StoreError> {
        let mut query = self.db.prepare(
            "SELECT i.id, i.source_path, i.target, i.size, i.modified_ns, i.state, i.note,
                    a.sha256, a.verified
             FROM job_item i JOIN job j ON j.id = i.job
             LEFT JOIN archived_file a
               ON i.state IN ('imported', 'already_present')
              AND a.archive = j.archive AND a.device = j.device AND a.source_path = i.source_path
              AND a.size = i.size AND a.modified_ns = i.modified_ns AND a.path = i.target
             WHERE i.job = ?1 AND i.id > ?2 ORDER BY i.id LIMIT 1000",
        )?;
        let mut rows = query.query([job, after])?;
        let mut items = Vec::new();
        while let Some(r) = rows.next()? {
            items.push(ReportItem {
                id: r.get(0)?,
                source: r.get(1)?,
                path: r.get(2)?,
                size: unsigned(r, 3)?,
                modified_ns: r.get(4)?,
                state: parse(&r.get::<_, String>(5)?)?,
                note: r.get(6)?,
                sha256: r.get(7)?,
                verified: r.get(8)?,
            });
        }
        Ok(items)
    }

    /// The first 200. The job itself has the full count.
    pub fn failures(&self, job: i64) -> Result<Vec<Failed>, StoreError> {
        let mut query = self.db.prepare(
            "SELECT source_path, coalesce(note, '') FROM job_item
             WHERE job = ?1 AND state = 'failed' ORDER BY source_path LIMIT 200",
        )?;
        let rows = query.query_map([job], |r| {
            Ok(Failed {
                path: r.get(0)?,
                reason: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Puts the failed items of a finished job back in the queue. Files that changed on
    /// the device since then stay failed here, because they count as new files.
    pub fn retry_failed(&mut self, job: i64) -> Result<bool, StoreError> {
        let tx = self.db.transaction()?;
        let count = tx.execute(
            "UPDATE job_item SET state = 'waiting', attempts = 0
             WHERE job = ?1 AND state = 'failed'
               AND (SELECT state FROM job WHERE id = ?1) = 'incomplete'
               AND EXISTS (
                 SELECT 1 FROM source_file f JOIN job j ON j.id = ?1
                 WHERE f.device = j.device AND f.path = job_item.source_path
                   AND f.size = job_item.size AND f.modified_ns = job_item.modified_ns)",
            [job],
        )?;
        if count > 0 {
            tx.execute(
                "UPDATE job SET state = 'queued', waiting_for = NULL, finished = NULL WHERE id = ?1",
                [job],
            )?;
        }
        tx.commit()?;
        Ok(count > 0)
    }
}

/// Counts and sizes are written from unsigned values, so they never go below zero.
fn unsigned(row: &Row, index: usize) -> rusqlite::Result<u64> {
    row.get::<_, i64>(index).map(i64::unsigned_abs)
}

/// Enum values are stored under their protocol names.
fn text<T: Serialize>(value: &T) -> Result<String, StoreError> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(text) => Ok(text),
        other => Ok(other.to_string()),
    }
}

fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    Ok(serde_json::from_value(serde_json::Value::String(
        text.to_owned(),
    ))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Found, Unread};

    fn scan(paths: &[&str]) -> Scan {
        Scan {
            files: paths
                .iter()
                .map(|p| Found {
                    path: (*p).into(),
                    size: 10,
                    modified_ns: 1_000_000,
                })
                .collect(),
            unread: Vec::new(),
        }
    }

    fn store() -> Store {
        let store = Store::in_memory().unwrap();
        store.add_archive("a", "/archive", 0).unwrap();
        store
    }

    fn queue(store: &mut Store, selection: &Selection) -> Option<i64> {
        store
            .create_job("d", "a", "Phone", selection, OnConflict::KeepBoth, 0)
            .unwrap()
    }

    fn arrive(store: &mut Store, job: i64) {
        while let Some(item) = store.next_item(job).unwrap() {
            let copied = Copied {
                path: item.target.clone(),
                sha256: "00".into(),
                outcome: Outcome::Imported,
            };
            store.finish_item("d", "a", &item, &copied, 0).unwrap();
        }
        store.set_job_state(job, JobState::Done, 0).unwrap();
    }

    const LIVE: [&str; 3] = [
        "DCIM/100APPLE/IMG_0001.HEIC",
        "DCIM/100APPLE/IMG_0001.MOV",
        "DCIM/100APPLE/IMG_0002.JPG",
    ];

    #[test]
    fn a_second_import_finds_nothing_new() {
        let mut store = store();
        store.save_scan("d", &scan(&LIVE), 0).unwrap();
        let library = store.library("d", Some("a")).unwrap().unwrap();
        assert_eq!(
            (library.assets, library.files, library.new_files),
            (2, 3, 3)
        );
        let job = queue(&mut store, &Selection::New).unwrap();
        arrive(&mut store, job);
        assert_eq!(queue(&mut store, &Selection::New), None);
        assert_eq!(store.library("d", Some("a")).unwrap().unwrap().new_files, 0);
        assert_eq!(store.library("d", None).unwrap().unwrap().new_files, 3);
    }

    #[test]
    fn a_changed_file_is_new_again_and_other_devices_are_unaffected() {
        let mut store = store();
        store.save_scan("d", &scan(&LIVE), 0).unwrap();
        store.save_scan("other", &scan(&LIVE), 0).unwrap();
        let job = queue(&mut store, &Selection::New).unwrap();
        arrive(&mut store, job);
        let mut changed = scan(&LIVE);
        changed.files[0].size += 1;
        store.save_scan("d", &changed, 0).unwrap();
        assert_eq!(store.library("d", Some("a")).unwrap().unwrap().new_files, 1);
        assert_eq!(
            store
                .library("other", Some("a"))
                .unwrap()
                .unwrap()
                .new_files,
            3
        );
    }

    #[test]
    fn selecting_an_asset_takes_all_its_parts_once() {
        let mut store = store();
        store.save_scan("d", &scan(&LIVE), 0).unwrap();
        let asset = Selection::Assets(vec!["DCIM/100APPLE/IMG_0001".into()]);
        queue(&mut store, &asset).unwrap();
        assert_eq!(store.jobs().unwrap()[0].files, 2);
        assert_eq!(queue(&mut store, &asset), None, "already queued");
        queue(&mut store, &Selection::New).unwrap();
        assert_eq!(store.jobs().unwrap()[0].files, 1);
    }

    #[test]
    fn an_incomplete_scan_forgets_nothing() {
        let mut store = store();
        store.save_scan("d", &scan(&LIVE), 0).unwrap();
        let mut partial = scan(&LIVE[..1]);
        partial.unread.push(Unread {
            path: "DCIM/100APPLE".into(),
            reason: "x".into(),
        });
        store.save_scan("d", &partial, 0).unwrap();
        let library = store.library("d", None).unwrap().unwrap();
        assert_eq!((library.files, library.unread), (3, 1));
        store.save_scan("d", &scan(&LIVE[..1]), 0).unwrap();
        assert_eq!(store.library("d", None).unwrap().unwrap().files, 1);
    }

    #[test]
    fn only_failed_items_are_retried() {
        let mut store = store();
        store.save_scan("d", &scan(&LIVE), 0).unwrap();
        let job = queue(&mut store, &Selection::New).unwrap();
        let item = store.next_item(job).unwrap().unwrap();
        store.fail_item(item.id, "why", false).unwrap();
        arrive(&mut store, job);
        store.set_job_state(job, JobState::Incomplete, 0).unwrap();
        assert_eq!(store.failures(job).unwrap()[0].reason, "why");
        assert!(store.retry_failed(job).unwrap());
        assert_eq!(store.next_item(job).unwrap().unwrap().id, item.id);
        assert_eq!(store.jobs().unwrap()[0].settled_files, 2);
        assert!(!store.retry_failed(job).unwrap(), "it is queued again");
        arrive(&mut store, job);
        let summary = store.job(job).unwrap().unwrap();
        assert_eq!((summary.files, summary.bytes), (3, 30));
        assert_eq!((summary.settled_files, summary.settled_bytes), (3, 30));
        assert_eq!((summary.imported, summary.failed), (3, 0));
    }

    /// Run with `--ignored --nocapture` to see how a very large library behaves.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn a_hundred_thousand_files() {
        let paths: Vec<String> = (0..100_000)
            .map(|i| format!("DCIM/{}APPLE/IMG_{:04}.HEIC", 100 + i / 1000, i % 1000))
            .collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let mut store = store();
        let mut last = std::time::Instant::now();
        let mut lap = |what: &str| {
            println!("{what}: {:?}", last.elapsed());
            last = std::time::Instant::now();
        };
        store.save_scan("d", &scan(&paths), 0).unwrap();
        lap("save_scan");
        store.library("d", Some("a")).unwrap();
        lap("library");
        let job = queue(&mut store, &Selection::New).unwrap();
        lap("create_job");
        store.set_job_state(job, JobState::Cancelled, 0).unwrap();
        let job = queue(&mut store, &Selection::New).unwrap();
        lap("create_job after a cancelled one");
        store.jobs().unwrap();
        lap("jobs");
        for _ in 0..100 {
            let item = store.next_item(job).unwrap().unwrap();
            let copied = Copied {
                path: item.target.clone(),
                sha256: "00".into(),
                outcome: Outcome::Imported,
            };
            store.finish_item("d", "a", &item, &copied, 0).unwrap();
        }
        lap("100 items");
    }

    #[test]
    fn an_import_that_waits_never_holds_up_the_others() {
        let mut store = store();
        store.add_archive("b", "/other", 1).unwrap();
        store.save_scan("d", &scan(&LIVE), 0).unwrap();
        let first = queue(&mut store, &Selection::New).unwrap();
        let second = store
            .create_job("d", "b", "Phone", &Selection::New, OnConflict::KeepBoth, 0)
            .unwrap()
            .unwrap();
        store.wait(first, WaitFor::Drive).unwrap();
        let due: Vec<i64> = store.due_jobs("d").unwrap().iter().map(|j| j.id).collect();
        assert_eq!(due, [second, first]);
    }

    #[test]
    fn a_retry_leaves_out_files_that_changed_meanwhile() {
        let mut store = store();
        store.save_scan("d", &scan(&LIVE[2..]), 0).unwrap();
        let job = queue(&mut store, &Selection::New).unwrap();
        let item = store.next_item(job).unwrap().unwrap();
        store.fail_item(item.id, "changed", false).unwrap();
        store.set_job_state(job, JobState::Incomplete, 0).unwrap();
        let mut newer = scan(&LIVE[2..]);
        newer.files[0].size = 11;
        store.save_scan("d", &newer, 1).unwrap();
        assert!(!store.retry_failed(job).unwrap());
        assert!(queue(&mut store, &Selection::New).is_some());
    }

    #[test]
    fn unfinished_imports_are_listed_however_old_they_are() {
        let mut store = store();
        store.save_scan("d", &scan(&LIVE), 0).unwrap();
        let old = queue(&mut store, &Selection::New).unwrap();
        store.set_job_state(old, JobState::Paused, 0).unwrap();
        for _ in 0..60 {
            store.add_archive("b", "/other", 1).unwrap();
            let job = store
                .create_job("d", "b", "Phone", &Selection::New, OnConflict::KeepBoth, 0)
                .unwrap()
                .unwrap();
            store.set_job_state(job, JobState::Cancelled, 0).unwrap();
        }
        let jobs = store.jobs().unwrap();
        assert_eq!(jobs.len(), 51);
        assert_eq!(jobs.last().unwrap().id, old);
    }
}
