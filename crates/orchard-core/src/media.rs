//! Groups the files that make up one photo or video.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What one file contributes to its asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Original,
    /// The moving half of a Live Photo.
    Motion,
    /// A version rendered after editing.
    Edit,
    /// Editing instructions or other data that belongs to the asset.
    Sidecar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Image,
    Video,
    Data,
    Unknown,
}

pub fn format(path: &str) -> Format {
    match extension(path).as_str() {
        "heic" | "heif" | "jpg" | "jpeg" | "png" | "gif" | "webp" | "tif" | "tiff" | "dng"
        | "raw" | "avif" | "jxl" | "bmp" => Format::Image,
        "mov" | "mp4" | "m4v" | "3gp" => Format::Video,
        "aae" | "plist" | "xmp" => Format::Data,
        _ => Format::Unknown,
    }
}

/// Whether contents start like some picture or video, whatever their name says.
pub fn starts_like_media(head: &[u8]) -> bool {
    let starts: [&[u8]; 10] = [
        b"\xff\xd8\xff",
        b"\x89PNG",
        b"GIF8",
        b"RIFF",
        b"II*\0",
        b"MM\0*",
        b"BM",
        b"\xff\x0a",
        b"\0\0\0\x0cJXL ",
        b"\0\0\0\x0cjP  ",
    ];
    // HEIC, AVIF, MOV and MP4 begin with a length and the name of the first part.
    let parts: [&[u8]; 6] = [b"ftyp", b"moov", b"mdat", b"wide", b"free", b"skip"];
    starts.iter().any(|start| head.starts_with(start))
        || head.get(4..8).is_some_and(|name| parts.contains(&name))
}

pub fn is_raw(path: &str) -> bool {
    matches!(extension(path).as_str(), "dng" | "raw")
}

/// Assigns every path to an asset, keyed by folder and stem.
///
/// Camera names repeat across folders after 9999 pictures, so a bare file name
/// never identifies an asset.
pub fn group<'a>(
    paths: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, Vec<(Part, &'a str)>> {
    let mut assets: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in paths {
        assets.entry(asset_key(path)).or_default().push(path);
    }
    assets
        .into_iter()
        .map(|(key, paths)| {
            let has_still = paths
                .iter()
                .any(|p| !is_edit(p) && format(p) == Format::Image);
            let mut parts: Vec<_> = paths
                .into_iter()
                .map(|path| (part(path, has_still), path))
                .collect();
            parts.sort();
            (key, parts)
        })
        .collect()
}

pub(crate) const EDITS: &str = "PhotoData/Mutations/";

pub(crate) fn is_edit(path: &str) -> bool {
    path.starts_with(EDITS)
}

fn part(path: &str, has_still: bool) -> Part {
    match format(path) {
        Format::Data => Part::Sidecar,
        _ if is_edit(path) => Part::Edit,
        Format::Video if has_still => Part::Motion,
        _ => Part::Original,
    }
}

pub(crate) fn asset_key(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(EDITS) {
        // Edits live in a folder named after their original:
        // PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/FullSizeRender.heic
        let parts: Vec<&str> = rest.split('/').collect();
        if let [root, folder, stem, _, ..] = parts[..] {
            return format!("{root}/{folder}/{stem}");
        }
    }
    let name_at = path.rfind('/').map_or(0, |at| at + 1);
    match path[name_at..].rfind('.') {
        // A leading dot marks a hidden file, not an extension.
        Some(dot) if dot > 0 => path[..name_at + dot].to_owned(),
        _ => path.to_owned(),
    }
}

pub(crate) fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => extension.to_ascii_lowercase(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edited_live_photo_is_one_asset() {
        let assets = group([
            "DCIM/100APPLE/IMG_0001.HEIC",
            "DCIM/100APPLE/IMG_0001.MOV",
            "DCIM/100APPLE/IMG_0001.AAE",
            "PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/FullSizeRender.heic",
            "PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/Adjustments.plist",
        ]);
        let parts: Vec<Part> = assets["DCIM/100APPLE/IMG_0001"]
            .iter()
            .map(|p| p.0)
            .collect();
        assert_eq!(assets.len(), 1);
        assert_eq!(
            parts,
            [
                Part::Original,
                Part::Motion,
                Part::Edit,
                Part::Sidecar,
                Part::Sidecar
            ]
        );
    }

    #[test]
    fn a_video_alone_is_an_original() {
        let assets = group(["DCIM/100APPLE/IMG_0002.MOV", "DCIM/100APPLE/IMG_0002.AAE"]);
        assert_eq!(assets["DCIM/100APPLE/IMG_0002"][0].0, Part::Original);
    }

    #[test]
    fn repeated_names_in_other_folders_stay_apart() {
        let assets = group(["DCIM/100APPLE/IMG_0001.HEIC", "DCIM/101APPLE/IMG_0001.MOV"]);
        assert_eq!(assets.len(), 2);
        assert!(assets.values().all(|parts| parts[0].0 == Part::Original));
    }

    #[test]
    fn odd_names_do_not_break_grouping() {
        let assets = group([
            ".hidden",
            "a.b/noext",
            "ünï.cödé.JPG",
            "PhotoData/Mutations/x",
        ]);
        assert_eq!(assets.len(), 4);
        assert_eq!(format("a.b/noext"), Format::Unknown);
        assert_eq!(format("ünï.cödé.JPG"), Format::Image);
    }

    #[test]
    fn contents_tell_pictures_from_pages_and_scripts() {
        for head in [&b"\xff\xd8\xff\xe0"[..], b"\0\0\0\x18ftypheic", b"II*\0"] {
            assert!(starts_like_media(head));
        }
        for head in [
            &b""[..],
            b"<!DOCTYPE html>",
            b"#!/bin/sh\n",
            b"#EXTM3U\n",
            b"[Desktop",
        ] {
            assert!(!starts_like_media(head));
        }
    }
}
