//! What other programs were told, and what still has to be told.

use rusqlite::params;

use super::{Store, StoreError};
use crate::extend::{Delivery, DeliveryState, Event};

const KEPT: i64 = 200;

impl Store {
    /// Does nothing if this receiver has or had the event already.
    pub fn add_delivery(&self, target: &str, event: &Event, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO delivery (target, event, record, due) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT DO NOTHING",
            params![target, event.id, serde_json::to_string(event)?, now],
        )?;
        self.db.execute(
            "DELETE FROM delivery WHERE due IS NULL AND id NOT IN
             (SELECT id FROM delivery ORDER BY id DESC LIMIT ?1)",
            params![KEPT],
        )?;
        Ok(())
    }

    /// The one that was due first, if it is due, and when the next one is.
    pub fn next_delivery(&self, now: i64) -> Result<(Option<Delivery>, Option<i64>), StoreError> {
        let next: Option<i64> = self
            .db
            .query_row("SELECT min(due) FROM delivery", [], |r| r.get(0))?;
        if next.is_none_or(|due| due > now) {
            return Ok((None, next));
        }
        let mut found = self.deliveries_where("due <= ?1 ORDER BY due, id LIMIT 1", now)?;
        Ok((found.pop(), next))
    }

    pub fn set_delivery(
        &self,
        id: i64,
        state: DeliveryState,
        due: Option<i64>,
        answer: Option<&str>,
    ) -> Result<(), StoreError> {
        let state = serde_json::to_value(state)?;
        self.db.execute(
            "UPDATE delivery SET tries = tries + (?2 = 'started'), state = ?2, due = ?3, answer = ?4
             WHERE id = ?1",
            params![id, state.as_str(), due, answer],
        )?;
        Ok(())
    }

    /// Settles what was being done when the service ended. A receiver can tell by the
    /// identifier if it had an event already, but an add-on would do its work twice.
    pub fn recover_deliveries(&self) -> Result<(), StoreError> {
        self.db.execute_batch(
            "UPDATE delivery SET state = 'waiting', due = 0
             WHERE state = 'started' AND target LIKE 'hook:%';
             UPDATE delivery SET state = 'failed',
             answer = 'The service ended while it ran. It does not run twice for one event.'
             WHERE state = 'started';",
        )?;
        Ok(())
    }

    pub fn deliveries(&self, limit: u16) -> Result<Vec<Delivery>, StoreError> {
        self.deliveries_where("true ORDER BY id DESC LIMIT ?1", limit.into())
    }

    pub fn drop_deliveries(&self, target: &str) -> Result<(), StoreError> {
        self.db
            .execute("DELETE FROM delivery WHERE target = ?1", params![target])?;
        Ok(())
    }

    fn deliveries_where(&self, what: &str, value: i64) -> Result<Vec<Delivery>, StoreError> {
        let mut query = self.db.prepare(&format!(
            "SELECT id, target, record, tries, state, answer FROM delivery WHERE {what}"
        ))?;
        let rows = query.query_map(params![value], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, String>(2)?,
                r.get(3)?,
                r.get::<_, String>(4)?,
                r.get(5)?,
            ))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (id, target, record, tries, state, answer) = row?;
            found.push(Delivery {
                id,
                target,
                event: serde_json::from_str(&record)?,
                tries,
                state: serde_json::from_value(state.into())?,
                answer,
            });
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extend::{API, EventKind};

    #[test]
    fn each_event_reaches_a_receiver_once() {
        let store = Store::in_memory().unwrap();
        let event = Event {
            api: API,
            id: "import-1-5".into(),
            kind: EventKind::ImportFinished,
            at: 5,
            ok: true,
            files: Some(3),
            failed: Some(0),
            archive: None,
        };
        store.add_delivery("hook:a", &event, 10).unwrap();
        store.add_delivery("hook:a", &event, 10).unwrap();
        store.add_delivery("hook:b", &event, 20).unwrap();
        assert_eq!(store.next_delivery(9).unwrap(), (None, Some(10)));
        let first = store.next_delivery(30).unwrap().0.unwrap();
        assert_eq!((&*first.target, first.tries), ("hook:a", 0));
        store
            .set_delivery(first.id, DeliveryState::Started, None, None)
            .unwrap();
        // As if the service ended here.
        store.recover_deliveries().unwrap();
        let first = store.next_delivery(30).unwrap().0.unwrap();
        assert_eq!((&*first.target, first.tries), ("hook:a", 1));
        store.add_delivery("addon:c", &event, 0).unwrap();
        let addon = store.deliveries(1).unwrap().remove(0);
        store
            .set_delivery(addon.id, DeliveryState::Started, None, None)
            .unwrap();
        store.recover_deliveries().unwrap();
        assert_eq!(store.deliveries(1).unwrap()[0].state, DeliveryState::Failed);
        store
            .set_delivery(first.id, DeliveryState::Done, None, Some("ok"))
            .unwrap();
        // It stays known after it is over.
        store.add_delivery("hook:a", &event, 40).unwrap();
        let next = store.next_delivery(50).unwrap().0.unwrap();
        assert_eq!(next.target, "hook:b");
        store.drop_deliveries("hook:b").unwrap();
        assert_eq!(store.next_delivery(50).unwrap(), (None, None));
        assert_eq!(store.deliveries(10).unwrap().len(), 2);
    }
}
