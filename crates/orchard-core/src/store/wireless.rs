//! Paired phones, and files on their way to or from them.

use rusqlite::params;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Store, StoreError};
use crate::protocol::{Exchanged, Phone};

impl Store {
    pub fn save_phone(&self, phone: &Phone, token: &[u8; 32]) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO phone (id, token, record) VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET record = excluded.record",
            params![phone.id, token, serde_json::to_string(phone)?],
        )?;
        Ok(())
    }

    /// Takes everything that belongs to the phone with it.
    pub fn remove_phone(&self, id: &str) -> Result<(), StoreError> {
        self.db
            .execute("DELETE FROM phone WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn phones(&self) -> Result<Vec<(Phone, [u8; 32])>, StoreError> {
        let mut query = self
            .db
            .prepare("SELECT record, token FROM phone ORDER BY rowid")?;
        let rows = query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?;
        rows.map(|row| {
            let (record, token) = row?;
            Ok((serde_json::from_str(&record)?, token))
        })
        .collect()
    }

    pub fn save_exchange(
        &self,
        summary: &Exchanged,
        record: &impl Serialize,
    ) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO exchange (id, phone, added, record) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET record = excluded.record",
            params![
                summary.id,
                summary.phone,
                summary.added,
                serde_json::to_string(record)?
            ],
        )?;
        Ok(())
    }

    pub fn remove_exchange(&self, id: &str) -> Result<(), StoreError> {
        self.db
            .execute("DELETE FROM exchange WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Records of an older version that cannot be read any more are left out.
    pub fn exchanges<T: DeserializeOwned>(&self) -> Result<Vec<T>, StoreError> {
        let mut query = self
            .db
            .prepare("SELECT record FROM exchange ORDER BY added, id")?;
        let rows = query.query_map([], |r| r.get::<_, String>(0))?;
        let records = rows.collect::<Result<Vec<_>, _>>()?;
        Ok(records
            .iter()
            .filter_map(|record| serde_json::from_str(record).ok())
            .collect())
    }
}
