//! Everything that was ever found on a device or saved from one, ready to browse.
//!
//! Built from the store in one go and kept in memory, so that filters, sorting and
//! scrolling through a hundred thousand items never touch the disk.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{Datelike, Local, TimeZone};
use rusqlite::{Params, params};
use serde::{Deserialize, Serialize};

use crate::media::{EDITS, Format, Part, asset_key, extension, format, group, is_edit, is_raw};
use crate::store::{Store, StoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Photo,
    Live,
    Raw,
    Video,
    /// Data without a picture, such as an edit whose photo is gone.
    Other,
}

/// One photo or video with everything that belongs to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Asset {
    pub device: String,
    /// Unique for the device: folder and name without extension.
    pub key: String,
    /// Extension of the main file, in capitals.
    pub format: String,
    pub kind: Kind,
    pub edited: bool,
    /// Unix milliseconds. Absent when the device gave no date.
    pub taken: Option<i64>,
    pub bytes: u64,
    pub files: u32,
    /// Files with a verified copy in some archive.
    pub saved: u32,
    /// Whether the last scan still found it on the device.
    pub on_device: bool,
}

impl Asset {
    pub fn is_saved(&self) -> bool {
        self.saved == self.files
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Place {
    /// On the device when it was last read.
    OnDevice,
    /// On the device, and not completely saved yet.
    Unsaved,
    /// On the device, and completely saved.
    Saved,
    /// Saved, and not on the device when it was last read.
    OnlySaved,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Order {
    #[default]
    Newest,
    Oldest,
    Largest,
    Name,
}

/// Every condition that is set must match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Filter {
    pub device: Option<String>,
    pub kind: Option<Kind>,
    pub place: Option<Place>,
    /// Part of the name or folder, in any case.
    pub text: String,
    /// Extension in capitals.
    pub format: Option<String>,
    /// Unix milliseconds, the first included and the second not.
    pub from: Option<i64>,
    pub until: Option<i64>,
    pub order: Order,
}

/// Consecutive items of one month in local time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Section {
    /// Absent for items without a date, and when the order does not follow dates.
    pub year: Option<i32>,
    pub month: Option<u32>,
    pub count: usize,
}

/// The outline of a filtered view. Its items are fetched in pieces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Outline {
    /// Pieces that report another revision belong to an outdated outline.
    pub revision: u64,
    pub count: usize,
    pub bytes: u64,
    pub sections: Vec<Section>,
    /// Every format in the catalog, for the filter.
    pub formats: Vec<String>,
}

/// One file of an asset, with everything known about where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Piece {
    /// Where it is or was on the device.
    pub path: String,
    pub part: Part,
    pub size: u64,
    pub modified: Option<i64>,
    /// Whether the last scan still found exactly this version.
    pub on_device: bool,
    pub copies: Vec<SavedCopy>,
}

/// A copy whose contents matched what the device sent when it was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct SavedCopy {
    pub archive: String,
    /// Relative to the archive's folder.
    pub path: String,
    pub sha256: String,
    /// When its contents were last compared, in Unix milliseconds.
    pub verified: i64,
    /// Whether a file of this size is there right now. Its drive may be away.
    pub in_place: bool,
}

impl Store {
    /// Every version of every file of one asset, the main file first.
    pub fn pieces(&self, device: &str, key: &str) -> Result<Vec<Piece>, StoreError> {
        let mut query = self.db.prepare(
            "SELECT path, size, modified_ns, 1, NULL, NULL, NULL, NULL
             FROM source_file WHERE device = ?1 AND asset = ?2
             UNION ALL
             SELECT source_path, size, modified_ns, 0, archive, path, sha256, verified
             FROM archived_file
             WHERE device = ?1 AND (source_path = ?2
               OR (source_path > ?2 || '.' AND source_path < ?2 || '/')
               OR (source_path > ?3 || '/' AND source_path < ?3 || '0'))
             ORDER BY 1, 3 DESC, 8 DESC",
        )?;
        let mut found: BTreeMap<(String, i64, i64), (bool, Vec<SavedCopy>)> = BTreeMap::new();
        let edits = format!("{EDITS}{key}");
        let mut rows = query.query(params![device, key, edits])?;
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            // The ranges above can also contain neighbours such as "IMG_1.x.HEIC".
            if asset_key(&path) != key {
                continue;
            }
            let entry = found.entry((path, row.get(1)?, row.get(2)?)).or_default();
            entry.0 |= row.get::<_, bool>(3)?;
            if let Some(archive) = row.get(4)? {
                entry.1.push(SavedCopy {
                    archive,
                    path: row.get(5)?,
                    sha256: row.get(6)?,
                    verified: row.get(7)?,
                    in_place: false,
                });
            }
        }
        let parts: HashMap<String, Part> = group(found.keys().map(|(path, ..)| path.as_str()))
            .into_values()
            .flatten()
            .map(|(part, path)| (path.to_owned(), part))
            .collect();
        let mut pieces: Vec<Piece> = found
            .into_iter()
            .map(|((path, size, modified_ns), (on_device, copies))| Piece {
                part: parts[&path],
                path,
                size: size as u64,
                modified: milliseconds(modified_ns),
                on_device,
                copies,
            })
            .collect();
        pieces
            .sort_by(|a, b| (a.part, !a.on_device, &a.path).cmp(&(b.part, !b.on_device, &b.path)));
        Ok(pieces)
    }
}

