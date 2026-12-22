//! What uses the space on devices and in archives.
//!
//! Everything here is measured, except where a name says that it is a guess. Nothing is
//! ever removed.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::catalog::{Asset, Catalog, Files, Kind};
use crate::media::{Format, format};
use crate::store::{Store, StoreError};

const DAY: i64 = 86_400_000;
/// Videos are old after a year.
const OLD: i64 = 365 * DAY;
const LARGEST: usize = 10;
/// The report has to fit into one line of the protocol.
const MOST_GROUPS: usize = 30;
const MOST_PATHS: usize = 5;
/// A year is enough to see where it goes.
const MOST_DAYS: i64 = 366;
const LOW: u64 = 10_000_000_000;

/// The space of a device or drive as it was measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Space {
    /// Unix milliseconds.
    pub at: i64,
    pub total: u64,
    pub free: u64,
}

impl Space {
    /// Less than a tenth, and too little for a few long videos.
    pub fn is_low(&self) -> bool {
        self.free < LOW.min(self.total / 10)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Share {
    pub items: u64,
    pub bytes: u64,
}

impl Share {
    fn add(&mut self, bytes: u64) {
        self.items += 1;
        self.bytes += bytes;
    }

    fn of<'a>(assets: impl IntoIterator<Item = &'a Asset>) -> Self {
        let mut share = Self::default();
        assets.into_iter().for_each(|a| share.add(a.bytes));
        share
    }
}

/// When the files on a device were read last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct LastScan {
    /// Unix milliseconds.
    pub at: i64,
    /// Whether every folder and file could be read.
    pub complete: bool,
}

/// Files with exactly the same contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct SameFiles {
    /// Of one of them.
    pub bytes: u64,
    pub count: u64,
    /// The first of them, sorted.
    pub paths: Vec<String>,
}

/// What photos and videos use in one place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Usage {
    pub all: Share,
    /// Largest first, like everything that follows.
    pub kinds: Vec<(Kind, Share)>,
    pub formats: Vec<(String, Share)>,
    pub largest: Vec<Asset>,
    /// Taken more than a year ago.
    pub old_videos: Share,
    /// Where `old_videos` ends, in Unix milliseconds.
    pub old_until: i64,
    /// A guess: phones save screenshots as PNG, but not everything in PNG is one.
    pub screenshots: Share,
    /// Items of which every file was saved as the last scan found it. This says nothing
    /// about the state of the copies today.
    pub saved: Share,
    /// Only among files whose contents are known, because they were saved.
    pub same: Vec<SameFiles>,
    /// What all groups hold beyond one file each.
    pub repeated: Share,
}

/// What a `Usage` is made from. Reading it is all that needs the store.
pub struct PlaceFiles {
    files: Files,
    same: Vec<SameFiles>,
}

impl Usage {
    pub fn new(place: PlaceFiles, now: i64) -> Self {
        let PlaceFiles { files, mut same } = place;
        let mut assets = Catalog::new(files).into_assets();
        assets.sort_by(|a, b| (b.bytes, &a.key).cmp(&(a.bytes, &b.key)));
        let (mut kinds, mut formats) = (BTreeMap::new(), BTreeMap::new());
        for asset in &assets {
            let kind: &mut (Kind, Share) = kinds
                .entry(asset.kind as u8)
                .or_insert((asset.kind, Share::default()));
            kind.1.add(asset.bytes);
            let format: &mut Share = formats.entry(asset.format.clone()).or_default();
            format.add(asset.bytes);
        }
        let mut kinds: Vec<_> = kinds.into_values().collect();
        kinds.sort_by_key(|(_, share)| std::cmp::Reverse(share.bytes));
        let mut formats: Vec<_> = formats.into_iter().collect();
        formats.sort_by_key(|(_, share)| std::cmp::Reverse(share.bytes));
        let old_until = now - OLD;
        let old = |a: &&Asset| a.kind == Kind::Video && a.taken.is_some_and(|t| t < old_until);
        let png = |a: &&Asset| a.kind == Kind::Photo && a.format == "PNG";
        let repeated = Share {
            items: same.iter().map(|s| s.count - 1).sum(),
            bytes: same.iter().map(|s| s.bytes * (s.count - 1)).sum(),
        };
        same.sort_by_key(|s| std::cmp::Reverse(s.bytes * (s.count - 1)));
        same.truncate(MOST_GROUPS);
        Self {
            all: Share::of(&assets),
            kinds,
            formats,
            old_videos: Share::of(assets.iter().filter(old)),
            old_until,
            screenshots: Share::of(assets.iter().filter(png)),
            saved: Share::of(assets.iter().filter(|a| a.is_saved())),
            largest: {
                assets.truncate(LARGEST);
                assets
            },
            same,
            repeated,
        }
    }
}

