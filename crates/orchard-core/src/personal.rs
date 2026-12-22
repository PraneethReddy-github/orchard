//! Personal data in a device backup: contacts, calendars, calls, messages, voice memos and
//! notes. Apple changes these databases between versions, so every column that is not there
//! reads as empty, and a missing table says that the format is not known.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Offset, SecondsFormat, TimeDelta, Utc};
use chrono_tz::Tz;
use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};

use crate::contents::{Contents, ContentsError, EARLIEST, LATEST, has_table};

/// Apple counts from the start of 2001.
const EPOCH: i64 = 978_307_200;
const HOME: &str = "HomeDomain";
const MEMOS: &str = "AppDomainGroup-group.com.apple.VoiceMemos.shared";
const NOTES: &str = "AppDomainGroup-group.com.apple.notes";
/// All that is read of one kind at once.
const MOST: usize = 2 * 1024 * 1024 * 1024;
const TOO_MUCH: ContentsError = ContentsError::Damaged("it claims to hold too much");
/// A note is only text, so more than this is no note.
const LARGEST_NOTE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum PersonalKind {
    Contacts,
    Events,
    Calls,
    Messages,
    Memos,
    Notes,
}

impl PersonalKind {
    pub const ALL: [Self; 6] = [
        Self::Contacts,
        Self::Events,
        Self::Calls,
        Self::Messages,
        Self::Memos,
        Self::Notes,
    ];

    fn database(self) -> (&'static str, &'static str) {
        match self {
            Self::Contacts => (HOME, "Library/AddressBook/AddressBook.sqlitedb"),
            Self::Events => (HOME, "Library/Calendar/Calendar.sqlitedb"),
            Self::Calls => (HOME, "Library/CallHistoryDB/CallHistory.storedata"),
            Self::Messages => (HOME, "Library/SMS/sms.db"),
            Self::Memos => (MEMOS, "Recordings/CloudRecordings.db"),
            Self::Notes => (NOTES, "NoteStore.sqlite"),
        }
    }
}

/// A value with the name that the person gave it, such as "home".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Labelled {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Contact {
    pub first: String,
    pub middle: String,
    pub last: String,
    pub nickname: String,
    pub organization: String,
    pub job: String,
    pub note: String,
    /// Year, month and day.
    pub birthday: Option<String>,
    pub phones: Vec<Labelled>,
    pub emails: Vec<Labelled>,
    pub urls: Vec<Labelled>,
    pub addresses: Vec<Address>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Address {
    pub label: String,
    pub street: String,
    pub city: String,
    pub state: String,
    pub zip: String,
    pub country: String,
}

impl Contact {
    pub fn name(&self) -> String {
        let parts = [&self.first, &self.middle, &self.last];
        let parts: Vec<&str> = parts
            .map(|s| s.trim())
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        let others = || {
            let more = self.phones.iter().chain(&self.emails).map(|v| &v.value);
            [&self.nickname, &self.organization]
                .into_iter()
                .chain(more)
                .find(|s| !s.is_empty())
        };
        match parts.as_slice() {
            [] => others().cloned().unwrap_or_default(),
            parts => parts.join(" "),
        }
    }
}

/// Times are Unix milliseconds in all of these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export, rename = "CalendarEvent"))]
pub struct Event {
    pub id: String,
    pub calendar: String,
    pub title: String,
    pub place: String,
    pub note: String,
    pub start: i64,
    pub end: i64,
    /// Such events have dates only, which are kept as midnight in UTC.
    pub all_day: bool,
    /// The rule as calendars write it, if it repeats in a way that is known.
    pub repeats: Option<String>,
    /// It repeats, but in a way that is not known.
    pub irregular: bool,
    /// Such as `Europe/Paris`. Absent if nobody knows it.
    pub zone: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export, rename = "PhoneCall"))]
pub struct Call {
    pub at: i64,
    pub seconds: i64,
    pub number: String,
    pub name: String,
    pub outgoing: bool,
    pub answered: bool,
    /// The app, or the phone itself.
    pub service: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Chat {
    pub id: i64,
    /// What the group is called. Empty for most.
    pub name: String,
    pub members: Vec<String>,
    pub messages: i64,
    pub last: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Message {
    pub id: i64,
    pub at: i64,
    /// Empty for the person's own.
    pub from: String,
    pub own: bool,
    pub service: String,
    pub text: String,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    /// Below the domain `MediaDomain`. Absent if it was never on the device.
    pub path: Option<String>,
}

pub const ATTACHMENTS: &str = "MediaDomain";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export, rename = "VoiceMemo"))]
pub struct Memo {
    pub title: String,
    pub at: i64,
    pub seconds: i64,
    pub domain: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Note {
    pub title: String,
    pub folder: String,
    pub changed: i64,
    /// Absent if the note has a password of its own or cannot be read.
    pub text: Option<String>,
    pub locked: bool,
}

/// Which of these a backup holds.
pub fn kinds(contents: &Contents) -> Result<Vec<PersonalKind>, ContentsError> {
    let mut found = Vec::new();
    for kind in PersonalKind::ALL {
        let (domain, path) = kind.database();
        if contents.find(domain, path)?.is_some() {
            found.push(kind);
        }
    }
    Ok(found)
}

struct Database {
    inner: Connection,
}

impl Database {
    fn open(
        contents: &Contents,
        kind: PersonalKind,
        needed: &[&str],
    ) -> Result<Self, ContentsError> {
        let (domain, path) = kind.database();
        let inner = contents.database(domain, path)?.ok_or_else(|| match kind {
            PersonalKind::Calls if !contents.is_encrypted() => ContentsError::OnlyEncrypted,
            _ => ContentsError::Missing(path.into()),
        })?;
        for table in needed {
            if !has_table(&inner, table)? {
                return Err(ContentsError::Damaged(
                    "this version of the data is not known",
                ));
            }
        }
        Ok(Self { inner })
    }

    fn columns(&self, table: &str) -> Result<HashSet<String>, ContentsError> {
        let mut rows = self
            .inner
            .prepare("SELECT name FROM pragma_table_info(?1)")?;
        let names = rows.query_map([table], |row| row.get(0))?;
        Ok(names.collect::<Result<_, _>>()?)
    }

    /// The first of these columns that the table has, or nothing.
    fn pick(&self, table: &str, alias: &str, names: &[&str]) -> Result<String, ContentsError> {
        let columns = self.columns(table)?;
        let name = names.iter().find(|name| columns.contains(**name));
        Ok(name.map_or("NULL".into(), |name| format!("{alias}.{name}")))
    }

