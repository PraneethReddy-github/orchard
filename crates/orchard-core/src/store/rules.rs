//! Rules and their history.

use rusqlite::{OptionalExtension, params};

use super::{Store, StoreError};
use crate::rules::{Rule, Run, RunState};

/// Runs of each rule that stay in the history.
const KEPT: i64 = 50;

impl Store {
    pub fn save_rule(&self, rule: &Rule, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO rule (id, saved, record) VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET saved = excluded.saved, record = excluded.record",
            params![rule.id, now, serde_json::to_string(rule)?],
        )?;
        Ok(())
    }

    pub fn remove_rule(&self, id: &str) -> Result<bool, StoreError> {
        let removed = self
            .db
            .execute("DELETE FROM rule WHERE id = ?1", params![id])?;
        Ok(removed > 0)
    }

    /// With the time of the last change or the last run, whichever is later. Rules that a
    /// newer version wrote and this one cannot read are left out, and stay.
    pub fn rules(&self) -> Result<Vec<(Rule, i64)>, StoreError> {
        let mut query = self.db.prepare(
            "SELECT record, max(saved, coalesce((SELECT max(began) FROM rule_run
             WHERE rule = r.id AND cause NOT LIKE '% cut %'), 0)) FROM rule r ORDER BY rowid",
        )?;
        let rows = query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?;
        let mut found = Vec::new();
        for row in rows {
            let (record, since) = row?;
            if let Ok(rule) = serde_json::from_str(&record) {
                found.push((rule, since));
            }
        }
        Ok(found)
    }

    /// `None` if this cause already began the rule once.
    pub fn begin_run(&self, run: &Run, cause: &str) -> Result<Option<i64>, StoreError> {
        let id = self
            .db
            .query_row(
                "INSERT INTO rule_run (rule, cause, began, record) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT DO NOTHING RETURNING id",
                params![run.rule, cause, run.began, serde_json::to_string(run)?],
                |r| r.get(0),
            )
            .optional()?;
        self.db.execute(
            "DELETE FROM rule_run WHERE rule = ?1 AND id NOT IN
             (SELECT id FROM rule_run WHERE rule = ?1 ORDER BY id DESC LIMIT ?2)",
            params![run.rule, KEPT],
        )?;
        Ok(id)
    }

    pub fn save_run(&self, run: &Run) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE rule_run SET record = ?2 WHERE id = ?1",
            params![run.id, serde_json::to_string(run)?],
        )?;
        Ok(())
    }

    /// Newest first. The last run of every rule is there however old it is.
    pub fn runs(&self, limit: usize) -> Result<Vec<Run>, StoreError> {
        let mut query = self.db.prepare(
            "SELECT id, record FROM rule_run
                 WHERE id IN (SELECT id FROM rule_run ORDER BY id DESC LIMIT ?1)
                    OR id IN (SELECT max(id) FROM rule_run GROUP BY rule)
                 ORDER BY id DESC",
        )?;
        let rows = query.query_map(params![limit as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (id, record) = row?;
            if let Ok(run) = serde_json::from_str(&record) {
                found.push(Run { id, ..run });
            }
        }
        Ok(found)
    }

    /// For the start of the service. What was cut off may begin again for the same reason.
    pub fn end_cut_runs(&self, now: i64) -> Result<(), StoreError> {
        for mut run in self.runs(usize::MAX >> 1)? {
            if run.state == RunState::Running {
                run.state = RunState::Failed;
                run.ended = Some(now);
                run.problem = Some(
                    "The service ended before this was finished. The rule begins again when it is due the next time."
                        .into(),
                );
                self.save_run(&run)?;
                self.db.execute(
                    "UPDATE rule_run SET cause = cause || ' cut ' || id WHERE id = ?1",
                    params![run.id],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::Trigger;

    fn rule(id: &str) -> Rule {
        Rule {
            id: id.into(),
            name: "Evening".into(),
            on: true,
            trigger: Trigger::Daily { minute: 0 },
            conditions: Vec::new(),
            actions: Vec::new(),
        }
    }

    fn run(rule: &str, began: i64) -> Run {
        Run {
            id: 0,
            rule: rule.into(),
            name: "Evening".into(),
            device: None,
            began,
            ended: None,
            state: RunState::Running,
            steps: Vec::new(),
            problem: None,
            tell: false,
        }
    }

    #[test]
    fn a_run_that_was_cut_off_does_not_count_as_done() {
        let store = Store::in_memory().unwrap();
        store.save_rule(&rule("a"), 5).unwrap();
        assert!(store.begin_run(&run("a", 10), "day 1").unwrap().is_some());
        assert!(store.begin_run(&run("a", 11), "day 1").unwrap().is_none());
        assert_eq!(store.rules().unwrap()[0].1, 10);
        store.end_cut_runs(20).unwrap();
        assert_eq!(store.rules().unwrap()[0].1, 5);
        assert_eq!(store.runs(9).unwrap()[0].state, RunState::Failed);
        assert!(store.begin_run(&run("a", 21), "day 1").unwrap().is_some());
    }

    #[test]
    fn a_busy_rule_does_not_hide_what_another_one_does() {
        let store = Store::in_memory().unwrap();
        for id in ["a", "b"] {
            store.save_rule(&rule(id), 0).unwrap();
        }
        store.begin_run(&run("b", 1), "x").unwrap();
        for n in 0..60 {
            store.begin_run(&run("a", n), &n.to_string()).unwrap();
        }
        let runs = store.runs(3).unwrap();
        assert_eq!(runs.len(), 4);
        assert_eq!(runs[3].rule, "b");
        assert_eq!(store.runs(1000).unwrap().len(), KEPT as usize + 1);
        store.remove_rule("a").unwrap();
        assert_eq!(store.runs(1000).unwrap().len(), 1);
    }
}