impl Store {
    /// What the last scan found on the device.
    pub fn device_files(&self, udid: &str) -> Result<PlaceFiles, StoreError> {
        let same = self.same_files(
            "SELECT DISTINCT f.path, a.sha256, f.size
             FROM source_file f JOIN archived_file a
               ON a.device = f.device AND a.source_path = f.path
                 AND a.size = f.size AND a.modified_ns = f.modified_ns
             WHERE f.device = ?1 AND f.size > 0
             ORDER BY 2, 1",
            udid,
        )?;
        let files = Files::on_device(self, udid)?;
        Ok(PlaceFiles { files, same })
    }

    /// What was saved into the archive, whether or not its drive is connected.
    pub fn archive_files(&self, archive: &str) -> Result<PlaceFiles, StoreError> {
        let same = self.same_files(
            "SELECT DISTINCT path, sha256, size FROM archived_file
             WHERE archive = ?1 AND size > 0
             ORDER BY 2, 1",
            archive,
        )?;
        let files = Files::in_archive(self, archive)?;
        Ok(PlaceFiles { files, same })
    }

    /// Absent until the device was read once.
    pub fn last_scan(&self, udid: &str) -> Result<Option<LastScan>, StoreError> {
        let sql = "SELECT finished, unread = '[]' FROM scan WHERE device = ?1
                   ORDER BY id DESC LIMIT 1";
        let scan = self.db.query_row(sql, [udid], |row| {
            Ok(LastScan {
                at: row.get(0)?,
                complete: row.get(1)?,
            })
        });
        Ok(scan.optional()?)
    }

    /// Expects paths, hashes and sizes, in the order of the hashes.
    fn same_files(&self, sql: &str, place: &str) -> Result<Vec<SameFiles>, StoreError> {
        let mut query = self.db.prepare(sql)?;
        let mut rows = query.query([place])?;
        let mut groups: Vec<SameFiles> = Vec::new();
        let mut last = String::new();
        while let Some(row) = rows.next()? {
            let (path, hash): (String, String) = (row.get(0)?, row.get(1)?);
            // Descriptions of edits are often equal, tiny, and needed each time.
            if format(&path) == Format::Data {
                continue;
            }
            if hash != last {
                // A group of one is no group.
                groups.pop_if(|group| group.count < 2);
                groups.push(SameFiles {
                    bytes: row.get::<_, i64>(2)? as u64,
                    count: 0,
                    paths: Vec::new(),
                });
                last = hash;
            }
            if let Some(group) = groups.last_mut() {
                group.count += 1;
                if group.paths.len() < MOST_PATHS {
                    group.paths.push(path);
                }
            }
        }
        groups.pop_if(|group| group.count < 2);
        Ok(groups)
    }

    /// Keeps the last measurement of each day.
    pub fn record_space(&self, place: &str, space: &Space) -> Result<(), StoreError> {
        let day = space.at.div_euclid(DAY);
        self.db.execute(
            "INSERT INTO space (place, day, at, total, free) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT DO UPDATE SET at = excluded.at, total = excluded.total,
               free = excluded.free",
            params![place, day, space.at, space.total as i64, space.free as i64],
        )?;
        self.db.execute(
            "DELETE FROM space WHERE place = ?1 AND day <= ?2",
            params![place, day - MOST_DAYS],
        )?;
        Ok(())
    }