    fn all<T>(
        &self,
        query: &str,
        read: impl FnMut(&Row) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ContentsError> {
        self.some(query, [], read)
    }

    /// Stops at an amount of data that no person has, because a broken database can claim
    /// any amount.
    fn some<T>(
        &self,
        query: &str,
        about: impl rusqlite::Params,
        mut read: impl FnMut(&Row) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ContentsError> {
        use rusqlite::types::ValueRef;
        let mut prepared = self.inner.prepare(query)?;
        let columns = prepared.column_count();
        let mut rows = prepared.query(about)?;
        let (mut found, mut bytes) = (Vec::new(), 0_usize);
        while let Some(row) = rows.next()? {
            // What an entry takes besides its texts.
            bytes += 200;
            for column in 0..columns {
                if let ValueRef::Text(data) | ValueRef::Blob(data) = row.get_ref(column)? {
                    bytes += data.len();
                }
            }
            if bytes > MOST {
                return Err(TOO_MUCH);
            }
            found.push(read(row)?);
        }
        Ok(found)
    }

    fn has(&self, table: &str) -> Result<bool, ContentsError> {
        Ok(has_table(&self.inner, table)?)
    }
}

/// Text whatever the column holds, because SQLite does not keep to types.
fn text(row: &Row, at: usize) -> rusqlite::Result<String> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(at)? {
        ValueRef::Null => String::new(),
        ValueRef::Integer(number) => number.to_string(),
        ValueRef::Real(number) => number.to_string(),
        ValueRef::Text(text) | ValueRef::Blob(text) => String::from_utf8_lossy(text).into_owned(),
    })
}

fn number(row: &Row, at: usize) -> rusqlite::Result<i64> {
    Ok(real(row, at)? as i64)
}

fn real(row: &Row, at: usize) -> rusqlite::Result<f64> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(at)? {
        ValueRef::Integer(number) => number as f64,
        ValueRef::Real(number) => number,
        ValueRef::Text(text) => std::str::from_utf8(text)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0.0),
        _ => 0.0,
    })
}

/// Unix milliseconds from Apple's seconds, or zero if there is no time.
fn time(row: &Row, at: usize) -> rusqlite::Result<i64> {
    let seconds = real(row, at)?;
    Ok(if seconds == 0.0 {
        0
    } else {
        (((seconds + EPOCH as f64) * 1000.0) as i64).clamp(EARLIEST, LATEST)
    })
}

/// `_$!<Home>!$_` is how Apple writes its own labels.
fn label(text: &str) -> String {
    text.strip_prefix("_$!<")
        .and_then(|text| text.strip_suffix(">!$_"))
        .unwrap_or(text)
        .to_owned()
}

pub fn contacts(contents: &Contents) -> Result<Vec<Contact>, ContentsError> {
    let needed = ["ABPerson", "ABMultiValue"];
    let data = Database::open(contents, PersonalKind::Contacts, &needed)?;
    let mut columns = Vec::new();
    for name in [
        "First",
        "Middle",
        "Last",
        "Nickname",
        "Organization",
        "JobTitle",
        "Note",
        "Birthday",
    ] {
        columns.push(data.pick("ABPerson", "p", &[name])?);
    }
    let query = format!("SELECT p.ROWID, {} FROM ABPerson p", columns.join(", "));
    let mut people: BTreeMap<i64, Contact> = data
        .all(&query, |row| {
            let birthday = time(row, 8)?;
            let has_birthday = !text(row, 8)?.is_empty();
            let day = DateTime::from_timestamp_millis(birthday).filter(|_| has_birthday);
            let contact = Contact {
                first: text(row, 1)?,
                middle: text(row, 2)?,
                last: text(row, 3)?,
                nickname: text(row, 4)?,
                organization: text(row, 5)?,
                job: text(row, 6)?,
                note: text(row, 7)?,
                birthday: day.map(|day| day.format("%Y-%m-%d").to_string()),
                ..Contact::default()
            };
            Ok((row.get(0)?, contact))
        })?
        .into_iter()
        .collect();

    let labels = if data.has("ABMultiValueLabel")? {
        "(SELECT value FROM ABMultiValueLabel l WHERE l.ROWID = v.label)"
    } else {
        "NULL"
    };
    let query = format!(
        "SELECT v.record_id, v.property, {labels}, v.value, v.UID FROM ABMultiValue v ORDER BY v.UID"
    );
    let values = data.all(&query, |row| {
        let (name, value) = (label(&text(row, 2)?), text(row, 3)?);
        Ok((
            number(row, 0)?,
            number(row, 1)?,
            name,
            value,
            number(row, 4)?,
        ))
    })?;
    let mut parts: BTreeMap<i64, Address> = BTreeMap::new();
    if data.has("ABMultiValueEntry")? && data.has("ABMultiValueEntryKey")? {
        let query = "SELECT e.parent_id, k.value, e.value FROM ABMultiValueEntry e
                     JOIN ABMultiValueEntryKey k ON k.ROWID = e.key";
        for (parent, key, value) in data.all(query, |row| {
            Ok((number(row, 0)?, text(row, 1)?, text(row, 2)?))
        })? {
            let address = parts.entry(parent).or_default();
            match key.to_lowercase().as_str() {
                "street" => address.street = value,
                "city" => address.city = value,
                "state" => address.state = value,
                "zip" => address.zip = value,
                "country" => address.country = value,
                _ => {}
            }
        }
    }
    for (person, property, label, value, id) in values {
        let Some(person) = people.get_mut(&person) else {
            continue;
        };
        let value = Labelled { label, value };
        match property {
            3 => person.phones.push(value),
            4 => person.emails.push(value),
            22 => person.urls.push(value),
            5 => {
                if let Some(address) = parts.remove(&id) {
                    person.addresses.push(Address {
                        label: value.label,
                        ..address
                    });
                }
            }
            _ => {}
        }
    }
    let mut people: Vec<Contact> = people.into_values().collect();
    people.sort_by_cached_key(|person| person.name().to_lowercase());
    Ok(people)
}