/// Zero means that the device gave no date.
fn milliseconds(modified_ns: i64) -> Option<i64> {
    (modified_ns != 0).then_some(modified_ns.div_euclid(1_000_000))
}

pub struct Catalog {
    assets: Vec<Asset>,
}

/// A filtered and sorted list of positions in the catalog.
pub struct View {
    pub outline: Outline,
    order: Vec<u32>,
}

#[derive(Default)]
struct Draft {
    image: Option<(String, i64)>,
    video: Option<(String, i64)>,
    raw: bool,
    edited: bool,
    other: Option<(String, i64)>,
    bytes: u64,
    files: u32,
    saved: u32,
    on_device: bool,
}

impl Draft {
    fn add(&mut self, path: &str, size: u64, modified_ns: i64, saved: bool, here: bool) {
        self.bytes += size;
        self.files += 1;
        self.saved += u32::from(saved);
        self.on_device |= here;
        if is_edit(path) {
            self.edited = true;
            return;
        }
        let slot = match format(path) {
            Format::Image => &mut self.image,
            Format::Video => &mut self.video,
            Format::Data | Format::Unknown => &mut self.other,
        };
        let raw = is_raw(path);
        // A camera can save a raw file and a finished picture under one name.
        if slot.is_none() || raw {
            // Any other name stays out of the list that people filter by.
            let name = match format(path) {
                Format::Unknown => "OTHER".into(),
                _ => extension(path).to_uppercase(),
            };
            *slot = Some((name, modified_ns));
        }
        self.raw |= raw;
    }

    fn finish(self, device: String, key: String) -> Asset {
        let kind = match (&self.image, &self.video) {
            (Some(_), _) if self.raw => Kind::Raw,
            (Some(_), Some(_)) => Kind::Live,
            (Some(_), None) => Kind::Photo,
            (None, Some(_)) => Kind::Video,
            (None, None) => Kind::Other,
        };
        let (format, modified_ns) = self.image.or(self.video).or(self.other).unwrap_or_default();
        Asset {
            device,
            key,
            format,
            kind,
            edited: self.edited,
            taken: milliseconds(modified_ns),
            bytes: self.bytes,
            files: self.files,
            saved: self.saved,
            on_device: self.on_device,
        }
    }
}

/// What the catalog is built from. Reading it is all that needs the store.
pub struct Files(Vec<File>);

struct File {
    device: String,
    path: String,
    size: u64,
    modified_ns: i64,
    saved: bool,
    on_device: bool,
}

impl Files {
    pub fn read(store: &Store) -> Result<Self, StoreError> {
        // A file that left the device is represented by its latest saved version.
        Self::query(
            store,
            "SELECT f.device, f.path, f.size, f.modified_ns, 1, EXISTS (
               SELECT 1 FROM archived_file a
               WHERE a.device = f.device AND a.source_path = f.path
                 AND a.size = f.size AND a.modified_ns = f.modified_ns), 0
             FROM source_file f
             UNION ALL
             SELECT a.device, a.source_path, a.size, a.modified_ns, 0, 1, max(a.verified)
             FROM archived_file a
             WHERE NOT EXISTS (
                 SELECT 1 FROM source_file f WHERE f.device = a.device AND f.path = a.source_path)
             GROUP BY a.device, a.source_path",
            params![],
        )
    }

    fn query(store: &Store, sql: &str, values: impl Params) -> Result<Self, StoreError> {
        let mut query = store.db.prepare(sql)?;
        let files = query.query_map(values, |row| {
            Ok(File {
                device: row.get(0)?,
                path: row.get(1)?,
                size: row.get::<_, i64>(2)? as u64,
                modified_ns: row.get(3)?,
                on_device: row.get(4)?,
                saved: row.get(5)?,
            })
        })?;
        Ok(Self(files.collect::<Result<_, _>>()?))
    }
}

