//! Second copies of archives, and what the last checks found.

use rusqlite::{OptionalExtension, params};

use super::{Store, StoreError};
use crate::protocol::{CheckResult, ReplicaRecord, SyncResult};

impl Store {
    pub fn add_replica(&self, replica: &ReplicaRecord, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO replica (id, archive, path, added) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET path = excluded.path",
            params![replica.id, replica.archive, replica.path, now],
        )?;
        Ok(())
    }

    /// Forgets the folder. What is in it stays.
    pub fn remove_replica(&self, id: &str) -> Result<bool, StoreError> {
        self.db
            .execute("DELETE FROM upkeep WHERE folder = ?1", params![id])?;
        let removed = self
            .db
            .execute("DELETE FROM replica WHERE id = ?1", params![id])?;
        Ok(removed > 0)
    }

    pub fn replicas(&self) -> Result<Vec<ReplicaRecord>, StoreError> {
        let mut query = self
            .db
            .prepare("SELECT id, archive, path FROM replica ORDER BY added, id")?;
        let rows = query.query_map([], |r| {
            Ok(ReplicaRecord {
                id: r.get(0)?,
                archive: r.get(1)?,
                path: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn save_check(&self, folder: &str, result: &CheckResult) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO upkeep (folder, checked) VALUES (?1, ?2)
             ON CONFLICT (folder) DO UPDATE SET checked = excluded.checked",
            params![folder, serde_json::to_string(result)?],
        )?;
        Ok(())
    }

    pub fn save_sync(&self, folder: &str, result: &SyncResult) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO upkeep (folder, synced) VALUES (?1, ?2)
             ON CONFLICT (folder) DO UPDATE SET synced = excluded.synced",
            params![folder, serde_json::to_string(result)?],
        )?;
        Ok(())
    }

    /// The last check and the last update of a folder. Results that a newer version
    /// wrote and this one cannot read count as absent.
    pub fn upkeep(
        &self,
        folder: &str,
    ) -> Result<(Option<CheckResult>, Option<SyncResult>), StoreError> {
        let row: Option<(Option<String>, Option<String>)> = self
            .db
            .query_row(
                "SELECT checked, synced FROM upkeep WHERE folder = ?1",
                params![folder],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (checked, synced) = row.unwrap_or_default();
        Ok((
            checked.and_then(|text| serde_json::from_str(&text).ok()),
            synced.and_then(|text| serde_json::from_str(&text).ok()),
        ))
    }
}