pub fn events(contents: &Contents) -> Result<Vec<Event>, ContentsError> {
    let data = Database::open(contents, PersonalKind::Events, &["CalendarItem"])?;
    let pick = |names: &[&str]| data.pick("CalendarItem", "i", names);
    let (kind, calendar) = (pick(&["entity_type"])?, pick(&["calendar_id"])?);
    let place = pick(&["location_id"])?;
    let from = |table: &str, id: &str| -> Result<String, ContentsError> {
        Ok(if data.has(table)? {
            format!("(SELECT title FROM {table} t WHERE t.ROWID = {id})")
        } else {
            "NULL".into()
        })
    };
    // Kind 2 is an event, and others are reminders of old versions.
    let query = format!(
        "SELECT i.ROWID, {}, {}, {}, {}, {}, i.start_date, i.end_date, {}, {} FROM CalendarItem i
         WHERE coalesce({kind}, 2) = 2 AND i.start_date IS NOT NULL ORDER BY i.start_date",
        pick(&["UUID", "unique_identifier"])?,
        from("Calendar", &calendar)?,
        pick(&["summary"])?,
        from("Location", &place)?,
        pick(&["description"])?,
        pick(&["all_day"])?,
        pick(&["start_tz"])?,
    );
    let mut rules = BTreeMap::new();
    if data.has("Recurrence")? {
        let pick = |name| data.pick("Recurrence", "r", &[name]);
        let query = format!(
            "SELECT {}, {}, {}, {}, {}, {} FROM Recurrence r",
            pick("owner_id")?,
            pick("frequency")?,
            pick("interval")?,
            pick("count")?,
            pick("end_date")?,
            pick("specifier")?,
        );
        for (owner, rule) in data.all(&query, |row| Ok((number(row, 0)?, rule(row)?)))? {
            rules.insert(owner, rule);
        }
    }
    data.all(&query, |row| {
        let row_id: i64 = row.get(0)?;
        let id = text(row, 1)?;
        let all_day = number(row, 8)? != 0;
        let rule = rules.get(&row_id);
        let mut repeats = rule.cloned().flatten();
        // Events without a time end on a day.
        if all_day
            && let Some(rule) = &mut repeats
            && let Some(at) = rule.find("UNTIL=")
        {
            rule.truncate(at + "UNTIL=20260101".len());
        }
        let zone = Some(text(row, 9)?).filter(|zone| !zone.is_empty());
        Ok(Event {
            id: if id.is_empty() {
                format!("event-{row_id}")
            } else {
                id
            },
            calendar: text(row, 2)?,
            title: text(row, 3)?,
            place: text(row, 4)?,
            note: text(row, 5)?,
            start: time(row, 6)?,
            end: time(row, 7)?,
            all_day,
            irregular: rule.is_some_and(Option::is_none),
            repeats,
            zone,
        })
    })
}

/// Anything with days or months of its own is not known well enough to be written down.
fn rule(row: &Row) -> rusqlite::Result<Option<String>> {
    let often = match number(row, 1)? {
        1 => "DAILY",
        2 => "WEEKLY",
        3 => "MONTHLY",
        4 => "YEARLY",
        _ => return Ok(None),
    };
    if !text(row, 5)?.is_empty() {
        return Ok(None);
    }
    let (every, count, end) = (number(row, 2)?, number(row, 3)?, time(row, 4)?);
    let mut rule = format!("FREQ={often}");
    if every > 1 {
        rule += &format!(";INTERVAL={every}");
    }
    if count > 0 {
        rule += &format!(";COUNT={count}");
    } else if let Some(end) = DateTime::from_timestamp_millis(end).filter(|_| end != 0) {
        rule += &format!(";UNTIL={}", end.format("%Y%m%dT%H%M%SZ"));
    }
    Ok(Some(rule))
}

pub fn calls(contents: &Contents) -> Result<Vec<Call>, ContentsError> {
    let data = Database::open(contents, PersonalKind::Calls, &["ZCALLRECORD"])?;
    let pick = |name| data.pick("ZCALLRECORD", "c", &[name]);
    let query = format!(
        "SELECT {}, {}, {}, {}, {}, {}, {} FROM ZCALLRECORD c ORDER BY c.ZDATE DESC",
        pick("ZDATE")?,
        pick("ZDURATION")?,
        pick("ZADDRESS")?,
        pick("ZNAME")?,
        pick("ZORIGINATED")?,
        pick("ZANSWERED")?,
        pick("ZSERVICE_PROVIDER")?,
    );
    data.all(&query, |row| {
        Ok(Call {
            at: time(row, 0)?,
            seconds: number(row, 1)?,
            number: text(row, 2)?,
            name: text(row, 3)?,
            outgoing: number(row, 4)? != 0,
            answered: number(row, 5)? != 0,
            service: text(row, 6)?,
        })
    })
}

/// Holds the open database, because it can be large and many pages are read from it.
pub struct Messages {
    data: Database,
    body: String,
    message_time: &'static str,
}

const MESSAGE_TABLES: [&str; 4] = ["message", "handle", "chat", "chat_message_join"];

impl Messages {
    pub fn open(contents: &Contents) -> Result<Self, ContentsError> {
        let data = Database::open(contents, PersonalKind::Messages, &MESSAGE_TABLES)?;
        let body = data.pick("message", "m", &["attributedBody"])?;
        Ok(Self {
            data,
            body,
            // Nanoseconds since iOS 11, and seconds before.
            message_time: "(CASE WHEN abs(m.date) > 100000000000 THEN m.date / 1000000000.0 ELSE m.date END)",
        })
    }

    /// The conversation with the newest message comes first.
    pub fn chats(&self) -> Result<Vec<Chat>, ContentsError> {
        let name = self.data.pick("chat", "c", &["display_name"])?;
        let query = format!(
            "SELECT c.ROWID, {name}, c.chat_identifier, count(m.ROWID), max({})
             FROM chat c JOIN chat_message_join j ON j.chat_id = c.ROWID
             JOIN message m ON m.ROWID = j.message_id
             GROUP BY c.ROWID ORDER BY 5 DESC",
            self.message_time
        );
        let mut chats = self.data.all(&query, |row| {
            Ok(Chat {
                id: row.get(0)?,
                name: text(row, 1)?,
                members: vec![text(row, 2)?],
                messages: number(row, 3)?,
                last: time(row, 4)?,
            })
        })?;
        if self.data.has("chat_handle_join")? {
            let query = "SELECT j.chat_id, h.id FROM chat_handle_join j
                         JOIN handle h ON h.ROWID = j.handle_id ORDER BY h.id";
            let mut members: BTreeMap<i64, Vec<String>> = BTreeMap::new();
            for (chat, member) in self
                .data
                .all(query, |row| Ok((number(row, 0)?, text(row, 1)?)))?
            {
                members.entry(chat).or_default().push(member);
            }
            for chat in &mut chats {
                if let Some(mut members) = members.remove(&chat.id) {
                    members.dedup();
                    chat.members = members;
                }
            }
        }
        Ok(chats)
    }

