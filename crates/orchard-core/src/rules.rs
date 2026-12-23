//! Rules that do something by themselves: when they begin, what they may do, and what has to be
//! proven before the next step. Nothing here changes a device or restores a backup, and no such
//! action exists.

use chrono::{DateTime, Datelike, Local, Timelike};
use serde::{Deserialize, Serialize};

use crate::device::{Reading, Trust};
use crate::organize::Template;
use crate::protocol::{BackupWork, CheckResult, ConnectedDevice, Snapshot};
use crate::replica::Totals;
use crate::store::{JobState, JobSummary};

const MOST_ACTIONS: usize = 12;
const LONGEST_NAME: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Rule {
    pub id: String,
    pub name: String,
    pub on: bool,
    pub trigger: Trigger,
    /// All of them have to hold when it begins.
    pub conditions: Vec<Condition>,
    /// One after the other. The first that does not work ends the run.
    pub actions: Vec<Action>,
}

/// Without a device it is any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "when", rename_all = "snake_case")]
pub enum Trigger {
    Connected {
        device: Option<String>,
    },
    /// A device has photos or videos that are not in the archive.
    NewMedia {
        device: Option<String>,
    },
    /// The drive of an archive appears.
    DriveArrived {
        archive: String,
    },
    /// Minutes after midnight, in the time of this computer.
    Daily {
        minute: u16,
    },
    /// The name of a connection that the person trusts.
    Network {
        name: String,
    },
    /// An archive or a second copy was checked without a problem.
    Checked {
        folder: String,
    },
    BackedUp {
        device: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Condition {
    /// Of the device that the trigger is about.
    Charging,
    Battery {
        least: u8,
    },
    Network {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Everything new from the device.
    Import {
        archive: String,
    },
    /// Reads every file of an archive or a second copy.
    Check {
        folder: String,
    },
    /// Copies everything saved into folders by date. Originals stay where they are.
    Organize {
        folder: String,
        template: String,
    },
    /// Adds what is new to a second copy, once a person applied a comparison for it.
    Replicate {
        replica: String,
    },
    BackUp,
    Notify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Done,
    /// A condition did not hold, so nothing was done.
    NotNow,
    Failed,
    /// Stopped where only a person may go on.
    NeedsPerson,
    Stopped,
}

/// One time that a rule began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Run {
    pub id: i64,
    pub rule: String,
    pub name: String,
    /// The name of the device that it is about.
    pub device: Option<String>,
    pub began: i64,
    pub ended: Option<i64>,
    pub state: RunState,
    /// What each finished step proved, in the order of the steps.
    pub steps: Vec<String>,
    pub problem: Option<String>,
    /// Whether the person wants to hear about a good end.
    pub tell: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct RulesState {
    pub rules: Vec<Rule>,
    /// The most recent ones, newest first.
    pub runs: Vec<Run>,
}

/// Why a rule begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    pub device: Option<String>,
    /// The same cause never begins the same rule twice.
    pub key: String,
}

impl Rule {
    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > LONGEST_NAME {
            return Err(format!(
                "Give the rule a name of up to {LONGEST_NAME} characters."
            ));
        }
        if self.actions.is_empty() || self.actions.len() > MOST_ACTIONS {
            return Err(format!("A rule needs 1 to {MOST_ACTIONS} steps."));
        }
        let empty = "A network needs a name.".to_owned();
        match &self.trigger {
            Trigger::Daily { minute } if *minute >= 24 * 60 => {
                return Err("This is no time of the day.".into());
            }
            Trigger::Network { name } if name.trim().is_empty() => return Err(empty),
            _ => {}
        }
        let has_device = matches!(
            self.trigger,
            Trigger::Connected { .. } | Trigger::NewMedia { .. } | Trigger::BackedUp { .. }
        );
        for condition in &self.conditions {
            match condition {
                Condition::Network { name } if name.trim().is_empty() => return Err(empty),
                Condition::Battery { least } if *least > 100 => {
                    return Err("A battery holds at most 100 %.".into());
                }
                Condition::Charging | Condition::Battery { .. } if !has_device => {
                    return Err("Only a rule that begins with a device can look at one.".into());
                }
                _ => {}
            }
        }
        for action in &self.actions {
            match action {
                Action::Import { .. } | Action::BackUp if !has_device => {
                    return Err("Only a rule that begins with a device can copy from one.".into());
                }
                Action::BackUp if matches!(self.trigger, Trigger::BackedUp { .. }) => {
                    return Err("A backup cannot follow every backup.".into());
                }
                Action::Check { folder }
                    if self.trigger
                        == (Trigger::Checked {
                            folder: folder.clone(),
                        }) =>
                {
                    return Err("A check cannot follow every check of the same folder.".into());
                }
                Action::Organize { template, .. } => {
                    Template::parse(template).map_err(|error| error.to_string())?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn uses_networks(&self) -> bool {
        matches!(self.trigger, Trigger::Network { .. })
            || self
                .conditions
                .iter()
                .any(|c| matches!(c, Condition::Network { .. }))
    }

    /// Whether something that just changed begins this rule. `ran` is when a daily rule began
    /// last or was saved, so that a computer that slept catches up once and never doubles.
    pub fn due(
        &self,
        before: &Snapshot,
        after: &Snapshot,
        networks: (&[String], &[String]),
        now: DateTime<Local>,
        ran: DateTime<Local>,
    ) -> Vec<Cause> {
        if !self.on {
            return Vec::new();
        }
        let about = |udid: &str, key: String| Cause {
            device: Some(udid.to_owned()),
            key,
        };
        let plain = |key: String| Cause { device: None, key };
        let is = |wanted: &Option<String>, udid: &str| wanted.as_ref().is_none_or(|w| w == udid);
        let at = now.timestamp_millis();
        match &self.trigger {
            Trigger::Connected { device } => {
                let ready =
                    |snapshot: &Snapshot, udid: &str| find(snapshot, udid).is_some_and(is_ready);
                let new = after
                    .connected
                    .iter()
                    .filter(|d| is_ready(d) && is(device, &d.udid));
                new.filter(|d| !ready(before, &d.udid))
                    .map(|d| about(&d.udid, format!("connected {} {at}", d.udid)))
                    .collect()
            }
            Trigger::NewMedia { device } => {
                let scan = |snapshot: &Snapshot, udid: &str| {
                    let library = snapshot.imports.media.get(udid)?.library.as_ref()?;
                    Some((library.scanned, library.new_files))
                };
                let media = after.imports.media.keys().filter(|udid| is(device, udid));
                media
                    .filter_map(|udid| {
                        let (scanned, new) = scan(after, udid)?;
                        let is_other = scan(before, udid).is_none_or(|(old, _)| old != scanned);
                        (new > 0 && is_other)
                            .then(|| about(udid, format!("media {udid} {scanned}")))
                    })
                    .collect()
            }
            Trigger::DriveArrived { archive } => {
                let is_there = |s: &Snapshot| s.drives.iter().any(|d| d.archive == *archive);
                let arrived = is_there(after) && !is_there(before);
                arrived
                    .then(|| plain(format!("drive {archive} {at}")))
                    .into_iter()
                    .collect()
            }
            Trigger::Daily { minute } => {
                let today = now.num_days_from_ce();
                let passed = now.hour() * 60 + now.minute() >= u32::from(*minute);
                let done_today = ran.num_days_from_ce() == today
                    && ran.hour() * 60 + ran.minute() >= u32::from(*minute);
                (passed && !done_today && ran <= now)
                    .then(|| plain(format!("day {today}")))
                    .into_iter()
                    .collect()
            }
            Trigger::Network { name } => (networks.1.contains(name) && !networks.0.contains(name))
                .then(|| plain(format!("network {at}")))
                .into_iter()
                .collect(),
            Trigger::Checked { folder } => {
                let last = |s: &Snapshot| s.upkeep.folders.get(folder).and_then(|f| f.checked);
                let new = last(after).filter(|new| last(before).is_none_or(|b| b.at != new.at));
                new.filter(|new| is_sound(new).is_ok())
                    .map(|new| plain(format!("checked {folder} {}", new.at)))
                    .into_iter()
                    .collect()
            }
            Trigger::BackedUp { device } => {
                let ended = after.backups.ended.iter().filter(|(udid, end)| {
                    is(device, udid)
                        && end.work == BackupWork::Make
                        && end.problem.is_none()
                        && before
                            .backups
                            .ended
                            .get(*udid)
                            .is_none_or(|b| b.at != end.at)
                });
                ended
                    .map(|(udid, end)| about(udid, format!("backup {udid} {}", end.at)))
                    .collect()
            }
        }
    }

    /// Why it does not begin although it is due.
    pub fn unmet(
        &self,
        snapshot: &Snapshot,
        device: Option<&str>,
        networks: &[String],
    ) -> Option<String> {
        let facts = device
            .and_then(|udid| find(snapshot, udid))
            .and_then(|d| d.facts.as_ref());
        self.conditions
            .iter()
            .find_map(|condition| match condition {
                Condition::Network { name } => (!networks.contains(name))
                    .then(|| format!("This computer is not connected to “{name}”.")),
                // What the device does not tell does not hold.
                Condition::Charging => (!facts
                    .is_some_and(|f| f.battery.charging == Reading::Known(true)))
                .then(|| "The device is not charging.".into()),
                Condition::Battery { least } => (!facts.is_some_and(
                    |f| matches!(f.battery.percent, Reading::Known(percent) if percent >= *least),
                ))
                .then(|| format!("The battery is below {least} %.")),
            })
    }
}

fn find<'a>(snapshot: &'a Snapshot, udid: &str) -> Option<&'a ConnectedDevice> {
    snapshot.connected.iter().find(|d| d.udid == udid)
}

fn is_ready(device: &ConnectedDevice) -> bool {
    device.trust == Trust::Trusted && device.facts.is_some()
}

/// Sizes alone prove nothing, so only a check that read every file counts.
pub fn is_sound(checked: &CheckResult) -> Result<(), String> {
    if checked.problems > 0 {
        return Err(format!(
            "{} files are missing or damaged.",
            checked.problems
        ));
    }
    if checked.lost_records > 0 {
        return Err("Some records of the archive are gone.".into());
    }
    if !checked.contents {
        return Err("Only sizes were compared.".into());
    }
    Ok(())
}

/// Only an import without any gap lets the next step begin.
pub fn is_whole(job: &JobSummary) -> Result<(), String> {
    match job.state {
        JobState::Done if job.failed == 0 && job.skipped == 0 => Ok(()),
        JobState::Done | JobState::Incomplete => Err(format!(
            "{} files were not imported.",
            job.failed + job.skipped
        )),
        _ => Err("The import did not finish.".into()),
    }
}

/// Without a person only new files are added. Everything else needs a look at the comparison.
pub fn only_adds(totals: &Totals) -> Result<(), String> {
    let doubtful = totals.changed + totals.replica_only + totals.unrecorded + totals.uncertain;
    if doubtful == 0 {
        Ok(())
    } else {
        Err(format!(
            "{doubtful} files differ in a way that a person has to look at. Compare the copy and decide."
        ))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::device::{Battery, Facts, Link};
    use crate::protocol::{
        BackupEnd, BackupsState, Bus, ClipboardState, DesktopState, DeviceMedia, ExportState,
        FolderState, Imports, Upkeep, Wireless,
    };
    use crate::store::Library;

    fn empty() -> Snapshot {
        Snapshot {
            revision: 0,
            simulated: true,
            bus: Bus::Online,
            connected: Vec::new(),
            remembered: Vec::new(),
            imports: Imports::default(),
            clipboard: ClipboardState::default(),
            desktop: DesktopState::default(),
            upkeep: Upkeep::default(),
            wireless: Wireless::default(),
            handoff: Default::default(),
            mirror: Default::default(),
            export: ExportState::default(),
            drives: Vec::new(),
            explorer: crate::explore::ExplorerState::default(),
            backups: BackupsState::default(),
            rules: RulesState::default(),
        }
    }

    fn with_phone(trust: Trust, percent: u8) -> Snapshot {
        let facts = Facts {
            name: "Phone".into(),
            product_type: "iPhone17,1".into(),
            os_version: "26.1".into(),
            serial: Reading::Unsupported,
            battery: Battery {
                percent: Reading::Known(percent),
                charging: Reading::Unsupported,
                health_percent: Reading::Unsupported,
                cycles: Reading::Unsupported,
            },
            capacity_bytes: Reading::Unsupported,
            free_bytes: Reading::Unsupported,
        };
        let mut snapshot = empty();
        snapshot.connected.push(ConnectedDevice {
            udid: "a".into(),
            masked_id: "a".into(),
            link: Link::Usb,
            trust,
            facts: Some(facts),
        });
        snapshot
    }

    fn rule(trigger: Trigger) -> Rule {
        Rule {
            id: "r".into(),
            name: "Rule".into(),
            on: true,
            trigger,
            conditions: Vec::new(),
            actions: vec![Action::Notify],
        }
    }

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 6, day, hour, minute, 0)
            .unwrap()
    }

    fn due(rule: &Rule, before: &Snapshot, after: &Snapshot) -> Vec<Cause> {
        rule.due(before, after, (&[], &[]), at(2, 12, 0), at(1, 12, 0))
    }

    #[test]
    fn a_device_begins_a_rule_once_it_is_trusted_and_only_then() {
        let any = rule(Trigger::Connected { device: None });
        let (locked, ready) = (
            with_phone(Trust::Untrusted, 50),
            with_phone(Trust::Trusted, 50),
        );
        assert!(due(&any, &empty(), &locked).is_empty());
        assert_eq!(due(&any, &locked, &ready).len(), 1);
        assert!(due(&any, &ready, &ready).is_empty());
        let other = rule(Trigger::Connected {
            device: Some("b".into()),
        });
        assert!(due(&other, &empty(), &ready).is_empty());
        assert!(due(&Rule { on: false, ..any }, &empty(), &ready).is_empty());
    }

    #[test]
    fn every_scan_with_new_files_counts_once() {
        let media = |scanned, new_files| {
            let mut snapshot = empty();
            let library = Library {
                scanned,
                unread: 0,
                assets: 9,
                files: 9,
                bytes: 9,
                new_assets: new_files,
                new_files,
                new_bytes: new_files,
                oldest: None,
                newest: None,
                hints: None,
            };
            let media = DeviceMedia {
                library: Some(library),
                ..DeviceMedia::default()
            };
            snapshot.imports.media.insert("a".into(), media);
            snapshot
        };
        let new = rule(Trigger::NewMedia { device: None });
        let first = due(&new, &empty(), &media(1, 3));
        assert_eq!(first, due(&new, &empty(), &media(1, 3)), "the same key");
        // The count goes down while files arrive.
        assert!(due(&new, &media(1, 3), &media(1, 2)).is_empty());
        assert!(due(&new, &media(1, 3), &media(2, 0)).is_empty());
        assert_eq!(due(&new, &media(1, 3), &media(2, 1)).len(), 1);
    }

    #[test]
    fn a_daily_rule_catches_up_once_after_a_sleep() {
        let daily = rule(Trigger::Daily { minute: 8 * 60 });
        let count = |now, ran| daily.due(&empty(), &empty(), (&[], &[]), now, ran).len();
        assert_eq!(count(at(2, 7, 59), at(1, 8, 0)), 0);
        assert_eq!(count(at(2, 8, 0), at(1, 8, 0)), 1);
        assert_eq!(count(at(2, 23, 0), at(1, 8, 0)), 1);
        assert_eq!(count(at(2, 23, 5), at(2, 23, 0)), 0);
        // Saved in the morning for later that day, and in the evening for tomorrow.
        assert_eq!(count(at(2, 8, 0), at(2, 7, 0)), 1);
        assert_eq!(count(at(2, 9, 0), at(2, 8, 30)), 0);
        // The clock was set back.
        assert_eq!(count(at(2, 9, 0), at(5, 8, 0)), 0);
    }

    #[test]
    fn a_network_counts_when_it_appears() {
        let home = rule(Trigger::Network {
            name: "Home".into(),
        });
        let names = ["Home".to_owned()];
        let count = |old: &[String], new: &[String]| {
            home.due(&empty(), &empty(), (old, new), at(2, 8, 0), at(1, 8, 0))
                .len()
        };
        assert_eq!(
            (
                count(&[], &names),
                count(&names, &names),
                count(&names, &[])
            ),
            (1, 0, 0)
        );
    }

    #[test]
    fn only_a_sound_check_and_a_whole_backup_begin_something() {
        let checked = |at, problems, contents| {
            let mut snapshot = empty();
            let checked = CheckResult {
                at,
                contents,
                files: 9,
                bytes: 9,
                problems,
                lost_records: 0,
            };
            let state = FolderState {
                checked: Some(checked),
                ..FolderState::default()
            };
            snapshot.upkeep.folders.insert("f".into(), state);
            snapshot
        };
        let after = rule(Trigger::Checked { folder: "f".into() });
        assert_eq!(
            due(&after, &checked(1, 0, true), &checked(2, 0, true)).len(),
            1
        );
        for bad in [
            checked(1, 0, true),
            checked(2, 1, true),
            checked(2, 0, false),
        ] {
            assert!(due(&after, &checked(1, 0, true), &bad).is_empty());
        }
        let ended = |work, problem: Option<&str>| {
            let mut snapshot = empty();
            let problem = problem.map(str::to_owned);
            let end = BackupEnd {
                work,
                at: 5,
                device: String::new(),
                problem,
                folder: None,
            };
            snapshot.backups.ended.insert("a".into(), end);
            snapshot
        };
        let after = rule(Trigger::BackedUp { device: None });
        assert_eq!(
            due(&after, &empty(), &ended(BackupWork::Make, None)).len(),
            1
        );
        assert!(due(&after, &empty(), &ended(BackupWork::Make, Some("x"))).is_empty());
        assert!(due(&after, &empty(), &ended(BackupWork::Restore, None)).is_empty());
    }

    #[test]
    fn what_a_device_does_not_tell_does_not_hold() {
        let mut careful = rule(Trigger::Connected { device: None });
        careful.conditions = vec![Condition::Battery { least: 50 }];
        let unmet = |rule: &Rule, percent| {
            rule.unmet(&with_phone(Trust::Trusted, percent), Some("a"), &[])
                .is_some()
        };
        assert!(!unmet(&careful, 50) && unmet(&careful, 49));
        assert!(careful.unmet(&empty(), Some("a"), &[]).is_some());
        careful.conditions = vec![Condition::Charging];
        assert!(unmet(&careful, 100));
    }

    #[test]
    fn rules_that_cannot_work_or_never_end_are_refused() {
        let connected = || Trigger::Connected { device: None };
        let with = |trigger, actions| {
            Rule {
                actions,
                ..rule(trigger)
            }
            .validate()
            .is_ok()
        };
        let import = || Action::Import {
            archive: "x".into(),
        };
        let check = || Action::Check { folder: "x".into() };
        assert!(with(connected(), vec![import(), check(), Action::BackUp]));
        assert!(!with(connected(), vec![]));
        assert!(!with(Trigger::Daily { minute: 1 }, vec![import()]));
        assert!(!with(Trigger::Daily { minute: 1440 }, vec![check()]));
        assert!(!with(
            Trigger::Checked { folder: "x".into() },
            vec![check()]
        ));
        assert!(!with(
            Trigger::BackedUp { device: None },
            vec![Action::BackUp]
        ));
        let organize = |template: &str| Action::Organize {
            folder: "/y".into(),
            template: template.into(),
        };
        assert!(with(connected(), vec![organize("{year}/{name}")]));
        assert!(!with(connected(), vec![organize("{nonsense}")]));
        assert!(
            Rule {
                name: " ".into(),
                ..rule(connected())
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn no_step_can_restore_or_touch_a_device() {
        for name in ["restore", "restore_backup", "delete", "erase", "send"] {
            let text = format!("{{\"kind\":\"{name}\"}}");
            assert!(serde_json::from_str::<Action>(&text).is_err(), "{name}");
        }
    }

    #[test]
    fn a_copy_only_grows_without_a_person() {
        assert!(
            only_adds(&Totals {
                new: 5,
                timestamp_only: 1,
                ..Totals::default()
            })
            .is_ok()
        );
        for doubtful in [
            Totals {
                changed: 1,
                ..Totals::default()
            },
            Totals {
                replica_only: 1,
                ..Totals::default()
            },
            Totals {
                unrecorded: 1,
                ..Totals::default()
            },
            Totals {
                uncertain: 1,
                ..Totals::default()
            },
        ] {
            assert!(only_adds(&doubtful).is_err());
        }
    }
}