    /// Oldest first.
    pub fn space_history(&self, place: &str) -> Result<Vec<Space>, StoreError> {
        let mut query = self
            .db
            .prepare("SELECT at, total, free FROM space WHERE place = ?1 ORDER BY day")?;
        let rows = query.query_map([place], |row| {
            Ok(Space {
                at: row.get(0)?,
                total: row.get::<_, i64>(1)? as u64,
                free: row.get::<_, i64>(2)? as u64,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1000 * DAY;

    fn found(store: &Store, path: &str, size: i64, day: i64) {
        store
            .db
            .execute(
                "INSERT INTO source_file (device, path, size, modified_ns, asset, part, scan)
                 VALUES ('p', ?1, ?2, ?3, '', '', 1)",
                params![path, size, day * DAY * 1_000_000],
            )
            .unwrap();
    }

    fn saved(store: &Store, archive: &str, path: &str, size: i64, day: i64, sha: &str) {
        store
            .db
            .execute(
                "INSERT INTO archived_file
                   (archive, device, source_path, size, modified_ns, path, sha256, verified)
                 VALUES (?1, 'p', ?2, ?3, ?4, 'phone/' || ?2, ?5, 1)",
                params![archive, path, size, day * DAY * 1_000_000, sha],
            )
            .unwrap();
    }

    #[test]
    fn places_are_counted_apart_and_guesses_stay_guesses() {
        let store = Store::in_memory().unwrap();
        store.add_archive("a", "/a", 0).unwrap();
        store.add_archive("b", "/b", 0).unwrap();
        found(&store, "DCIM/1/IMG_1.MOV", 900, 10);
        found(&store, "DCIM/1/IMG_2.MOV", 500, 999);
        found(&store, "DCIM/1/IMG_3.PNG", 20, 999);
        found(&store, "DCIM/1/IMG_4.HEIC", 10, 999);
        found(&store, "DCIM/1/IMG_4.MOV", 30, 999);
        found(&store, "DCIM/1/IMG_5.PNG", 20, 999);
        saved(&store, "a", "DCIM/1/IMG_1.MOV", 900, 10, "x");
        // An older version does not show that the file on the device is saved.
        saved(&store, "a", "DCIM/1/IMG_2.MOV", 400, 998, "y");
        saved(&store, "a", "DCIM/1/IMG_3.PNG", 20, 999, "z");
        saved(&store, "a", "DCIM/1/IMG_5.PNG", 20, 999, "z");
        saved(&store, "b", "DCIM/1/IMG_1.AAE", 5, 10, "same");
        saved(&store, "b", "DCIM/1/IMG_2.AAE", 5, 10, "same");
        // The same file in two archives is a second copy, not a duplicate.
        saved(&store, "b", "DCIM/1/IMG_1.MOV", 900, 10, "x");

        let phone = Usage::new(store.device_files("p").unwrap(), NOW);
        let share = |items, bytes| Share { items, bytes };
        assert_eq!(phone.all, share(5, 1480));
        assert_eq!(phone.old_videos, share(1, 900));
        assert_eq!(phone.screenshots, share(2, 40));
        assert_eq!(phone.saved, share(3, 940));
        assert_eq!(phone.repeated, share(1, 20));
        assert_eq!(
            phone.same[0].paths,
            ["DCIM/1/IMG_3.PNG", "DCIM/1/IMG_5.PNG"]
        );
        assert_eq!(
            phone.kinds,
            [
                (Kind::Video, share(2, 1400)),
                (Kind::Photo, share(2, 40)),
                (Kind::Live, share(1, 40)),
            ]
        );
        assert_eq!(phone.largest[0].key, "DCIM/1/IMG_1");

        let a = Usage::new(store.archive_files("a").unwrap(), NOW);
        assert_eq!((a.all, a.repeated), (share(4, 1340), share(1, 20)));
        let b = Usage::new(store.archive_files("b").unwrap(), NOW);
        assert_eq!((b.all, b.repeated), (share(2, 910), share(0, 0)));
        assert_eq!(
            Usage::new(store.device_files("other").unwrap(), NOW).all,
            share(0, 0)
        );
    }

    #[test]
    fn a_scan_with_gaps_says_so() {
        use crate::scan::{Scan, Unread};
        let mut store = Store::in_memory().unwrap();
        assert_eq!(store.last_scan("p").unwrap(), None);
        let mut scan = Scan {
            files: Vec::new(),
            unread: Vec::new(),
        };
        store.save_scan("p", &scan, 5).unwrap();
        let last = |at, complete| Some(LastScan { at, complete });
        assert_eq!(store.last_scan("p").unwrap(), last(5, true));
        scan.unread.push(Unread {
            path: "PhotoData".into(),
            reason: "denied".into(),
        });
        store.save_scan("p", &scan, 6).unwrap();
        assert_eq!(store.last_scan("p").unwrap(), last(6, false));
    }

    #[test]
    fn history_keeps_one_value_a_day_and_forgets_after_a_year() {
        let store = Store::in_memory().unwrap();
        let space = |at, free| Space {
            at,
            total: 100,
            free,
        };
        for (at, free) in [
            (0, 90),
            (400 * DAY, 80),
            (400 * DAY + 5, 70),
            (401 * DAY, 60),
        ] {
            store.record_space("p", &space(at, free)).unwrap();
        }
        assert_eq!(
            store.space_history("p").unwrap(),
            [space(400 * DAY + 5, 70), space(401 * DAY, 60)]
        );
        assert!(store.space_history("q").unwrap().is_empty());
    }

    #[test]
    fn low_depends_on_the_size_of_the_drive() {
        let low = |total, free| Space { at: 0, total, free }.is_low();
        let gb = 1_000_000_000;
        assert!(low(64 * gb, 6 * gb) && !low(64 * gb, 7 * gb));
        assert!(low(4000 * gb, 9 * gb) && !low(4000 * gb, 11 * gb));
        assert!(!low(0, 0));
    }
}