    /// From the newest to older ones.
    pub fn messages(
        &self,
        chat: i64,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Message>, ContentsError> {
        let query = format!(
            "SELECT m.ROWID, {}, h.id, m.is_from_me, m.service, m.text, {}
             FROM chat_message_join j JOIN message m ON m.ROWID = j.message_id
             LEFT JOIN handle h ON h.ROWID = m.handle_id
             WHERE j.chat_id = ?1 ORDER BY m.date DESC, m.ROWID DESC LIMIT ?2 OFFSET ?3",
            self.message_time, self.body
        );
        let whole = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let limits = (chat, whole(limit), whole(offset));
        let mut found = self.data.some(&query, limits, |row| {
            let plain = text(row, 5)?;
            let body: Option<Vec<u8>> = row.get(6)?;
            let plain = if plain.is_empty() {
                body.and_then(|body| styled_text(&body)).unwrap_or_default()
            } else {
                plain
            };
            let own = number(row, 3)? != 0;
            Ok(Message {
                id: row.get(0)?,
                at: time(row, 1)?,
                from: if own { String::new() } else { text(row, 2)? },
                own,
                service: text(row, 4)?,
                // Stands in the text where an attachment is.
                text: plain.replace('\u{fffc}', "").trim().to_owned(),
                attachments: Vec::new(),
            })
        })?;
        if self.data.has("attachment")? && self.data.has("message_attachment_join")? {
            let name = self.data.pick("attachment", "a", &["transfer_name"])?;
            let query = format!(
                "SELECT a.filename, a.mime_type, {name} FROM message_attachment_join j
                 JOIN attachment a ON a.ROWID = j.attachment_id WHERE j.message_id = ?1"
            );
            let mut rows = self.data.inner.prepare(&query)?;
            for message in &mut found {
                message.attachments = rows
                    .query_map([message.id], |row| {
                        Ok(attachment(&text(row, 0)?, text(row, 1)?, text(row, 2)?))
                    })?
                    .collect::<Result<_, _>>()?;
            }
        }
        Ok(found)
    }
}

fn attachment(file: &str, mime: String, name: String) -> Attachment {
    let path = file
        .strip_prefix("~/")
        .or_else(|| file.strip_prefix("/var/mobile/"));
    let last = file.rsplit('/').next().unwrap_or_default();
    Attachment {
        name: if name.is_empty() { last.into() } else { name },
        mime,
        path: path.map(str::to_owned),
    }
}

/// Newer versions store only styled text, in an archive of its own kind. The plain text
/// comes first in it, after the name of its class, with its length before it.
fn styled_text(body: &[u8]) -> Option<String> {
    let class = b"NSString";
    let at = body.windows(class.len()).position(|w| w == class)? + class.len();
    let after = body.get(at..)?;
    let start = after.iter().take(8).position(|&byte| byte == b'+')? + 1;
    let (&short, rest) = after.get(start..)?.split_first()?;
    let (length, rest) = match short {
        0x81 => {
            let (length, rest) = rest.split_first_chunk::<2>()?;
            (usize::from(u16::from_le_bytes(*length)), rest)
        }
        0x82 => {
            let (length, rest) = rest.split_first_chunk::<4>()?;
            (u32::from_le_bytes(*length) as usize, rest)
        }
        0..=0x7f => (usize::from(short), rest),
        _ => return None,
    };
    String::from_utf8(rest.get(..length)?.to_vec()).ok()
}

pub fn memos(contents: &Contents) -> Result<Vec<Memo>, ContentsError> {
    let data = Database::open(contents, PersonalKind::Memos, &["ZCLOUDRECORDING"])?;
    let pick = |names: &[&str]| data.pick("ZCLOUDRECORDING", "r", names);
    let query = format!(
        "SELECT {}, {}, {}, {} FROM ZCLOUDRECORDING r ORDER BY 2 DESC",
        // The first one holds the title since iOS 12, whatever its name says.
        pick(&["ZENCRYPTEDTITLE", "ZCUSTOMLABEL"])?,
        pick(&["ZDATE"])?,
        pick(&["ZDURATION"])?,
        pick(&["ZPATH"])?,
    );
    let found = data.all(&query, |row| {
        let path = text(row, 3)?;
        let name = path.rsplit('/').next().unwrap_or_default().to_owned();
        let title = text(row, 0)?;
        Ok(Memo {
            title: if title.is_empty() {
                name.clone()
            } else {
                title
            },
            at: time(row, 1)?,
            seconds: number(row, 2)?,
            domain: MEMOS.into(),
            path: format!("Recordings/{name}"),
        })
    })?;
    // Deleted ones stay in the list for a while, without a file.
    let mut there = Vec::new();
    for memo in found {
        if contents.find(&memo.domain, &memo.path)?.is_some() {
            there.push(memo);
        }
    }
    Ok(there)
}

pub fn notes(contents: &Contents) -> Result<Vec<Note>, ContentsError> {
    let needed = ["ZICCLOUDSYNCINGOBJECT", "ZICNOTEDATA"];
    let data = Database::open(contents, PersonalKind::Notes, &needed)?;
    let pick = |names: &[&str]| data.pick("ZICCLOUDSYNCINGOBJECT", "n", names);
    let folder = pick(&["ZFOLDER"])?;
    let columns = data.columns("ZICCLOUDSYNCINGOBJECT")?;
    let folder = match ["ZTITLE2", "ZTITLE"].iter().find(|c| columns.contains(**c)) {
        Some(title) => {
            format!("(SELECT f.{title} FROM ZICCLOUDSYNCINGOBJECT f WHERE f.Z_PK = {folder})")
        }
        None => "NULL".into(),
    };
    let query = format!(
        "SELECT {}, {folder}, {}, {}, d.ZDATA FROM ZICNOTEDATA d
         JOIN ZICCLOUDSYNCINGOBJECT n ON n.Z_PK = d.ZNOTE
         WHERE coalesce({}, 0) = 0 ORDER BY 3 DESC",
        pick(&["ZTITLE1", "ZTITLE"])?,
        pick(&["ZMODIFICATIONDATE1", "ZMODIFICATIONDATE"])?,
        pick(&["ZISPASSWORDPROTECTED"])?,
        pick(&["ZMARKEDFORDELETION"])?,
    );
    let mut read = 0;
    let notes = data.all(&query, |row| {
        let locked = number(row, 3)? != 0;
        let body: Option<Vec<u8>> = row.get(4)?;
        let text_of = |body: Vec<u8>| note_text(&body).filter(|_| read <= MOST);
        let plain = body.filter(|_| !locked).and_then(text_of);
        read += plain.as_ref().map_or(0, String::len);
        Ok(Note {
            title: text(row, 0)?,
            folder: text(row, 1)?,
            changed: time(row, 2)?,
            text: plain,
            locked,
        })
    })?;
    if read > MOST {
        return Err(TOO_MUCH);
    }
    Ok(notes)
}

/// A note is a packed message with the text in its field 2, 3, 2.
fn note_text(body: &[u8]) -> Option<String> {
    let mut plain = Vec::new();
    let unpacked = flate2::read::GzDecoder::new(body);
    unpacked.take(LARGEST_NOTE).read_to_end(&mut plain).ok()?;
    let text = field(field(field(&plain, 2)?, 3)?, 2)?;
    let text = String::from_utf8(text.to_vec()).ok()?;
    Some(text.replace('\u{fffc}', ""))
}

/// The first field with this number that holds bytes.
fn field(mut message: &[u8], wanted: u64) -> Option<&[u8]> {
    fn varint(message: &mut &[u8]) -> Option<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = message.split_first()?;
            *message = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(value);
            }
        }
        None
    }
    while !message.is_empty() {
        let tag = varint(&mut message)?;
        let skip = match tag & 7 {
            0 => {
                varint(&mut message)?;
                0
            }
            1 => 8,
            5 => 4,
            2 => {
                let length = usize::try_from(varint(&mut message)?).ok()?;
                if tag >> 3 == wanted {
                    return message.get(..length);
                }
                length
            }
            _ => return None,
        };
        message = message.get(skip..)?;
    }
    None
}

