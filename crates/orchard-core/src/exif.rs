//! A small, bounded reader and writer for the few things a JPEG export needs:
//! the orientation, the dates and what may be kept of the camera data.
//!
//! Every offset and count is checked against the length of the block before it is used,
//! and only listed tags are copied, so hostile files cannot make this allocate much or
//! carry places, serial numbers, thumbnails or free text over.

use std::borrow::Cow;
use std::ops::Range;

const MAX_ENTRIES: usize = 512;
const MAX_VALUE: usize = 1024;
const ORIENTATION: u16 = 0x0112;
const EXIF_POINTER: u16 = 0x8769;
const DATE_ORIGINAL: u16 = 0x9003;

/// What of the camera data goes into a new block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    Orientation,
    /// The capture date and what is needed to read it.
    Date,
    /// Camera and exposure data, but nothing about places, people, serial numbers or text.
    Camera,
}

impl Keep {
    fn allows(self, in_exif_folder: bool, tag: u16) -> bool {
        let first = [
            0x010F,
            0x0110,
            ORIENTATION,
            0x011A,
            0x011B,
            0x0128,
            0x0131,
            0x0132,
            0x0213,
        ];
        let second = [
            0x829A,
            0x829D,
            0x8822,
            0x8827,
            0x9000,
            DATE_ORIGINAL,
            0x9004,
            0x9010,
            0x9011,
            0x9012,
            0x9101,
            0x9201,
            0x9202,
            0x9203,
            0x9204,
            0x9205,
            0x9207,
            0x9208,
            0x9209,
            0x920A,
            0x9290,
            0x9291,
            0x9292,
            0xA000,
            0xA001,
            0xA002,
            0xA003,
            0xA217,
            0xA401,
            0xA402,
            0xA403,
            0xA404,
            0xA405,
            0xA406,
            0xA432,
            0xA433,
            0xA434,
        ];
        match self {
            Self::Orientation => !in_exif_folder && tag == ORIENTATION,
            Self::Date if in_exif_folder => [0x9000, DATE_ORIGINAL, 0x9011].contains(&tag),
            // Where some raw files have it.
            Self::Date => tag == DATE_ORIGINAL,
            Self::Camera if in_exif_folder => second.contains(&tag),
            Self::Camera => first.contains(&tag),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    /// As it is in the file, in the byte order of the block.
    data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Exif {
    little: bool,
    first: Vec<Entry>,
    second: Vec<Entry>,
}

struct Block<'a> {
    bytes: &'a [u8],
    little: bool,
}

impl Block<'_> {
    fn u16(&self, at: usize) -> Option<u16> {
        let b: [u8; 2] = self.bytes.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let b: [u8; 4] = self.bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    /// The wanted entries of one folder, and where its Exif folder is.
    fn folder(&self, at: usize, keep: Keep, exif: bool) -> Option<(Vec<Entry>, Option<usize>)> {
        let count = usize::from(self.u16(at)?);
        // The table must lie inside the block, whatever the count says.
        if count > MAX_ENTRIES || at.checked_add(2 + count * 12)? > self.bytes.len() {
            return None;
        }
        let (mut entries, mut pointer) = (Vec::new(), None);
        for index in 0..count {
            let at = at + 2 + index * 12;
            let (tag, kind, number) = (self.u16(at)?, self.u16(at + 2)?, self.u32(at + 4)?);
            if tag == EXIF_POINTER && !exif {
                pointer = Some(usize::try_from(self.u32(at + 8)?).ok()?);
            }
            // A tag that comes twice is damage, and many of them would not fit a segment.
            if !keep.allows(exif, tag) || entries.iter().any(|e: &Entry| e.tag == tag) {
                continue;
            }
            let unit = match kind {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 => 4,
                5 | 10 | 12 => 8,
                _ => return None,
            };
            let size = usize::try_from(number).ok()?.checked_mul(unit)?;
            if size > MAX_VALUE {
                return None;
            }
            let data = if size <= 4 {
                self.bytes.get(at + 8..at + 8 + size)?
            } else {
                let start = usize::try_from(self.u32(at + 8)?).ok()?;
                self.bytes.get(start..start.checked_add(size)?)?
            };
            entries.push(Entry {
                tag,
                kind,
                count: number,
                data: data.to_vec(),
            });
        }
        Some((entries, pointer))
    }
}

impl Exif {
    /// Reads a TIFF block. `None` means that it is damaged.
    pub fn parse(bytes: &[u8], keep: Keep) -> Option<Self> {
        let little = match bytes.get(..4)? {
            b"II*\0" => true,
            b"MM\0*" => false,
            _ => return None,
        };
        let block = Block { bytes, little };
        let (mut first, pointer) =
            block.folder(usize::try_from(block.u32(4)?).ok()?, keep, false)?;
        let mut second = match pointer {
            Some(at) if keep != Keep::Orientation => block.folder(at, keep, true)?.0,
            _ => Vec::new(),
        };
        if keep == Keep::Date {
            let known = second.iter().any(|e| e.tag == DATE_ORIGINAL);
            second.extend(first.drain(..).filter(|_| !known));
        }
        Some(Self {
            little,
            first,
            second,
        })
    }

    #[cfg(test)]
    pub fn orientation(&self) -> Option<u16> {
        let entry = self.first.iter().find(|e| e.tag == ORIENTATION)?;
        let value = entry.data.get(..2)?;
        let value = if self.little {
            u16::from_le_bytes([value[0], value[1]])
        } else {
            u16::from_be_bytes([value[0], value[1]])
        };
        (1..=8).contains(&value).then_some(value)
    }

    /// `2024:05:06 07:08:09`, as text.
    pub fn date_original(&self) -> Option<String> {
        let entry = self
            .second
            .iter()
            .find(|e| e.tag == DATE_ORIGINAL && e.kind == 2)?;
        let text = entry.data.split(|b| *b == 0).next()?;
        Some(String::from_utf8_lossy(text).into_owned())
    }

    /// Says that the picture is upright, as it is once it is decoded.
    pub fn upright(&mut self) {
        self.first.retain(|e| e.tag != ORIENTATION);
        let one = if self.little { [1, 0] } else { [0, 1] };
        self.first.push(Entry {
            tag: ORIENTATION,
            kind: 3,
            count: 1,
            data: one.to_vec(),
        });
    }

    /// Nothing known yet, in the byte order that is used for what is added.
    pub fn empty() -> Self {
        Self {
            little: false,
            first: Vec::new(),
            second: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.first.is_empty() && self.second.is_empty()
    }

    /// The contents of an APP1 segment, starting with `Exif`.
    pub fn app1(&self) -> Vec<u8> {
        let mut first: Vec<&Entry> = self.first.iter().collect();
        let mut second: Vec<&Entry> = self.second.iter().collect();
        first.sort_by_key(|e| e.tag);
        second.sort_by_key(|e| e.tag);
        let has_second = !second.is_empty();
        let table = |count: usize| 2 + count * 12 + 4;
        let first_len = table(first.len() + usize::from(has_second));
        let second_at = 8 + first_len;
        let mut data_at = second_at + if has_second { table(second.len()) } else { 0 };
        let put16 = |v: u16| {
            if self.little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let put32 = |v: u32| {
            if self.little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let mut tiff = if self.little {
            b"II*\0".to_vec()
        } else {
            b"MM\0*".to_vec()
        };
        tiff.extend(put32(8));
        let mut data = Vec::new();
        let mut write = |tiff: &mut Vec<u8>, entries: &[&Entry], pointer: Option<usize>| {
            let mut rows: Vec<(u16, u16, u32, [u8; 4])> = Vec::new();
            for e in entries {
                let mut value = [0; 4];
                if e.data.len() <= 4 {
                    value[..e.data.len()].copy_from_slice(&e.data);
                } else {
                    value = put32(data_at as u32);
                    data.extend(&e.data);
                    // Values start on even offsets.
                    if e.data.len() % 2 == 1 {
                        data.push(0);
                    }
                    data_at += e.data.len() + e.data.len() % 2;
                }
                rows.push((e.tag, e.kind, e.count, value));
            }
            if let Some(at) = pointer {
                rows.push((EXIF_POINTER, 4, 1, put32(at as u32)));
                rows.sort_by_key(|r| r.0);
            }
            tiff.extend(put16(rows.len() as u16));
            for (tag, kind, count, value) in rows {
                tiff.extend(put16(tag));
                tiff.extend(put16(kind));
                tiff.extend(put32(count));
                tiff.extend(value);
            }
            tiff.extend([0; 4]);
        };
        write(&mut tiff, &first, has_second.then_some(second_at));
        if has_second {
            write(&mut tiff, &second, None);
        }
        tiff.extend(data);
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend(tiff);
        app1
    }
}

/// The parts of a JPEG file that may go into a new one, and its EXIF block.
#[derive(Default)]
pub(crate) struct Jpeg<'a> {
    /// The TIFF block of the first EXIF segment.
    pub exif: Option<&'a [u8]>,
    app0: Option<Vec<u8>>,
    rest: Vec<Cow<'a, [u8]>>,
}

/// Walks the file and keeps only the segments that the picture needs: the JFIF and
/// Adobe markers, the color profile, the tables, the frame and the scans. What comes
/// after the end of the picture, such as a video or a second picture, is left out.
pub(crate) fn split(file: &[u8]) -> Result<Jpeg<'_>, &'static str> {
    let mut jpeg = Jpeg::default();
    walk(file, &mut jpeg).map(|()| jpeg)
}

fn walk<'a>(file: &'a [u8], jpeg: &mut Jpeg<'a>) -> Result<(), &'static str> {
    const TRUNCATED: &str = "the JPEG file is cut off";
    if file.get(..2) != Some(&[0xff, 0xd8]) {
        return Err("this is not a JPEG file");
    }
    let (mut at, mut frames, mut scans) = (2, 0, 0);
    loop {
        // Fill bytes may come before a marker.
        while file.get(at) == Some(&0xff) && file.get(at + 1) == Some(&0xff) {
            at += 1;
        }
        let (Some(0xff), Some(&marker)) = (file.get(at), file.get(at + 1)) else {
            return Err(TRUNCATED);
        };
        if marker == 0xd9 {
            return if frames > 0 && scans > 0 {
                Ok(())
            } else {
                Err("the JPEG has no picture")
            };
        }
        if marker == 0 || marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            return Err("the JPEG file is not in order");
        }
        let length = usize::from(u16::from_be_bytes([
            *file.get(at + 2).ok_or(TRUNCATED)?,
            *file.get(at + 3).ok_or(TRUNCATED)?,
        ]));
        let end = at + 2 + length;
        let (payload, segment) = match file.get(at + 4..end).zip(file.get(at..end)) {
            Some(both) if length >= 2 => both,
            _ => return Err(TRUNCATED),
        };
        at = end;
        match marker {
            0xe0 if payload.starts_with(b"JFIF\0") && jpeg.app0.is_none() => {
                // Without the small picture that may follow, which can show what was cut away.
                jpeg.app0 = payload
                    .get(..12)
                    .map(|start| [&[0xff, 0xe0, 0, 16], start, &[0, 0]].concat());
            }
            0xee if payload.starts_with(b"Adobe") => jpeg.rest.push(match payload.get(..12) {
                Some(start) => [&[0xff, 0xee, 0, 14], start].concat().into(),
                None => segment.into(),
            }),
            0xe2 if payload.starts_with(b"ICC_PROFILE\0") => jpeg.rest.push(segment.into()),
            0xe1 if payload.starts_with(b"Exif\0\0") => {
                jpeg.exif = jpeg.exif.or(Some(&payload[6..]));
            }
            // Frames of every kind, tables, restart interval, number of lines.
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                frames += 1;
                jpeg.rest.push(segment.into());
            }
            0xc4 | 0xcc | 0xdb | 0xdc | 0xdd => jpeg.rest.push(segment.into()),
            0xda => {
                let start = end - length - 2;
                let mut i = end;
                // The picture data goes on until a marker that is not a stuffed byte or a restart.
                loop {
                    match (file.get(i), file.get(i + 1)) {
                        (Some(0xff), Some(0x00 | 0xd0..=0xd7)) => i += 2,
                        (Some(0xff), Some(0xff)) => i += 1,
                        (Some(0xff), Some(_)) => break,
                        (Some(_), _) => i += 1,
                        (None, _) => return Err(TRUNCATED),
                    }
                }
                jpeg.rest.push(file[start..i].into());
                scans += 1;
                at = i;
            }
            _ => {}
        }
    }
}

impl Jpeg<'_> {
    /// The new file: the picture, and the given EXIF segment contents right after the JFIF marker.
    pub fn write(&self, app1: Option<&[u8]>) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8];
        out.extend(self.app0.iter().flatten());
        if let Some(app1) = app1 {
            out.extend([0xff, 0xe1]);
            out.extend(((app1.len() + 2) as u16).to_be_bytes());
            out.extend(app1);
        }
        out.extend(self.rest.iter().flat_map(|part| part.iter()));
        out.extend([0xff, 0xd9]);
        out
    }
}

