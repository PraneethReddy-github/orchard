//! Decides whether a backup may go onto a device, and what the person has to know before.

use serde::{Deserialize, Serialize};

use crate::backup::Backup;
use crate::contents::property_list;
use crate::device::{Facts, Link, Reading};

/// A restore that runs out of power can leave a device that does not start.
const LEAST_BATTERY: u8 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct RestorePlan {
    /// Allows one restore of exactly this. Absent if there are problems.
    pub token: Option<String>,
    /// The name that the person has to type.
    pub device: String,
    /// Tells devices with the same name apart.
    pub model: String,
    pub masked_id: String,
    pub backup: Backup,
    /// Why it cannot be done.
    pub problems: Vec<String>,
    /// What the person should think about.
    pub warnings: Vec<String>,
}

/// The model that a backup was made of, from the description next to its files.
pub fn model_in(description: &[u8]) -> Option<String> {
    let description = property_list(description)?.into_dictionary()?;
    Some(description.get("Product Type")?.as_string()?.to_owned())
}

fn family(model: &str) -> &str {
    model.trim_end_matches(|c: char| c.is_ascii_digit() || c == ',')
}

fn version(text: &str) -> Option<Vec<u32>> {
    let mut parts: Vec<u32> = text
        .split('.')
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    // 18 and 18.0 are the same.
    while parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// Problems first, then warnings.
pub fn judge(
    backup: &Backup,
    model: Option<&str>,
    udid: &str,
    link: Link,
    facts: &Facts,
) -> (Vec<String>, Vec<String>) {
    let (mut problems, mut warnings) = (Vec::new(), Vec::new());
    let gb = |bytes: u64| format!("{:.1} GB", bytes as f64 / 1e9);
    if link != Link::Usb {
        problems
            .push("Connect the device with a cable. A restore over Wi-Fi can break off.".into());
    }
    match model {
        Some(model) if family(model) == family(&facts.product_type) => {}
        Some(model) => problems.push(format!(
            "The backup is of an {}, and this is an {}.",
            family(model),
            family(&facts.product_type)
        )),
        None => problems.push("The backup does not say which model it is of.".into()),
    }
    match (version(&backup.os_version), version(&facts.os_version)) {
        (Some(old), Some(new)) if old <= new => {}
        (Some(_), Some(_)) => problems.push(format!(
            "The backup is of iOS {}, and the device has iOS {}. Update the device first.",
            backup.os_version, facts.os_version
        )),
        _ => problems.push("The versions of iOS cannot be compared.".into()),
    }
    if backup.checked.is_some_and(|checked| checked.damaged > 0) {
        problems.push("Files of this backup are missing or damaged.".into());
    }
    match facts.battery.percent {
        Reading::Known(percent) if percent >= LEAST_BATTERY => {}
        Reading::Known(percent) => problems.push(format!(
            "The battery is at {percent} %. Charge it to at least {LEAST_BATTERY} % first."
        )),
        _ => warnings.push("The device does not tell how full its battery is.".into()),
    }
    match (&facts.capacity_bytes, &facts.free_bytes) {
        (Reading::Known(all), _) if backup.bytes > *all => problems.push(format!(
            "The backup needs {}, and the device holds {}.",
            gb(backup.bytes),
            gb(*all)
        )),
        (Reading::Known(_), Reading::Known(free)) if backup.bytes > *free => {
            warnings.push(format!(
                "The backup has {}, and the device has {} left. It may refuse the restore.",
                gb(backup.bytes),
                gb(*free)
            ));
        }
        (Reading::Known(_), Reading::Known(_)) => {}
        _ => warnings.push("The device does not tell how much room it has.".into()),
    }
    if backup.udid != udid {
        warnings.push(format!(
            "The backup is of another device, “{}”.",
            backup.device
        ));
    }
    if backup.absent.is_some_and(|absent| absent > 0) {
        warnings.push("The device had left some files out when it made this backup.".into());
    }
    if !backup.encrypted {
        warnings.push(
            "The backup is not encrypted, so it holds no saved passwords, Health data or call history."
                .into(),
        );
    }
    (problems, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::Checked;
    use crate::device::Battery;

    fn backup() -> Backup {
        Backup {
            id: "x".into(),
            udid: "a".into(),
            device: "Phone".into(),
            os_version: "26.1".into(),
            started: 1,
            finished: 2,
            encrypted: true,
            files: 1,
            bytes: 50,
            new_bytes: 50,
            absent: None,
            checked: None,
            computer: None,
        }
    }

    fn facts() -> Facts {
        Facts {
            name: "Phone".into(),
            product_type: "iPhone17,1".into(),
            os_version: "26.1".into(),
            serial: Reading::Unsupported,
            battery: Battery {
                percent: Reading::Known(80),
                charging: Reading::Known(true),
                health_percent: Reading::Unsupported,
                cycles: Reading::Unsupported,
            },
            capacity_bytes: Reading::Known(100),
            free_bytes: Reading::Known(60),
        }
    }

    #[test]
    fn a_fitting_device_has_no_problems() {
        let judged = |b: &Backup, f: &Facts| judge(b, Some("iPhone14,2"), "a", Link::Usb, f);
        assert_eq!(judged(&backup(), &facts()), (vec![], vec![]));
        for (old, new) in [("26", "26.0"), ("9.3.5", "10.0"), ("26.1", "26.10")] {
            let backup = Backup {
                os_version: old.into(),
                ..backup()
            };
            let facts = Facts {
                os_version: new.into(),
                ..facts()
            };
            assert_eq!(
                judged(&backup, &facts).0,
                Vec::<String>::new(),
                "{old} {new}"
            );
        }
    }

    #[test]
    fn everything_that_can_harm_the_device_is_a_problem() {
        let one = |backup: Backup, facts: Facts, model, link| {
            let (problems, _) = judge(&backup, model, "a", link, &facts);
            assert_eq!(problems.len(), 1, "{problems:?}");
        };
        let model = Some("iPhone14,2");
        one(backup(), facts(), model, Link::Network);
        one(backup(), facts(), None, Link::Usb);
        one(backup(), facts(), Some("iPad14,2"), Link::Usb);
        for wrong in ["26.2", "27", "", "x"] {
            let backup = Backup {
                os_version: wrong.into(),
                ..backup()
            };
            one(backup, facts(), model, Link::Usb);
        }
        one(
            Backup {
                bytes: 101,
                ..backup()
            },
            facts(),
            model,
            Link::Usb,
        );
        let checked = Some(Checked { at: 1, damaged: 1 });
        one(
            Backup {
                checked,
                ..backup()
            },
            facts(),
            model,
            Link::Usb,
        );
        let mut empty = facts();
        empty.battery.percent = Reading::Known(29);
        one(backup(), empty, model, Link::Usb);
    }

    #[test]
    fn doubts_are_warnings() {
        let mut facts = facts();
        facts.battery.percent = Reading::Unsupported;
        facts.free_bytes = Reading::Known(10);
        let backup = Backup {
            absent: Some(3),
            encrypted: false,
            ..backup()
        };
        let judged = judge(&backup, Some("iPhone17,1"), "b", Link::Usb, &facts);
        assert_eq!((judged.0.len(), judged.1.len()), (0, 5), "{judged:?}");
    }
}