/// Contacts in the format that address books exchange.
pub fn vcard(contacts: &[Contact]) -> String {
    let mut text = String::new();
    for contact in contacts {
        let mut line = |name: &str, value: String| fold(&mut text, &format!("{name}:{value}"));
        let e = |text: &str| escaped(text);
        line("BEGIN", "VCARD".into());
        line("VERSION", "3.0".into());
        line("FN", e(&contact.name()));
        let (last, first, middle) = (e(&contact.last), e(&contact.first), e(&contact.middle));
        line("N", format!("{last};{first};{middle};;"));
        for (name, value) in [
            ("NICKNAME", &contact.nickname),
            ("ORG", &contact.organization),
            ("TITLE", &contact.job),
            ("NOTE", &contact.note),
        ] {
            if !value.is_empty() {
                line(name, e(value));
            }
        }
        if let Some(birthday) = &contact.birthday {
            line("BDAY", birthday.clone());
        }
        for (name, values) in [
            ("TEL", &contact.phones),
            ("EMAIL", &contact.emails),
            ("URL", &contact.urls),
        ] {
            for value in values {
                line(&typed(name, &value.label), e(&value.value));
            }
        }
        for a in &contact.addresses {
            let parts = [&a.street, &a.city, &a.state, &a.zip, &a.country].map(|s| e(s));
            line(&typed("ADR", &a.label), format!(";;{}", parts.join(";")));
        }
        line("END", "VCARD".into());
    }
    text
}

fn typed(name: &str, label: &str) -> String {
    let kind = match label.to_lowercase().as_str() {
        "mobile" | "iphone" => "CELL",
        "home" => "HOME",
        "work" => "WORK",
        "main" => "MAIN",
        _ => return name.into(),
    };
    format!("{name};TYPE={kind}")
}

/// Events in the format that calendars exchange.
pub fn icalendar(events: &[Event]) -> String {
    let mut text = String::new();
    let mut line = |value: &str| fold(&mut text, value);
    line("BEGIN:VCALENDAR");
    line("VERSION:2.0");
    line(&format!("PRODID:-//{0}//{0}//EN", crate::product::NAME));
    // Only what repeats needs a zone, because its hour stays the same all year.
    let zone_of = |event: &Event| -> Option<Tz> {
        let zone = event.zone.as_ref().filter(|_| !event.all_day)?;
        event.repeats.as_ref()?;
        zone.parse().ok()
    };
    let mut zones: BTreeMap<&str, (Tz, i64)> = BTreeMap::new();
    for event in events {
        if let Some(zone) = zone_of(event) {
            let first = zones.entry(zone.name()).or_insert((zone, event.start));
            first.1 = first.1.min(event.start);
        }
    }
    for (zone, first) in zones.into_values() {
        time_zone(&mut line, zone, first);
    }
    for event in events {
        let at = |at: i64| DateTime::from_timestamp_millis(at).unwrap_or_default();
        let moment = |time: i64| at(time).format("%Y%m%dT%H%M%SZ").to_string();
        let zone = zone_of(event);
        let is_floating = event.zone.as_deref() == Some("_float");
        // With what belongs between the name and the value.
        let placed = |time: i64| match zone {
            Some(zone) => {
                let there = at(time).with_timezone(&zone).format("%Y%m%dT%H%M%S");
                format!(";TZID={}:{there}", zone.name())
            }
            None if is_floating => format!(":{}", moment(time).trim_end_matches('Z')),
            None => format!(":{}", moment(time)),
        };
        line("BEGIN:VEVENT");
        line(&format!("UID:{}", escaped(&event.id)));
        line(&format!("DTSTAMP:{}", moment(event.start)));
        if event.all_day {
            let first = at(event.start).date_naive();
            line(&format!("DTSTART;VALUE=DATE:{}", first.format("%Y%m%d")));
            // The end is the day after the last one.
            let last = after_last(first, at(event.end));
            line(&format!("DTEND;VALUE=DATE:{}", last.format("%Y%m%d")));
        } else {
            line(&format!("DTSTART{}", placed(event.start)));
            line(&format!("DTEND{}", placed(event.end.max(event.start))));
        }
        for (name, value) in [
            ("SUMMARY", &event.title),
            ("LOCATION", &event.place),
            ("DESCRIPTION", &event.note),
            ("CATEGORIES", &event.calendar),
        ] {
            if !value.is_empty() {
                line(&format!("{name}:{}", escaped(value)));
            }
        }
        if let Some(rule) = &event.repeats {
            line(&format!("RRULE:{rule}"));
        }
        if event.irregular {
            line("COMMENT:This event repeats in the original calendar.");
        }
        line("END:VEVENT");
    }
    line("END:VCALENDAR");
    text
}

/// Says when the clocks of a zone change, from a year before the first event on.
fn time_zone(line: &mut dyn FnMut(&str), zone: Tz, first: i64) {
    let offset = |at: DateTime<Utc>| at.with_timezone(&zone).offset().fix().local_minus_utc();
    let text = |seconds: i32| {
        let (sign, seconds) = if seconds < 0 {
            ('-', -seconds)
        } else {
            ('+', seconds)
        };
        format!("{sign}{:02}{:02}", seconds / 3600, seconds / 60 % 60)
    };
    let year = DateTime::from_timestamp_millis(first).map_or(1970, |at| at.year());
    // Rules for years far away are only guesses, and their number has to end.
    let year = year.clamp(1901, 2036);
    let from = NaiveDate::from_ymd_opt(year - 1, 1, 1).unwrap_or_default();
    let mut at = from.and_time(NaiveTime::MIN).and_utc();
    line("BEGIN:VTIMEZONE");
    line(&format!("TZID:{}", zone.name()));
    let mut change = |before: i32, after: i32, at: DateTime<Utc>| {
        let kind = if after > before {
            "DAYLIGHT"
        } else {
            "STANDARD"
        };
        // In the time that was valid until then.
        let local = at.naive_utc() + TimeDelta::seconds(before.into());
        line(&format!("BEGIN:{kind}"));
        line(&format!("DTSTART:{}", local.format("%Y%m%dT%H%M%S")));
        line(&format!("TZOFFSETFROM:{}", text(before)));
        line(&format!("TZOFFSETTO:{}", text(after)));
        line(&format!("END:{kind}"));
    };
    let start = offset(at);
    change(start, start, at);
    while at.year() < 2038 {
        let next = at + TimeDelta::days(1);
        let (before, after) = (offset(at), offset(next));
        if before != after {
            let (mut low, mut high) = (0, 24 * 60);
            while high - low > 1 {
                let middle = (low + high) / 2;
                match offset(at + TimeDelta::minutes(middle)) == before {
                    true => low = middle,
                    false => high = middle,
                }
            }
            change(before, after, at + TimeDelta::minutes(high));
        }
        at = next;
    }
    line("END:VTIMEZONE");
}