impl Files {
    /// Exactly what the last scan found on one device.
    pub(crate) fn on_device(store: &Store, udid: &str) -> Result<Self, StoreError> {
        Self::query(
            store,
            "SELECT f.device, f.path, f.size, f.modified_ns, 1, EXISTS (
               SELECT 1 FROM archived_file a
               WHERE a.device = f.device AND a.source_path = f.path
                 AND a.size = f.size AND a.modified_ns = f.modified_ns)
             FROM source_file f WHERE f.device = ?1",
            params![udid],
        )
    }

    /// Every version of every file in one archive.
    pub(crate) fn in_archive(store: &Store, archive: &str) -> Result<Self, StoreError> {
        Self::query(
            store,
            "SELECT device, source_path, size, modified_ns, 0, 1
             FROM archived_file WHERE archive = ?1",
            params![archive],
        )
    }
}

impl Catalog {
    pub(crate) fn into_assets(self) -> Vec<Asset> {
        self.assets
    }

    pub fn new(files: Files) -> Self {
        let mut drafts: HashMap<(String, String), Draft> = HashMap::new();
        for file in files.0 {
            let key = asset_key(&file.path);
            drafts.entry((file.device, key)).or_default().add(
                &file.path,
                file.size,
                file.modified_ns,
                file.saved,
                file.on_device,
            );
        }
        Self {
            assets: drafts
                .into_iter()
                .map(|((device, key), draft)| draft.finish(device, key))
                .collect(),
        }
    }

    pub fn view(&self, filter: &Filter, revision: u64) -> View {
        let text = filter.text.trim().to_lowercase();
        let wanted = |a: &Asset| {
            filter.device.as_ref().is_none_or(|d| *d == a.device)
                && filter.kind.is_none_or(|k| k == a.kind)
                && filter.format.as_ref().is_none_or(|f| *f == a.format)
                && filter.place.is_none_or(|place| match place {
                    Place::OnDevice => a.on_device,
                    Place::Unsaved => a.on_device && !a.is_saved(),
                    Place::Saved => a.on_device && a.is_saved(),
                    Place::OnlySaved => !a.on_device,
                })
                && filter
                    .from
                    .is_none_or(|from| a.taken.is_some_and(|t| t >= from))
                && filter
                    .until
                    .is_none_or(|until| a.taken.is_some_and(|t| t < until))
                && (text.is_empty() || a.key.to_lowercase().contains(&text))
        };
        let mut order: Vec<u32> = (0u32..)
            .zip(&self.assets)
            .filter(|(_, a)| wanted(a))
            .map(|(at, _)| at)
            .collect();
        let at = |i: u32| &self.assets[i as usize];
        // The key settles ties, so that a view never shuffles.
        let tie = |a: &Asset, b: &Asset| (&a.key, &a.device).cmp(&(&b.key, &b.device));
        order.sort_unstable_by(|&a, &b| {
            let (a, b) = (at(a), at(b));
            match filter.order {
                // Items without a date come last either way.
                Order::Newest => b.taken.cmp(&a.taken).then_with(|| tie(b, a)),
                Order::Oldest => (a.taken.is_none(), a.taken)
                    .cmp(&(b.taken.is_none(), b.taken))
                    .then_with(|| tie(a, b)),
                Order::Largest => b.bytes.cmp(&a.bytes).then_with(|| tie(a, b)),
                Order::Name => tie(a, b),
            }
        });
        let by_date = matches!(filter.order, Order::Newest | Order::Oldest);
        let mut sections: Vec<Section> = Vec::new();
        for &i in &order {
            let month = at(i)
                .taken
                .filter(|_| by_date)
                .and_then(|t| Local.timestamp_millis_opt(t).earliest());
            let (year, month) = (month.map(|m| m.year()), month.map(|m| m.month()));
            match sections.last_mut() {
                Some(last) if (last.year, last.month) == (year, month) => last.count += 1,
                _ => sections.push(Section {
                    year,
                    month,
                    count: 1,
                }),
            }
        }
        let formats: BTreeSet<&String> = self.assets.iter().map(|a| &a.format).collect();
        View {
            outline: Outline {
                revision,
                count: order.len(),
                bytes: order.iter().map(|&i| at(i).bytes).sum(),
                sections,
                formats: formats.into_iter().cloned().collect(),
            },
            order,
        }
    }