/// Whether a phone stored a second layer with the brightness of an HDR picture.
pub(crate) fn has_gain_map(file: &[u8]) -> bool {
    [&b"hdrgainmap"[..], b"ns.adobe.com/hdr-gain-map"]
        .iter()
        .any(|name| file.windows(name.len()).any(|w| w == *name))
}

/// Finds an EXIF block with a capture date in a file that is not a JPEG, such as HEIC,
/// where it is an item of the container. Looks at the start of the file only.
pub(crate) fn find_date(file: &[u8]) -> Option<Exif> {
    let ranges = file
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"II*\0" || *w == b"MM\0*")
        .map(|(at, _)| at..file.len().min(at + (1 << 20)))
        .take(16);
    let ranges: Vec<Range<usize>> = ranges.collect();
    ranges
        .into_iter()
        .filter_map(|range| Exif::parse(&file[range], Keep::Date))
        .find(|exif| exif.date_original().is_some())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    type Row<'a> = (u16, u16, u32, &'a [u8]);

    /// A big-endian block with a first folder, an Exif folder, a GPS folder and a thumbnail folder.
    pub(crate) fn tiff(first: &[Row], exif: &[Row], gps: &[Row], thumbnail: &[u8]) -> Vec<u8> {
        let size = |rows: usize| 2 + rows * 12 + 4;
        let first_at = 8;
        let exif_at = first_at + size(first.len() + 2);
        let gps_at = exif_at + size(exif.len());
        let next_at = gps_at + size(gps.len());
        let mut data_at = next_at + size(2);
        let mut data: Vec<u8> = Vec::new();
        let mut block = b"MM\0*\0\0\0\x08".to_vec();
        let mut folder =
            |rows: Vec<Row>, next: usize, extra: &[(u16, usize)], data_at: &mut usize| {
                let mut rows: Vec<(u16, u16, u32, Vec<u8>)> =
                    rows.iter().map(|r| (r.0, r.1, r.2, r.3.to_vec())).collect();
                for (tag, at) in extra {
                    rows.push((*tag, 4, 1, (*at as u32).to_be_bytes().to_vec()));
                }
                rows.sort_by_key(|r| r.0);
                block.extend((rows.len() as u16).to_be_bytes());
                for (tag, kind, count, bytes) in rows {
                    block.extend(tag.to_be_bytes());
                    block.extend(kind.to_be_bytes());
                    block.extend(count.to_be_bytes());
                    if bytes.len() <= 4 {
                        block.extend(&bytes);
                        block.extend(vec![0; 4 - bytes.len()]);
                    } else {
                        block.extend((*data_at as u32).to_be_bytes());
                        data.extend(&bytes);
                        *data_at += bytes.len();
                    }
                }
                block.extend((next as u32).to_be_bytes());
            };
        folder(
            first.to_vec(),
            next_at,
            &[(EXIF_POINTER, exif_at), (0x8825, gps_at)],
            &mut data_at,
        );
        folder(exif.to_vec(), 0, &[], &mut data_at);
        folder(gps.to_vec(), 0, &[], &mut data_at);
        let thumb_at = (data_at as u32).to_be_bytes();
        let length = (thumbnail.len() as u32).to_be_bytes();
        let rows: Vec<Row> = vec![(0x0201, 4, 1, &thumb_at), (0x0202, 4, 1, &length)];
        // The offset is only known now, so this folder takes its data last.
        folder(rows, 0, &[], &mut data_at);
        block.extend(data);
        block.extend(thumbnail);
        block
    }

    #[test]
    fn only_listed_tags_are_taken_and_the_rest_is_gone() {
        let block = tiff(
            &[
                (0x010F, 2, 8, b"Orchard\0"),
                (ORIENTATION, 3, 1, &[0, 6]),
                (0x010E, 2, 6, b"Home!\0"),
            ],
            &[
                (DATE_ORIGINAL, 2, 20, b"2024:05:06 07:08:09\0"),
                (0x927C, 7, 12, b"SECRET-MAKER"),
                (0xA420, 2, 9, b"UNIQUE-ID\0"),
            ],
            &[(0x0001, 2, 2, b"N\0"), (0x0002, 5, 3, &[0; 24])],
            b"THUMBNAILBYTES",
        );
        let camera = Exif::parse(&block, Keep::Camera).unwrap();
        assert_eq!(
            (camera.orientation(), camera.date_original().as_deref()),
            (Some(6), Some("2024:05:06 07:08:09"))
        );
        let app1 = camera.app1();
        for secret in [&b"Home!"[..], b"SECRET", b"UNIQUE", b"THUMBNAIL"] {
            assert!(
                !app1.windows(secret.len()).any(|w| w == secret),
                "{secret:?}"
            );
        }
        assert!(app1.windows(7).any(|w| w == b"Orchard"));
        // What is written can be read again, and gives the same.
        let again = Exif::parse(&app1[6..], Keep::Camera).unwrap();
        assert_eq!(again, camera);
        let only = Exif::parse(&block, Keep::Orientation).unwrap();
        assert_eq!(
            (only.orientation(), only.date_original(), only.is_empty()),
            (Some(6), None, false)
        );
        let date = Exif::parse(&block, Keep::Date).unwrap();
        assert_eq!(
            (date.orientation(), date.date_original().as_deref()),
            (None, Some("2024:05:06 07:08:09"))
        );
        let mut up = date;
        up.upright();
        assert_eq!(
            Exif::parse(&up.app1()[6..], Keep::Camera)
                .unwrap()
                .orientation(),
            Some(1)
        );
    }

    #[test]
    fn nothing_is_read_or_allocated_outside_the_block() {
        let good = tiff(
            &[(ORIENTATION, 3, 1, &[0, 6])],
            &[(DATE_ORIGINAL, 2, 20, b"2024:05:06 07:08:09\0")],
            &[],
            b"",
        );
        for cut in 0..good.len() {
            let _ = Exif::parse(&good[..cut], Keep::Camera);
        }
        for at in 0..good.len() {
            for value in [0xff, 0x7f, 0x00] {
                let mut hostile = good.clone();
                hostile[at] = value;
                let _ = Exif::parse(&hostile, Keep::Camera);
            }
        }
        // More entries than the block holds, and values of absurd size.
        assert!(Exif::parse(b"II*\0\x08\0\0\0\xff\xff", Keep::Camera).is_none());
        let huge = b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\xff\xff\xff\xff\0\0\0\0\0\0\0\0";
        assert!(Exif::parse(huge, Keep::Orientation).is_none());
        let far = b"MM\0*\0\0\0\x08\0\x01\x01\x0f\0\x02\0\0\0\x20\x7f\xff\xff\xf0\0\0\0\0";
        assert!(Exif::parse(far, Keep::Camera).is_none());
        assert!(Exif::parse(b"MM\0*\0\0\0\x08", Keep::Camera).is_none());
        assert!(Exif::parse(b"junk", Keep::Camera).is_none());
    }

    pub(crate) const ICC: &[u8] = b"ICC_PROFILE\0\x01\x01PROFILE-BYTES...RGB ";
    pub(crate) const DATE: &str = "2024:05:06 07:08:09";

    /// The EXIF block of a phone picture with everything that must not travel.
    pub(crate) fn phone_exif(orientation: u8) -> Vec<u8> {
        tiff(
            &[
                (0x010F, 2, 8, b"Orchard\0"),
                (ORIENTATION, 3, 1, &[0, orientation]),
                (0x010E, 2, 6, b"Home!\0"),
            ],
            &[
                (DATE_ORIGINAL, 2, 20, b"2024:05:06 07:08:09\0"),
                (0x927C, 7, 12, b"SECRET-MAKER"),
                (0xA420, 2, 9, b"UNIQUE-ID\0"),
                (0x9286, 7, 12, b"USER-COMMENT"),
            ],
            &[(0x0001, 2, 2, b"N\0"), (0x0002, 5, 3, &[0; 24])],
            b"THUMBNAILBYTES",
        )
    }

    fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0xff, marker];
        out.extend((payload.len() as u16 + 2).to_be_bytes());
        out.extend(payload);
        out
    }

    /// A JPEG with a color profile, EXIF, XMP, a second picture index, an IPTC block,
    /// a comment and a video after its end, as phones write them.
    pub(crate) fn phone_jpeg(width: u32, height: u32, orientation: u8, exif: &[u8]) -> Vec<u8> {
        use image::{ImageEncoder, Rgb, RgbImage};
        let picture = RgbImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                Rgb([250, 0, 0])
            } else {
                Rgb([0, 0, 250])
            }
        });
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut bytes);
        encoder.set_icc_profile(ICC[12 + 2..].to_vec()).unwrap();
        encoder
            .write_image(&picture, width, height, image::ExtendedColorType::Rgb8)
            .unwrap();
        let _ = orientation;
        let mut extra = Vec::new();
        extra.extend(segment(0xe1, &[b"Exif\0\0".as_slice(), exif].concat()));
        extra.extend(segment(
            0xe1,
            b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta>GPSLatitude</x:xmpmeta>",
        ));
        extra.extend(segment(0xe2, b"MPF\0SECOND-PICTURE-INDEX"));
        extra.extend(segment(0xed, b"Photoshop 3.0\0IPTC-CITY"));
        extra.extend(segment(0xfe, b"COMMENT-TEXT"));
        let at = bytes.windows(2).position(|w| w == [0xff, 0xdb]).unwrap();
        bytes.splice(at..at, extra);
        bytes.extend(b"MOTIONVIDEO-AFTER-THE-END");
        bytes
    }

    #[test]
    fn small_pictures_in_markers_and_repeated_tags_are_left_out() {
        let mut file = phone_jpeg(40, 20, 1, &phone_exif(1));
        let old = file.windows(4).position(|w| w == b"JFIF").unwrap() - 4;
        let length = usize::from(u16::from_be_bytes([file[old + 2], file[old + 3]]));
        let jfif = [
            &b"JFIF\0\x01\x01\0\0\x01\0\x01\x02\x02"[..],
            b"UNCUTPIXELS!",
        ]
        .concat();
        let adobe = [&b"Adobe\0\x64\0\0\0\0\x01"[..], b"TRAILING"].concat();
        file.splice(
            old..old + 2 + length,
            [segment(0xe0, &jfif), segment(0xee, &adobe)].concat(),
        );
        let made = split(&file).unwrap().write(None);
        let has = |what: &[u8]| made.windows(what.len()).any(|w| w == what);
        assert!(has(b"JFIF\0") && has(b"Adobe"));
        assert!(!has(b"UNCUT") && !has(b"TRAILING"));
        assert!(image::load_from_memory(&made).is_ok());

        let long = [b'x'; 1000];
        let rows = [(0x010F, 2, 1000, &long[..]); 100];
        let block = tiff(&rows, &[], &[], b"");
        let app1 = Exif::parse(&block, Keep::Camera).unwrap().app1();
        assert!(app1.len() < 2000);
    }

    #[test]
    fn only_the_picture_and_listed_segments_survive() {
        let file = phone_jpeg(40, 20, 6, &phone_exif(6));
        let jpeg = split(&file).unwrap();
        let plain = jpeg.write(None);
        let has = |bytes: &[u8], what: &[u8]| bytes.windows(what.len()).any(|w| w == what);
        for gone in [
            &b"xmpmeta"[..],
            b"SECOND-PICTURE",
            b"IPTC",
            b"COMMENT",
            b"MOTIONVIDEO",
            b"Orchard",
            b"Exif",
        ] {
            assert!(!has(&plain, gone), "{}", String::from_utf8_lossy(gone));
        }
        assert!(has(&plain, b"JFIF") && has(&plain, b"PROFILE-BYTES"));
        assert_eq!(&plain[plain.len() - 2..], [0xff, 0xd9]);
        assert!(image::load_from_memory(&plain).is_ok());
        let exif = Exif::parse(jpeg.exif.unwrap(), Keep::Camera).unwrap();
        let with = jpeg.write(Some(&exif.app1()));
        for gone in [
            &b"Home!"[..],
            b"SECRET",
            b"UNIQUE",
            b"USER-COMMENT",
            b"THUMBNAIL",
            b"xmpmeta",
            b"MOTIONVIDEO",
        ] {
            assert!(!has(&with, gone), "{}", String::from_utf8_lossy(gone));
        }
        assert!(has(&with, b"Orchard"));
        let again = split(&with).unwrap();
        assert_eq!(
            Exif::parse(again.exif.unwrap(), Keep::Camera).unwrap(),
            exif
        );
        assert!(split(&file[..file.len() / 2]).is_err());
        assert!(split(b"not a jpeg").is_err());
    }
}