fn after_last(first: NaiveDate, end: DateTime<Utc>) -> NaiveDate {
    // Stored as the last second of the last day, or as the midnight after it.
    let end = (end - chrono::Duration::seconds(1)).date_naive().max(first);
    end.succ_opt().unwrap_or(end)
}

fn escaped(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for c in text.replace("\r\n", "\n").chars() {
        match c {
            '\\' | ';' | ',' => safe.extend(['\\', c]),
            '\n' | '\r' => safe.push_str("\\n"),
            c if c.is_control() => {}
            c => safe.push(c),
        }
    }
    safe
}

/// Lines of these formats have at most 75 bytes, and go on after a space.
fn fold(text: &mut String, line: &str) {
    let mut length = 0;
    for c in line.chars() {
        if length + c.len_utf8() > 75 {
            text.push_str("\r\n ");
            length = 1;
        }
        text.push(c);
        length += c.len_utf8();
    }
    text.push_str("\r\n");
}

/// A table for spreadsheets.
pub fn csv(rows: impl IntoIterator<Item = Vec<String>>) -> String {
    let mut text = String::new();
    for row in rows {
        let cells: Vec<String> = row.iter().map(|cell| cell_of(cell)).collect();
        text += &cells.join(",");
        text += "\r\n";
    }
    text
}

fn cell_of(cell: &str) -> String {
    // A spreadsheet would run these as a formula, and the text comes from other people. A
    // phone number stays as it is.
    let is_number = |c: char| c.is_ascii_digit() || " +-()./".contains(c);
    let runs = cell.starts_with(['=', '+', '-', '@', '\t', '\r']) && !cell.chars().all(is_number);
    let cell = if runs {
        format!("'{cell}")
    } else {
        cell.into()
    };
    if cell.contains([',', ';', '\t', '"', '\n', '\r']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell
    }
}

fn cells<const N: usize>(row: [&str; N]) -> Vec<String> {
    row.map(str::to_owned).into()
}

fn date(at: i64) -> String {
    let time = DateTime::from_timestamp_millis(at).filter(|_| at != 0);
    time.map_or_else(String::new, |time| {
        time.to_rfc3339_opts(SecondsFormat::Secs, true)
    })
}

pub fn contacts_csv(contacts: &[Contact]) -> String {
    let header = cells([
        "First name",
        "Middle name",
        "Last name",
        "Nickname",
        "Organization",
        "Job title",
        "Birthday",
        "Phones",
        "Emails",
        "Websites",
        "Addresses",
        "Note",
    ]);
    let list = |values: &[Labelled]| {
        let values = values.iter().map(|v| v.value.as_str());
        values.collect::<Vec<_>>().join("; ")
    };
    csv(std::iter::once(header).chain(contacts.iter().map(|c| {
        let addresses = c.addresses.iter().map(|a| {
            let parts = [&a.street, &a.zip, &a.city, &a.state, &a.country];
            let parts = parts.into_iter().filter(|part| !part.is_empty());
            parts
                .map(|p| p.replace('\n', ", "))
                .collect::<Vec<_>>()
                .join(", ")
        });
        let addresses = addresses.collect::<Vec<_>>().join("; ");
        cells([
            &c.first,
            &c.middle,
            &c.last,
            &c.nickname,
            &c.organization,
            &c.job,
            c.birthday.as_deref().unwrap_or_default(),
            &list(&c.phones),
            &list(&c.emails),
            &list(&c.urls),
            &addresses,
            &c.note,
        ])
    })))
}

pub fn calls_csv(calls: &[Call]) -> String {
    let header = cells([
        "Time",
        "Number",
        "Name",
        "Direction",
        "Answered",
        "Seconds",
        "Service",
    ]);
    csv(std::iter::once(header).chain(calls.iter().map(|c| {
        cells([
            &date(c.at),
            &c.number,
            &c.name,
            if c.outgoing { "outgoing" } else { "incoming" },
            if c.answered { "yes" } else { "no" },
            &c.seconds.to_string(),
            &c.service,
        ])
    })))
}

pub fn messages_csv(messages: &[Message]) -> String {
    let header = cells(["Time", "From", "Service", "Text", "Attachments"]);
    csv(std::iter::once(header).chain(messages.iter().map(|m| {
        let names: Vec<_> = m.attachments.iter().map(|a| a.name.as_str()).collect();
        let from = if m.own { "me" } else { &m.from };
        cells([&date(m.at), from, &m.service, &m.text, &names.join("; ")])
    })))
}

/// Backups with made-up personal data.
#[cfg(any(test, feature = "fixture"))]
pub mod fixture {
    use std::io::Write;

    use super::*;
    use crate::contents::fixture::database;