    pub fn page(&self, view: &View, offset: usize, limit: usize) -> Vec<Asset> {
        view.order
            .iter()
            .skip(offset)
            .take(limit)
            .map(|&i| self.assets[i as usize].clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Found, Scan};

    const DAY: i64 = 86_400_000;

    fn scan(files: &[(&str, u64, i64)]) -> Scan {
        Scan {
            files: files
                .iter()
                .map(|(path, size, ms)| Found {
                    path: (*path).into(),
                    size: *size,
                    modified_ns: ms * 1_000_000,
                })
                .collect(),
            unread: Vec::new(),
        }
    }

    fn save(store: &Store, device: &str, path: &str, size: u64, ms: i64, verified: i64) {
        store
            .db
            .execute(
                "INSERT INTO archived_file
                   (archive, device, source_path, size, modified_ns, path, sha256, verified)
                 VALUES ('a', ?1, ?2, ?3, ?4, ?2, '00', ?5)",
                params![device, path, size as i64, ms * 1_000_000, verified],
            )
            .unwrap();
    }

    fn catalog() -> Catalog {
        let mut store = Store::in_memory().unwrap();
        store.add_archive("a", "/archive", 0).unwrap();
        let phone = [
            ("DCIM/100APPLE/IMG_0001.HEIC", 10, 400 * DAY),
            ("DCIM/100APPLE/IMG_0001.MOV", 20, 400 * DAY),
            (
                "PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/FullSizeRender.heic",
                5,
                450 * DAY,
            ),
            ("DCIM/100APPLE/IMG_0002.MP4", 900, 401 * DAY),
            ("DCIM/100APPLE/IMG_0003.JPG", 7, 0),
            ("DCIM/100APPLE/IMG_0004.JPG", 7, 40 * DAY),
            ("DCIM/100APPLE/IMG_0004.DNG", 70, 40 * DAY),
        ];
        store.save_scan("phone", &scan(&phone), 0).unwrap();
        // The other device repeats a name.
        let tablet = [("DCIM/100APPLE/IMG_0001.HEIC", 11, 10 * DAY)];
        store.save_scan("tablet", &scan(&tablet), 0).unwrap();
        save(
            &store,
            "phone",
            "DCIM/100APPLE/IMG_0002.MP4",
            900,
            401 * DAY,
            1,
        );
        save(
            &store,
            "phone",
            "DCIM/100APPLE/IMG_0001.HEIC",
            10,
            400 * DAY,
            1,
        );
        // Left the device, saved twice in different versions.
        save(
            &store,
            "phone",
            "DCIM/100APPLE/IMG_0009.PNG",
            1,
            20 * DAY,
            1,
        );
        save(
            &store,
            "phone",
            "DCIM/100APPLE/IMG_0009.PNG",
            2,
            21 * DAY,
            2,
        );
        // An older version of a file that is still there says nothing about the new one.
        save(
            &store,
            "phone",
            "DCIM/100APPLE/IMG_0004.JPG",
            6,
            39 * DAY,
            1,
        );
        Catalog::new(Files::read(&store).unwrap())
    }

    fn keys(catalog: &Catalog, filter: &Filter) -> Vec<String> {
        let view = catalog.view(filter, 1);
        assert_eq!(view.outline.count, view.order.len());
        let sections: usize = view.outline.sections.iter().map(|s| s.count).sum();
        assert_eq!(sections, view.outline.count);
        catalog
            .page(&view, 0, 100)
            .into_iter()
            .map(|a| format!("{} {}", a.device, a.key.rsplit('_').next().unwrap()))
            .collect()
    }

    #[test]
    fn assets_combine_their_files_and_what_is_saved() {
        let catalog = catalog();
        let filter = Filter {
            device: Some("phone".into()),
            order: Order::Name,
            ..Filter::default()
        };
        let view = catalog.view(&filter, 1);
        let assets = catalog.page(&view, 0, 100);
        let kinds: Vec<Kind> = assets.iter().map(|a| a.kind).collect();
        assert_eq!(
            kinds,
            [Kind::Live, Kind::Video, Kind::Photo, Kind::Raw, Kind::Photo]
        );
        let live = &assets[0];
        assert_eq!((live.files, live.saved, live.bytes), (3, 1, 35));
        assert!(live.edited && live.on_device && !live.is_saved());
        assert_eq!(
            live.taken,
            Some(400 * DAY),
            "an edit never changes the date"
        );
        assert_eq!((assets[2].taken, assets[2].saved), (None, 0));
        assert_eq!((assets[3].format.as_str(), assets[3].saved), ("DNG", 0));
        let gone = &assets[4];
        assert!(gone.is_saved() && !gone.on_device);
        assert_eq!((gone.bytes, gone.files), (2, 1), "only the latest version");
    }

    #[test]
    fn the_pieces_of_an_asset_say_where_each_file_is() {
        let mut store = Store::in_memory().unwrap();
        store.add_archive("a", "/archive", 0).unwrap();
        let key = "DCIM/100APPLE/IMG_1";
        let edit = format!("PhotoData/Mutations/{key}/Adjustments/FullSizeRender.heic");
        let photo = format!("{key}.HEIC");
        let files = [
            (photo.as_str(), 10, 5),
            (&edit, 5, 6),
            ("DCIM/100APPLE/IMG_1.x.HEIC", 1, 7),
            ("DCIM/100APPLE/IMG_10.HEIC", 1, 7),
        ];
        store.save_scan("d", &scan(&files), 0).unwrap();
        for (path, size, ms) in files {
            save(&store, "d", path, size, ms, 1);
        }
        // Saved before it was changed on the device.
        save(&store, "d", &photo, 9, 4, 0);
        let pieces = store.pieces("d", key).unwrap();
        let seen: Vec<_> = pieces
            .iter()
            .map(|p| (p.part, p.size, p.on_device, p.copies.len()))
            .collect();
        assert_eq!(
            seen,
            [
                (Part::Original, 10, true, 1),
                (Part::Original, 9, false, 1),
                (Part::Edit, 5, true, 1)
            ]
        );
        assert!(store.pieces("other", key).unwrap().is_empty());
    }

    #[test]
    fn filters_combine_and_orders_are_stable() {
        let catalog = catalog();
        let with = |change: &dyn Fn(&mut Filter)| {
            let mut filter = Filter::default();
            change(&mut filter);
            keys(&catalog, &filter)
        };
        assert_eq!(
            with(&|_| ()),
            [
                "phone 0002",
                "phone 0001",
                "phone 0004",
                "phone 0009",
                "tablet 0001",
                "phone 0003"
            ]
        );
        let oldest = with(&|f| f.order = Order::Oldest);
        assert_eq!((&*oldest[0], &*oldest[5]), ("tablet 0001", "phone 0003"));
        assert_eq!(with(&|f| f.order = Order::Largest)[0], "phone 0002");
        assert_eq!(with(&|f| f.place = Some(Place::OnlySaved)), ["phone 0009"]);
        assert_eq!(with(&|f| f.place = Some(Place::Saved)), ["phone 0002"]);
        assert_eq!(with(&|f| f.place = Some(Place::Unsaved)).len(), 4);
        assert_eq!(with(&|f| f.place = Some(Place::OnDevice)).len(), 5);
        assert_eq!(with(&|f| f.text = " img_0004 ".into()), ["phone 0004"]);
        assert_eq!(with(&|f| f.format = Some("HEIC".into())).len(), 2);
        let some_days = with(&|f| {
            f.from = Some(20 * DAY);
            f.until = Some(400 * DAY);
            f.kind = Some(Kind::Raw);
        });
        assert_eq!(some_days, ["phone 0004"]);
    }

    #[test]
    #[ignore = "measurement"]
    fn a_hundred_thousand_assets() {
        let paths: Vec<String> = (0..100_000)
            .map(|i| format!("DCIM/{}APPLE/IMG_{:04}.HEIC", 100 + i / 1000, i % 1000))
            .collect();
        let files: Vec<(&str, u64, i64)> = (1i64..)
            .zip(&paths)
            .map(|(i, p)| (p.as_str(), 1000, i * 3_600_000))
            .collect();
        let mut store = Store::in_memory().unwrap();
        store.add_archive("a", "/archive", 0).unwrap();
        store.save_scan("d", &scan(&files), 0).unwrap();
        for (path, size, ms) in &files[..50_000] {
            save(&store, "d", path, *size, *ms, 1);
        }
        let at = std::time::Instant::now();
        let catalog = Catalog::new(Files::read(&store).unwrap());
        println!("read: {:?}", at.elapsed());
        let at = std::time::Instant::now();
        let view = catalog.view(&Filter::default(), 1);
        println!("view: {:?}", at.elapsed());
        let filter = Filter {
            text: "0042".into(),
            ..Filter::default()
        };
        let at = std::time::Instant::now();
        assert_eq!(catalog.view(&filter, 1).outline.count, 100);
        println!("search: {:?}", at.elapsed());
        let at = std::time::Instant::now();
        assert_eq!(catalog.page(&view, 90_000, 200).len(), 200);
        println!("page: {:?}", at.elapsed());
    }
}