    fn hex(data: &[u8]) -> String {
        data.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn message(number: u8, inner: &[u8]) -> Vec<u8> {
        let mut text = vec![number << 3 | 2];
        let mut length = inner.len();
        while length > 0x7f {
            text.push(length as u8 & 0x7f | 0x80);
            length >>= 7;
        }
        text.push(length as u8);
        [text, inner.to_vec()].concat()
    }

    fn note(text: &str) -> String {
        let inner = message(
            2,
            &[vec![8, 0], message(3, &message(2, text.as_bytes()))].concat(),
        );
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packed.write_all(&inner).unwrap();
        hex(&packed.finish().unwrap())
    }

    pub(super) fn styled(text: &str) -> Vec<u8> {
        let length = match text.len() {
            short @ ..=0x7f => vec![short as u8],
            long => [vec![0x81], (long as u16).to_le_bytes().to_vec()].concat(),
        };
        let start =
            b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x08NSString\x01\x94\x84\x01+";
        [
            start.to_vec(),
            length,
            text.as_bytes().to_vec(),
            vec![0x86, 0x84],
        ]
        .concat()
    }

    /// Something of every kind.
    pub fn files() -> Vec<(&'static str, &'static str, Vec<u8>)> {
        let contacts = database(
            "CREATE TABLE ABPerson (ROWID INTEGER PRIMARY KEY, First TEXT, Middle TEXT, Last TEXT,
                Nickname TEXT, Organization TEXT, JobTitle TEXT, Note TEXT, Birthday TEXT);
             CREATE TABLE ABMultiValue (UID INTEGER PRIMARY KEY, record_id INTEGER,
                property INTEGER, label INTEGER, value TEXT);
             CREATE TABLE ABMultiValueLabel (value TEXT);
             CREATE TABLE ABMultiValueEntry (parent_id INTEGER, key INTEGER, value TEXT);
             CREATE TABLE ABMultiValueEntryKey (value TEXT);
             INSERT INTO ABPerson VALUES
                (1, 'Ines', NULL, 'Moreau', NULL, 'Studio; Nord', 'Architect', 'Met in Lyon', '-315619200.0'),
                (2, NULL, NULL, NULL, NULL, 'Bakery Lindholm', NULL, NULL, NULL);
             INSERT INTO ABMultiValueLabel VALUES ('_$!<Mobile>!$_'), ('_$!<Home>!$_'), ('Boat');
             INSERT INTO ABMultiValue VALUES (1, 1, 3, 1, '+33 6 00 00 00 01'),
                (2, 1, 4, 2, 'ines@example.org'), (3, 1, 5, 2, NULL),
                (4, 1, 3, 3, '+33 6 00 00 00 02'), (5, 2, 3, NULL, '+46 8 000 00');
             INSERT INTO ABMultiValueEntryKey VALUES ('Street'), ('City'), ('ZIP');
             INSERT INTO ABMultiValueEntry VALUES (3, 1, '1 Quai des Exemples'), (3, 2, 'Lyon'),
                (3, 3, '69000');",
        );
        let events = database(
            "CREATE TABLE CalendarItem (summary TEXT, location_id INTEGER, description TEXT,
                start_date REAL, end_date REAL, all_day INTEGER, calendar_id INTEGER,
                entity_type INTEGER, UUID TEXT, start_tz TEXT);
             CREATE TABLE Calendar (title TEXT); CREATE TABLE Location (title TEXT);
             CREATE TABLE Recurrence (owner_id INTEGER, frequency INTEGER, interval INTEGER,
                count INTEGER, end_date REAL, specifier TEXT);
             INSERT INTO Calendar VALUES ('Family'); INSERT INTO Location VALUES ('Pier 4');
             INSERT INTO CalendarItem VALUES
                ('Boat trip', 1, 'Bring jackets, and lunch', 788004000, 788011200, 0, 1, 2, 'one', 'Europe/Paris'),
                ('Holiday', 0, NULL, 788918400, 789091199, 1, 1, 2, 'two', '_float'),
                ('Old reminder', 0, NULL, 1, 1, 0, 1, 3, 'three', NULL);
             INSERT INTO Recurrence VALUES (1, 2, 2, 5, NULL, NULL), (2, 4, 1, 0, 978307200, NULL);",
        );
        let calls = database(
            "CREATE TABLE ZCALLRECORD (ZDATE REAL, ZDURATION REAL, ZADDRESS BLOB, ZNAME TEXT,
                ZORIGINATED INTEGER, ZANSWERED INTEGER, ZSERVICE_PROVIDER TEXT);
             INSERT INTO ZCALLRECORD VALUES
                (788000000.5, 61.4, CAST('+33600000001' AS BLOB), 'Ines', 1, 1, 'com.apple.Telephony'),
                (788100000, 0, '+46800000', NULL, 0, 0, 'com.apple.FaceTime');",
        );
        let messages = database(&format!(
            "CREATE TABLE message (guid TEXT, text TEXT, attributedBody BLOB, handle_id INTEGER,
                date INTEGER, is_from_me INTEGER, service TEXT);
             CREATE TABLE handle (id TEXT);
             CREATE TABLE chat (guid TEXT, chat_identifier TEXT, display_name TEXT);
             CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
             CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
             CREATE TABLE attachment (filename TEXT, mime_type TEXT, transfer_name TEXT);
             CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
             INSERT INTO handle VALUES ('+33600000001'), ('+46800000');
             INSERT INTO chat VALUES ('a', '+33600000001', ''), ('b', 'chat77', 'Boat crew');
             INSERT INTO message VALUES
                ('m1', 'See you at the pier', NULL, 1, 788000000000000000, 0, 'iMessage'),
                ('m2', NULL, x'{}', 0, 788000060000000000, 1, 'iMessage'),
                ('m3', '\u{fffc}', NULL, 2, 788000120000000000, 0, 'SMS');
             INSERT INTO chat_message_join VALUES (1, 1), (1, 2), (2, 3);
             INSERT INTO chat_handle_join VALUES (1, 1), (2, 1), (2, 2);
             INSERT INTO attachment VALUES
                ('~/Library/SMS/Attachments/aa/pier.jpg', 'image/jpeg', 'pier.jpg');
             INSERT INTO message_attachment_join VALUES (3, 1);",
            hex(&styled("I bring the jackets ⛵"))
        ));
        let memos = database(
            "CREATE TABLE ZCLOUDRECORDING (ZENCRYPTEDTITLE TEXT, ZDATE REAL, ZDURATION REAL, ZPATH TEXT);
             INSERT INTO ZCLOUDRECORDING VALUES ('Waves', 788000000, 12.7, '20251220 waves.m4a'),
                ('Gone', 788000000, 3, 'gone.m4a');",
        );
        let notes = database(&format!(
            "CREATE TABLE ZICCLOUDSYNCINGOBJECT (Z_PK INTEGER PRIMARY KEY, ZTITLE1 TEXT,
                ZTITLE2 TEXT, ZFOLDER INTEGER, ZMODIFICATIONDATE1 REAL,
                ZISPASSWORDPROTECTED INTEGER, ZMARKEDFORDELETION INTEGER);
             CREATE TABLE ZICNOTEDATA (ZNOTE INTEGER, ZDATA BLOB);
             INSERT INTO ZICCLOUDSYNCINGOBJECT VALUES (1, NULL, 'Trips', NULL, NULL, 0, 0),
                (2, 'Packing', NULL, 1, 788000000, 0, 0), (3, 'Secret', NULL, 1, 787000000, 1, 0),
                (4, 'Thrown away', NULL, 1, 786000000, 0, 1);
             INSERT INTO ZICNOTEDATA VALUES (2, x'{}'), (3, x'00ff'), (4, x'00');",
            note("Packing\nJackets\nLunch for four")
        ));
        let files = [contacts, events, calls, messages, memos, notes];
        let mut all: Vec<_> = PersonalKind::ALL
            .into_iter()
            .zip(files)
            .map(|(kind, file)| (kind.database().0, kind.database().1, file))
            .collect();
        all.push((MEMOS, "Recordings/20251220 waves.m4a", b"sound".to_vec()));
        let picture = "Library/SMS/Attachments/aa/pier.jpg";
        all.push((ATTACHMENTS, picture, b"picture".to_vec()));
        all.push((
            "AppDomain-org.example.notes",
            "Documents/list.txt",
            b"milk".to_vec(),
        ));
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contents::fixture::{database, write};

    fn opened(files: &[(&str, &str, Vec<u8>)]) -> (tempfile::TempDir, Contents) {
        let at = tempfile::tempdir().unwrap();
        write(at.path(), files, Some("secret"));
        let contents = Contents::open(at.path(), Some("secret")).unwrap();
        (at, contents)
    }

    #[test]
    fn every_kind_is_read() {
        let (_at, contents) = opened(&fixture::files());
        assert_eq!(kinds(&contents).unwrap(), PersonalKind::ALL);

        let people = contacts(&contents).unwrap();
        assert_eq!(people[0].name(), "Bakery Lindholm");
        let ines = &people[1];
        assert_eq!(ines.birthday.as_deref(), Some("1991-01-01"));
        assert_eq!(ines.phones[0].label, "Mobile");
        assert_eq!(ines.phones[1].label, "Boat");
        assert_eq!(ines.addresses[0].city, "Lyon");

        let events = events(&contents).unwrap();
        assert_eq!(events.len(), 2, "reminders are left out");
        assert_eq!(events[0].place, "Pier 4");
        assert_eq!(
            events[0].repeats.as_deref(),
            Some("FREQ=WEEKLY;INTERVAL=2;COUNT=5")
        );

        let calls = calls(&contents).unwrap();
        assert_eq!((calls[0].answered, calls[1].seconds), (false, 61));
        assert_eq!(calls[1].number, "+33600000001");
        assert_eq!(calls[1].at, (788_000_000 + EPOCH) * 1000 + 500);

        let messages = Messages::open(&contents).unwrap();
        let chats = messages.chats().unwrap();
        assert_eq!(
            (chats[0].name.as_str(), chats[0].members.len()),
            ("Boat crew", 2)
        );
        let one = messages.messages(chats[1].id, 0, 10).unwrap();
        assert_eq!(one[0].text, "I bring the jackets ⛵");
        assert!(one[0].own && one[0].from.is_empty());
        assert_eq!(one[1].from, "+33600000001");
        assert_eq!(messages.messages(chats[1].id, 1, 1).unwrap(), one[1..]);
        let crew = messages.messages(chats[0].id, 0, 10).unwrap();
        assert_eq!(crew[0].text, "");
        let picture = &crew[0].attachments[0];
        let stored = contents
            .find(ATTACHMENTS, picture.path.as_ref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(contents.read(&stored).unwrap(), b"picture");

        let memos = memos(&contents).unwrap();
        assert_eq!((memos.len(), memos[0].title.as_str()), (1, "Waves"));

        let notes = notes(&contents).unwrap();
        assert_eq!(notes.len(), 2, "deleted notes are left out");
        assert_eq!(notes[0].folder, "Trips");
        assert_eq!(
            notes[0].text.as_deref(),
            Some("Packing\nJackets\nLunch for four")
        );
        assert!(notes[1].locked && notes[1].text.is_none());
    }

    #[test]
    fn exports_keep_their_shape_whatever_the_text_is() {
        let (_at, contents) = opened(&fixture::files());
        let card = vcard(&contacts(&contents).unwrap());
        assert_eq!(card.matches("BEGIN:VCARD\r\n").count(), 2);
        assert!(card.contains("N:Moreau;Ines;;;\r\n"));
        assert!(card.contains("ORG:Studio\\; Nord\r\n"));
        assert!(card.contains("TEL;TYPE=CELL:+33 6 00 00 00 01\r\n"));
        assert!(card.contains("ADR;TYPE=HOME:;;1 Quai des Exemples;Lyon;;69000;\r\n"));

        let calendar = icalendar(&events(&contents).unwrap());
        assert!(calendar.contains("DESCRIPTION:Bring jackets\\, and lunch\r\n"));
        assert!(calendar.contains("RRULE:FREQ=WEEKLY;INTERVAL=2;COUNT=5\r\n"));
        // Two days, and the end is the day after.
        assert!(calendar.contains("DTSTART;VALUE=DATE:20260101\r\nDTEND;VALUE=DATE:20260103\r\n"));

        // The hour stays when the clocks change: 11 in winter is one hour from UTC.
        assert!(
            calendar.contains("DTSTART;TZID=Europe/Paris:20251221T110000\r\n"),
            "{calendar}"
        );
        assert!(calendar.contains(
            "BEGIN:DAYLIGHT\r\nDTSTART:20260329T020000\r\nTZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\n"
        ));
        assert!(calendar.contains("RRULE:FREQ=YEARLY;UNTIL=20320102\r\n"));

        let long = Contact {
            first: "ü".repeat(100),
            note: "one\r\nEND:VCARD\nBEGIN:VCARD".into(),
            ..Contact::default()
        };
        let card = vcard(&[long]);
        assert!(card.split("\r\n").all(|line| line.len() <= 75));
        assert_eq!(
            card.split("\r\n")
                .filter(|line| *line == "END:VCARD")
                .count(),
            1
        );

        let table = csv([cells([
            "=1+1",
            "+46 8 000",
            "say \"hi\", you",
            "@x",
            "a;=2",
        ])]);
        assert_eq!(
            table,
            "'=1+1,+46 8 000,\"say \"\"hi\"\", you\",'@x,\"a;=2\"\r\n"
        );
        assert!(calls_csv(&calls(&contents).unwrap()).contains("outgoing,yes,61"));
    }

    #[test]
    fn unknown_versions_are_told_and_missing_columns_are_empty() {
        let (domain, path) = PersonalKind::Contacts.database();
        let (_at, contents) = opened(&[(domain, path, database("CREATE TABLE Other (a)"))]);
        assert!(matches!(
            contacts(&contents),
            Err(ContentsError::Damaged(_))
        ));
        assert!(matches!(notes(&contents), Err(ContentsError::Missing(_))));
        assert!(matches!(calls(&contents), Err(ContentsError::Missing(_))));
        let at = tempfile::tempdir().unwrap();
        write(at.path(), &[], None);
        let plain = Contents::open(at.path(), None).unwrap();
        assert!(matches!(calls(&plain), Err(ContentsError::OnlyEncrypted)));
        let small = "CREATE TABLE ABPerson (First TEXT); INSERT INTO ABPerson VALUES ('Ada');
                     CREATE TABLE ABMultiValue (UID INTEGER, record_id INTEGER, property INTEGER,
                        label INTEGER, value TEXT)";
        let (_at, contents) = opened(&[(domain, path, database(small))]);
        assert_eq!(contacts(&contents).unwrap()[0].name(), "Ada");
    }

    #[test]
    fn text_of_messages_and_notes_never_panics() {
        for text in ["", "short", &"long ".repeat(100)] {
            let body = fixture::styled(text);
            assert_eq!(styled_text(&body).as_deref(), Some(text));
            for end in 0..body.len() - 2 {
                let _ = styled_text(&body[..end]);
            }
        }
        for bytes in [&b""[..], &[0x12, 0xff], &[0xff; 12], &[0x12, 0x05, 1], &[7]] {
            assert_eq!(field(bytes, 2), None);
        }
        assert_eq!(
            field(&[0x09, 1, 2, 3, 4, 5, 6, 7, 8, 0x12, 1, 9], 2),
            Some(&[9][..])
        );
    }
}
