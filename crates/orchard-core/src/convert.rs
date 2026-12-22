//! Exports of single items into a folder of the user's choice.
//!
//! The source is only read. Pictures and videos are decoded by programs that run without
//! a shell and under limits, like in `preview`. A result appears only when it is finished,
//! reads back, decodes as what it should be, and has a name that nothing else has.

use cap_std::fs::MetadataExt;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use rustix::process::{Pid, Resource, Rlimit, Signal, kill_process_group, prlimit};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::copy::{CopyError, hash_in, hex, numbered};
use crate::exif::{self, Exif, Keep};
use crate::media::{Format, extension, format, is_raw};
use crate::organize::safe_name;
use crate::output::{Output, OutputError, Partial};
use crate::preview::{PreviewError, encode, picture};

/// Encoding is slow, so only a program that stops answering is cut off.
const STALL: Duration = Duration::from_secs(30);
const TOTAL: Duration = Duration::from_secs(3 * 60 * 60);
const MEMORY: u64 = 8 << 30;
/// Of JPEG files that are rewritten in memory.
const MAX_JPEG: u64 = 256 << 20;
const MAX_CONTAINER: u64 = 64 << 20;
const BUFFER: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Small,
    Balanced,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metadata {
    Keep,
    /// JPEG: camera data stays, places, serial numbers, text, thumbnails and XMP go.
    /// MOV and MP4: every location entry goes.
    WithoutLocation,
    /// JPEG: only the orientation stays, because the pixels are not turned.
    /// MOV and MP4: everything goes.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ToJpeg {
        quality: u8,
        longest_side: Option<u32>,
    },
    /// Keeps only the creation time of the original's metadata.
    ToMp4 {
        quality: Quality,
        longest_side: Option<u32>,
    },
    /// For JPEG, HEIC, MOV and MP4, without changing a pixel.
    Copy { metadata: Metadata },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub source: std::path::PathBuf,
    /// Must exist, and must not be an archive or lie in one.
    pub output: std::path::PathBuf,
    /// What the archive recorded about the source, which must still be true.
    pub sha256: Option<String>,
    /// Without extension. Made safe, and numbered if the name is taken.
    pub name: String,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    /// An HDR video was converted to normal colors.
    ToneMapped,
    /// An HDR video became 8 bit without tone mapping, because ffmpeg here lacks the
    /// filters. Colors look flat.
    HdrNotToneMapped,
    /// The original had more than 8 bits per color, and the result has no more.
    ColorDepthReduced,
    /// The extra brightness of an HDR picture is stored in a way that the result cannot have.
    HdrPictureReduced,
    /// The original has EXIF data that could not be read, so the result may lack its
    /// capture date.
    MetadataUnreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Converted {
    pub path: std::path::PathBuf,
    pub notes: Vec<Note>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConvertError {
    #[error("the original is not what was recorded about it any more")]
    Changed,
    #[error("{0} is needed for this, and this computer does not have it")]
    MissingTool(&'static str),
    #[error("not possible: {0}")]
    NotPossible(&'static str),
    #[error("the file is damaged, or this computer cannot read its format: {0}")]
    Damaged(String),
    #[error("the program stopped answering")]
    TooSlow,
    #[error("stopped")]
    Stopped,
    #[error(transparent)]
    Output(#[from] OutputError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl From<PreviewError> for ConvertError {
    fn from(error: PreviewError) -> Self {
        match error {
            PreviewError::MissingTool(tool) => Self::MissingTool(tool),
            PreviewError::Unsupported => Self::NotPossible("this format cannot be read"),
            PreviewError::Damaged(text) => Self::Damaged(text),
            PreviewError::TooSlow => Self::TooSlow,
            PreviewError::Io(error) => Self::Io(error),
        }
    }
}

impl From<&'static str> for ConvertError {
    fn from(text: &'static str) -> Self {
        Self::Damaged(text.into())
    }
}

/// What this computer can really do. Offer nothing that is false here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub ffmpeg: bool,
    pub ffprobe: bool,
    pub heif_dec: bool,
    /// The `libx264` encoder.
    pub h264: bool,
    pub aac: bool,
    /// The filters that turn HDR into normal colors.
    pub tone_mapping: bool,
}

impl Capabilities {
    pub fn to_mp4(&self) -> bool {
        self.ffmpeg && self.ffprobe && self.h264 && self.aac
    }
}

struct Tools {
    path: OsString,
    can: Capabilities,
}

impl Tools {
    fn probe(path: OsString) -> Self {
        let said = |program: &'static str, args: &[&str]| {
            let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            let mut text = String::new();
            exec(
                &path,
                program,
                &args,
                None,
                &AtomicBool::new(false),
                &mut |line| {
                    text.push_str(line);
                    text.push('\n');
                },
            )
            .map(|()| text)
        };
        // Names are in the second column of both lists.
        let lists = |args: &[&str], name: &str| {
            said("ffmpeg", args).is_ok_and(|text| {
                text.lines()
                    .any(|line| line.split_whitespace().nth(1) == Some(name))
            })
        };
        let can = Capabilities {
            ffmpeg: said("ffmpeg", &["-version"]).is_ok(),
            ffprobe: said("ffprobe", &["-version"]).is_ok(),
            heif_dec: said("heif-dec", &["--version"]).is_ok(),
            h264: lists(&["-hide_banner", "-encoders"], "libx264"),
            aac: lists(&["-hide_banner", "-encoders"], "aac"),
            tone_mapping: lists(&["-hide_banner", "-filters"], "zscale")
                && lists(&["-hide_banner", "-filters"], "tonemap"),
        };
        Self { path, can }
    }

    fn system() -> &'static Self {
        static TOOLS: OnceLock<Tools> = OnceLock::new();
        TOOLS.get_or_init(|| Self::probe(std::env::var_os("PATH").unwrap_or_default()))
    }
}

/// Checked once, at the first call.
pub fn capabilities() -> &'static Capabilities {
    &Tools::system().can
}

/// Makes one result. `progress` receives 0.0 to 1.0.
pub fn convert(
    job: &Job,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<Converted, ConvertError> {
    convert_with(Tools::system(), job, stop, progress)
}

fn convert_with(
    tools: &Tools,
    job: &Job,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<Converted, ConvertError> {
    // An absolute path cannot be taken for an option by any program.
    let source = std::path::absolute(&job.source)?;
    let meta = std::fs::symlink_metadata(&source)?;
    if !meta.is_file() {
        return Err(ConvertError::NotPossible("the source is not a plain file"));
    }
    let own = extension(&source.to_string_lossy());
    let ext = match job.action {
        Action::ToJpeg { .. } => "jpg",
        Action::ToMp4 { .. } => "mp4",
        Action::Copy { .. } => match own.as_str() {
            "jpg" | "jpeg" => "jpg",
            "heic" | "heif" => "heic",
            "mov" => "mov",
            "mp4" | "m4v" => "mp4",
            _ => {
                return Err(ConvertError::NotPossible(
                    "only JPEG, HEIC, MOV and MP4 are copied",
                ));
            }
        },
    };
    check_stop(stop)?;
    let out = Output::open(&job.output, &[&source])?;
    let is_plain = matches!(
        job.action,
        Action::Copy {
            metadata: Metadata::Keep
        }
    );
    // A plain copy is compared while it is made, so a long video is not read twice.
    if let Some(recorded) = &job.sha256
        && !is_plain
        && hash_of(&source, stop)? != *recorded
    {
        return Err(ConvertError::Changed);
    }
    let mut partial = out.partial(&format!(".{ext}"))?;
    let (notes, source_hash) = match job.action {
        Action::ToJpeg {
            quality,
            longest_side,
        } => {
            let notes = to_jpeg(
                tools,
                &source,
                &own,
                &mut partial,
                quality,
                longest_side,
                stop,
            )?;
            (notes, None)
        }
        Action::ToMp4 {
            quality,
            longest_side,
        } => {
            let notes = to_mp4(
                tools,
                &source,
                &own,
                &partial,
                quality,
                longest_side,
                stop,
                progress,
            )?;
            (notes, None)
        }
        Action::Copy { metadata } => copy_file(
            tools,
            &source,
            &own,
            &mut partial,
            ext,
            metadata,
            stop,
            progress,
        )?,
    };
    if let (Some(recorded), Some((copied, _))) = (&job.sha256, &source_hash)
        && recorded != copied
    {
        return Err(ConvertError::Changed);
    }
    check_stop(stop)?;
    let is_bare = matches!(
        job.action,
        Action::Copy {
            metadata: Metadata::None
        }
    );
    // The time of the file is a date, too.
    if !is_bare && let Ok(modified) = meta.modified() {
        let _ = partial.file.try_clone()?.into_std().set_modified(modified);
    }
    partial.file.sync_all()?;
    verify(
        tools,
        &out,
        &partial,
        ext,
        matches!(job.action, Action::ToMp4 { .. }),
        source_hash,
        stop,
    )?;
    check_stop(stop)?;
    let first = safe_name(&format!("{}.{ext}", job.name));
    let mut name = first.clone();
    for number in 2.. {
        match out.publish(&partial, &name) {
            Ok(()) => break,
            Err(OutputError::Unusable(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                name = numbered(&first, number);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Converted {
        path: out.path().join(name),
        notes,
    })
}

fn check_stop(stop: &AtomicBool) -> Result<(), ConvertError> {
    if stop.load(Ordering::Relaxed) {
        return Err(ConvertError::Stopped);
    }
    Ok(())
}

/// Reads the result back from the folder and decodes it as what it must be.
fn verify(
    tools: &Tools,
    out: &Output,
    partial: &Partial,
    ext: &str,
    to_mp4: bool,
    source_hash: Option<(String, u64)>,
    stop: &AtomicBool,
) -> Result<(), ConvertError> {
    // The name must still be the file that was written, and nothing else.
    let now = out.dir().symlink_metadata(&partial.name)?;
    let written = partial.file.metadata()?;
    if !now.is_file() || (now.dev(), now.ino()) != (written.dev(), written.ino()) {
        return Err(ConvertError::Damaged("the result file was replaced".into()));
    }
    let mut head = [0; 12];
    out.dir().open(&partial.name)?.read_exact(&mut head)?;
    let right = match ext {
        "jpg" => head.starts_with(&[0xff, 0xd8, 0xff]),
        "heic" => &head[4..8] == b"ftyp",
        _ => [&b"ftyp"[..], b"moov", b"wide", b"free", b"skip", b"mdat"].contains(&&head[4..8]),
    };
    if !right {
        return Err(ConvertError::Damaged(
            "the result is not in the expected format".into(),
        ));
    }
    if ext == "jpg" {
        exif::split(&read_jpeg(out.dir().open(&partial.name)?)?)?;
    }
    if let Some((hash, size)) = source_hash {
        let stored =
            hash_in(out.dir(), &partial.name, size, stop).map_err(|error| match error {
                CopyError::Stopped => ConvertError::Stopped,
                other => io::Error::other(other.to_string()).into(),
            })?;
        if stored.as_deref() != Some(hash.as_str()) {
            return Err(
                io::Error::other("the drive returned different data than was written").into(),
            );
        }
    }
    check_stop(stop)?;
    // At least one picture must come out.
    picture(partial.path(), 256, &tools.path)?;
    if ext != "jpg" && ext != "heic" {
        let info = probe(tools, partial.path(), stop)?;
        if to_mp4 && info.codec.as_deref() != Some("h264") {
            return Err(ConvertError::Damaged("the result is not H.264".into()));
        }
    }
    Ok(())
}

fn to_jpeg(
    tools: &Tools,
    source: &Path,
    own: &str,
    partial: &mut Partial,
    quality: u8,
    longest_side: Option<u32>,
    stop: &AtomicBool,
) -> Result<Vec<Note>, ConvertError> {
    if format(&source.to_string_lossy()) != Format::Image {
        return Err(ConvertError::NotPossible("only pictures become JPEG"));
    }
    let mut notes = Vec::new();
    let mut date = metadata_of(source, own, &mut notes)?;
    check_stop(stop)?;
    let decoded = picture(source, 0, &tools.path)?;
    check_stop(stop)?;
    let color = decoded.image.color();
    if u32::from(color.bits_per_pixel()) / u32::from(color.channel_count()) > 8 {
        notes.push(Note::ColorDepthReduced);
    }
    let side = longest_side.filter(|side| *side > 0).unwrap_or(u32::MAX);
    let jpeg = encode(decoded.image, side, quality.clamp(1, 100), decoded.icc)?;
    check_stop(stop)?;
    // Decoding turned the picture upright, so the new file says that it is.
    let upright = date.get_or_insert_with(Exif::empty);
    upright.upright();
    let rebuilt = exif::split(&jpeg)?.write(Some(&upright.app1()));
    partial.file.write_all(&rebuilt)?;
    Ok(notes)
}

fn read_jpeg(file: impl Read) -> Result<Vec<u8>, ConvertError> {
    let mut bytes = Vec::new();
    file.take(MAX_JPEG + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JPEG {
        return Err(ConvertError::NotPossible("this JPEG file is too large"));
    }
    Ok(bytes)
}

/// The capture date of the original, if it has one.
fn metadata_of(
    source: &Path,
    own: &str,
    notes: &mut Vec<Note>,
) -> Result<Option<Exif>, ConvertError> {
    match own {
        "jpg" | "jpeg" => {
            let bytes = read_jpeg(File::open(source)?)?;
            if exif::has_gain_map(&bytes) {
                notes.push(Note::HdrPictureReduced);
            }
            // A picture that is cut off decodes as far as it goes, which is no export.
            let Some(block) = exif::split(&bytes)?.exif else {
                return Ok(None);
            };
            let parsed = Exif::parse(block, Keep::Date);
            if parsed.is_none() {
                notes.push(Note::MetadataUnreadable);
            }
            Ok(parsed)
        }
        "heic" | "heif" | "avif" => {
            let mut bytes = Vec::new();
            File::open(source)?
                .take(MAX_CONTAINER)
                .read_to_end(&mut bytes)?;
            if exif::has_gain_map(&bytes) {
                notes.push(Note::HdrPictureReduced);
            }
            Ok(exif::find_date(&bytes))
        }
        // Almost every raw format is a TIFF file.
        _ if is_raw(&source.to_string_lossy()) => {
            let mut bytes = Vec::new();
            File::open(source)?
                .take(MAX_CONTAINER)
                .read_to_end(&mut bytes)?;
            let parsed = Exif::parse(&bytes, Keep::Date).filter(|e| e.date_original().is_some());
            if parsed.is_none() {
                notes.push(Note::MetadataUnreadable);
            }
            Ok(parsed)
        }
        _ => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_file(
    tools: &Tools,
    source: &Path,
    own: &str,
    partial: &mut Partial,
    ext: &str,
    metadata: Metadata,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<Copied, ConvertError> {
    match (ext, metadata) {
        (_, Metadata::Keep) => {
            let copied = copy_bytes(source, partial, stop, progress)?;
            Ok((Vec::new(), Some(copied)))
        }
        ("jpg", _) => rewrite_jpeg(source, partial, metadata, stop).map(|notes| (notes, None)),
        ("heic", _) => Err(ConvertError::NotPossible(
            "changing the metadata of a HEIC picture would mean encoding it again",
        )),
        _ => {
            let info = probe(tools, source, stop)?;
            let mut args: Vec<String> = [
                "-map",
                "0:V?",
                "-map",
                "0:a?",
                "-c",
                "copy",
                "-map_chapters",
                "-1",
            ]
            .map(String::from)
            .into();
            if metadata == Metadata::None {
                args.extend(
                    [
                        "-map_metadata",
                        "-1",
                        "-map_metadata:s:v",
                        "-1",
                        "-map_metadata:s:a",
                        "-1",
                        "-fflags",
                        "+bitexact",
                    ]
                    .map(String::from),
                );
            } else {
                args.extend(["-map_metadata", "0"].map(String::from));
                for (spec, keys) in [
                    ("", &info.format_places),
                    (":s:v", &info.video_places),
                    (":s:a", &info.audio_places),
                ] {
                    for key in keys {
                        args.extend([format!("-metadata{spec}"), format!("{key}=")]);
                    }
                }
            }
            let flavor = if ext == "mov" { "mov" } else { "mp4" };
            args.extend(
                ["-movflags", "+faststart+use_metadata_tags", "-f", flavor].map(String::from),
            );
            ffmpeg(
                tools,
                source,
                own,
                partial.path(),
                &args,
                info.duration,
                stop,
                progress,
            )?;
            Ok((Vec::new(), None))
        }
    }
}

/// What was lost, and the hash and size that the result must have if it is an exact copy.
type Copied = (Vec<Note>, Option<(String, u64)>);

fn hash_of(source: &Path, stop: &AtomicBool) -> Result<String, ConvertError> {
    let (mut from, mut hash) = (File::open(source)?, Sha256::new());
    let mut buffer = vec![0; BUFFER];
    loop {
        check_stop(stop)?;
        let count = from.read(&mut buffer)?;
        if count == 0 {
            return Ok(hex(&hash.finalize()));
        }
        hash.update(&buffer[..count]);
    }
}

/// Copies the bytes and returns their hash and size, which the result must have.
fn copy_bytes(
    source: &Path,
    partial: &mut Partial,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<(String, u64), ConvertError> {
    let mut from = File::open(source)?;
    let total = from.metadata()?.len();
    let mut hash = Sha256::new();
    let mut buffer = vec![0; BUFFER];
    let mut done = 0u64;
    loop {
        check_stop(stop)?;
        let count = from.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        partial.file.write_all(&buffer[..count])?;
        done += count as u64;
        progress(done as f64 / total.max(1) as f64);
    }
    if done != total {
        return Err(ConvertError::Damaged(
            "the file changed while it was read".into(),
        ));
    }
    Ok((hex(&hash.finalize()), done))
}

/// Keeps the picture, the color profile and what `metadata` allows. Everything else goes,
/// including whatever follows the end of the picture, such as a video or a second picture.
fn rewrite_jpeg(
    source: &Path,
    partial: &mut Partial,
    metadata: Metadata,
    stop: &AtomicBool,
) -> Result<Vec<Note>, ConvertError> {
    let bytes = read_jpeg(File::open(source)?)?;
    check_stop(stop)?;
    let jpeg = exif::split(&bytes)?;
    let keep = if metadata == Metadata::None {
        Keep::Orientation
    } else {
        Keep::Camera
    };
    // Data that is there and cannot be read must not turn into a result without a date
    // or with the picture lying on its side.
    let app1 = match jpeg.exif {
        None => None,
        Some(block) => {
            let parsed = Exif::parse(block, keep)
                .ok_or_else(|| ConvertError::Damaged("the EXIF data cannot be read".into()))?;
            (!parsed.is_empty()).then(|| parsed.app1())
        }
    };
    check_stop(stop)?;
    partial.file.write_all(&jpeg.write(app1.as_deref()))?;
    let is_reduced = exif::has_gain_map(&bytes);
    Ok(is_reduced
        .then_some(Note::HdrPictureReduced)
        .into_iter()
        .collect())
}

struct Probe {
    duration: Option<f64>,
    creation_time: Option<String>,
    hdr: bool,
    ten_bit: bool,
    has_audio: bool,
    codec: Option<String>,
    /// Keys that name a place, in the file and in its pictures and sounds.
    format_places: Vec<String>,
    video_places: Vec<String>,
    audio_places: Vec<String>,
}

/// Whether a pixel format of ffmpeg has more than 8 bits per color. They end with that number.
fn is_deep(format: &str) -> bool {
    let name = format.trim_end_matches("le").trim_end_matches("be");
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let bits = &name[name.len() - digits.min(2)..];
    // Formats such as nv12 are numbered otherwise.
    !name.starts_with("nv") && matches!(bits, "9" | "09" | "10" | "12" | "14" | "16")
}

fn places(tags: &Value) -> Vec<String> {
    tags.as_object().map_or_else(Vec::new, |tags| {
        tags.keys()
            .filter(|key| {
                let key = key.to_ascii_lowercase();
                key.starts_with("location") || key.starts_with("com.apple.quicktime.location.")
            })
            .cloned()
            .collect()
    })
}

fn probe(tools: &Tools, source: &Path, stop: &AtomicBool) -> Result<Probe, ConvertError> {
    if !tools.can.ffprobe {
        return Err(ConvertError::MissingTool("ffprobe"));
    }
    let own = extension(&source.to_string_lossy());
    let mut input = OsString::from("file:");
    input.push(source);
    let mut args: Vec<&OsStr> = ["-v", "error", "-protocol_whitelist", "file"]
        .iter()
        .map(OsStr::new)
        .collect();
    // The kind of file is known, so it is not guessed from its contents.
    if matches!(own.as_str(), "mov" | "mp4" | "m4v") {
        args.extend(["-f", "mov"].iter().map(OsStr::new));
    }
    args.extend(
        [
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            "-i",
        ]
        .iter()
        .map(OsStr::new),
    );
    args.push(&input);
    let mut text = String::new();
    exec(&tools.path, "ffprobe", &args, None, stop, &mut |line| {
        text.push_str(line)
    })?;
    let json: Value =
        serde_json::from_str(&text).map_err(|e| ConvertError::Damaged(e.to_string()))?;
    let streams = json["streams"].as_array().map_or(&[][..], Vec::as_slice);
    let of = |wanted: &'static str| {
        streams
            .iter()
            .filter(move |s| s["codec_type"] == wanted && s["disposition"]["attached_pic"] != 1)
    };
    let video = of("video")
        .next()
        .ok_or(ConvertError::NotPossible("the file has no video"))?;
    let text_of = |value: &Value| value.as_str().map(str::to_owned);
    let ten_bit = video["pix_fmt"].as_str().is_some_and(is_deep);
    let all_places = |wanted: &'static str| {
        of(wanted)
            .flat_map(|s| places(&s["tags"]))
            .collect::<Vec<_>>()
    };
    let found = Probe {
        duration: json["format"]["duration"]
            .as_str()
            .and_then(|d| d.parse().ok()),
        creation_time: text_of(&json["format"]["tags"]["creation_time"])
            .or_else(|| text_of(&video["tags"]["creation_time"])),
        ten_bit,
        hdr: ten_bit
            && matches!(
                video["color_transfer"].as_str(),
                Some("smpte2084" | "arib-std-b67")
            ),
        has_audio: of("audio").next().is_some(),
        codec: text_of(&video["codec_name"]),
        format_places: places(&json["format"]["tags"]),
        video_places: all_places("video"),
        audio_places: all_places("audio"),
    };
    // A key with `=` cannot be named to ffmpeg, so it could not be removed.
    let odd = |keys: &[String]| keys.iter().any(|k| k.contains(['=', '\0']));
    if odd(&found.format_places) || odd(&found.video_places) || odd(&found.audio_places) {
        return Err(ConvertError::NotPossible(
            "a location entry has a name that cannot be removed",
        ));
    }
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
fn to_mp4(
    tools: &Tools,
    source: &Path,
    own: &str,
    partial: &Partial,
    quality: Quality,
    longest_side: Option<u32>,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<Vec<Note>, ConvertError> {
    if format(&source.to_string_lossy()) != Format::Video {
        return Err(ConvertError::NotPossible("only videos become MP4"));
    }
    let can = &tools.can;
    for (present, tool) in [
        (can.ffmpeg, "ffmpeg"),
        (can.ffprobe, "ffprobe"),
        (can.h264, "an H.264 encoder"),
    ] {
        if !present {
            return Err(ConvertError::MissingTool(tool));
        }
    }
    let info = probe(tools, source, stop)?;
    if info.has_audio && !can.aac {
        return Err(ConvertError::MissingTool("an AAC encoder"));
    }
    let mut notes = Vec::new();
    let mut filters = Vec::new();
    if info.hdr && can.tone_mapping {
        filters.push(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv".to_owned(),
        );
        notes.push(Note::ToneMapped);
    } else if info.hdr {
        notes.push(Note::HdrNotToneMapped);
    } else if info.ten_bit {
        notes.push(Note::ColorDepthReduced);
    }
    // Never larger than the original, and even sizes as H.264 needs them.
    let side = longest_side.filter(|side| *side > 0).unwrap_or(16384);
    filters.push(format!(
        "scale=w='min(iw,{side})':h='min(ih,{side})':force_original_aspect_ratio=decrease:force_divisible_by=2"
    ));
    filters.push("format=yuv420p".into());
    let (crf, preset) = match quality {
        Quality::Small => ("28", "veryfast"),
        Quality::Balanced => ("23", "fast"),
        Quality::High => ("18", "medium"),
    };
    let mut args: Vec<String> = [
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-vf",
        &filters.join(","),
        "-c:v",
        "libx264",
        "-preset",
        preset,
        "-crf",
        crf,
        "-profile:v",
        "high",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-map_chapters",
        "-1",
        "-map_metadata",
        "-1",
        "-map_metadata:s:v",
        "-1",
        "-map_metadata:s:a",
        "-1",
        "-fflags",
        "+bitexact",
        "-flags:v",
        "+bitexact",
        "-flags:a",
        "+bitexact",
    ]
    .map(String::from)
    .into();
    if let Some(time) = &info.creation_time {
        args.extend(["-metadata".to_owned(), format!("creation_time={time}")]);
    }
    if notes.contains(&Note::ToneMapped) {
        args.extend(
            [
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
            ]
            .map(String::from),
        );
    }
    args.extend(["-movflags", "+faststart", "-f", "mp4"].map(String::from));
    ffmpeg(
        tools,
        source,
        own,
        partial.path(),
        &args,
        info.duration,
        stop,
        progress,
    )?;
    Ok(notes)
}

#[allow(clippy::too_many_arguments)]
fn ffmpeg(
    tools: &Tools,
    source: &Path,
    own: &str,
    made: &Path,
    args: &[String],
    duration: Option<f64>,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<(), ConvertError> {
    if !tools.can.ffmpeg {
        return Err(ConvertError::MissingTool("ffmpeg"));
    }
    let mut input = OsString::from("file:");
    input.push(source);
    let mut output = OsString::from("file:");
    output.push(made);
    let mut all: Vec<&OsStr> = [
        "-nostdin",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostats",
        "-progress",
        "pipe:1",
        "-protocol_whitelist",
        "file",
        "-threads",
        "4",
    ]
    .iter()
    .map(OsStr::new)
    .collect();
    // The kind of file is known, so it is not guessed from its contents.
    if matches!(own, "mov" | "mp4" | "m4v") {
        all.extend(["-f", "mov"].iter().map(OsStr::new));
    }
    all.push(OsStr::new("-i"));
    all.push(&input);
    all.extend(args.iter().map(OsStr::new));
    all.push(&output);
    exec(&tools.path, "ffmpeg", &all, Some(made), stop, &mut |line| {
        // The time is in microseconds, in spite of the name.
        if let (Some(micros), Some(total)) = (line.strip_prefix("out_time_us="), duration)
            && let Ok(micros) = micros.trim().parse::<f64>()
            && total > 0.0
        {
            progress((micros / 1e6 / total).clamp(0.0, 1.0));
        }
    })?;
    progress(1.0);
    Ok(())
}

fn spawn(path: &OsStr, program: &'static str, args: &[&OsStr]) -> Result<Child, ConvertError> {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", path)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => ConvertError::MissingTool(program),
            _ => error.into(),
        })?;
    let pid = Pid::from_child(&child);
    let limit = Rlimit {
        current: Some(MEMORY),
        maximum: Some(MEMORY),
    };
    // Without its limit the program must not run.
    if let Err(error) = prlimit(Some(pid), Resource::As, limit) {
        kill(&mut child);
        return Err(io::Error::from(error).into());
    }
    Ok(child)
}

/// Notices whether a program still works. ffmpeg says nothing while it moves the index of a large
/// file to its start, but the file changes.
struct Life<'a> {
    made: Option<&'a Path>,
    seen: Option<(SystemTime, u64)>,
    last: Instant,
}

impl Life<'_> {
    fn is_over(&mut self, stall: Duration) -> bool {
        if self.last.elapsed() <= stall {
            return false;
        }
        let meta = self.made.and_then(|made| made.metadata().ok());
        let now = meta.and_then(|m| Some((m.modified().ok()?, m.len())));
        let is_working = now.is_some() && now != self.seen;
        (self.seen, self.last) = (now, Instant::now());
        !is_working
    }
}

/// Runs a program to its end and hands over every line of its output.
/// Stopping kills the program and everything it started.
fn exec(
    path: &OsStr,
    program: &'static str,
    args: &[&OsStr],
    made: Option<&Path>,
    stop: &AtomicBool,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), ConvertError> {
    let mut child = spawn(path, program, args)?;
    let (lines, receiver) = mpsc::channel();
    let output = child.stdout.take();
    let reader = std::thread::spawn(move || {
        if let Some(output) = output {
            // A limit keeps a program that never ends its line from filling the memory.
            for line in BufReader::new(output.take(16 << 20))
                .split(b'\n')
                .map_while(Result::ok)
            {
                if lines
                    .send(String::from_utf8_lossy(&line).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    let complaints = child.stderr.take();
    let tail = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(errors) = complaints {
            let _ = errors.take(1 << 20).read_to_end(&mut bytes);
        }
        let from = bytes.len().saturating_sub(300);
        String::from_utf8_lossy(&bytes[from..]).trim().to_owned()
    });
    let started = Instant::now();
    let mut life = Life {
        made,
        seen: None,
        last: started,
    };
    let outcome = loop {
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                life.last = Instant::now();
                on_line(&line);
            }
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {}
        }
        if stop.load(Ordering::Relaxed) {
            break Some(ConvertError::Stopped);
        }
        if life.is_over(STALL) || started.elapsed() > TOTAL {
            break Some(ConvertError::TooSlow);
        }
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            break None;
        }
    };
    if let Some(error) = outcome {
        kill(&mut child);
        let _ = reader.join();
        let _ = tail.join();
        return Err(error);
    }
    let status = child.wait()?;
    let _ = reader.join();
    for line in receiver.try_iter() {
        on_line(&line);
    }
    let complaint = tail.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        Err(ConvertError::Damaged(format!(
            "{program} {status}: {complaint}"
        )))
    }
}

fn kill(child: &mut Child) {
    let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exif::tests::{DATE, ICC, phone_exif, phone_jpeg};
    use crate::organize::tests::{archive_with, full_folder, is_root, skipped, snapshot};
    use std::os::unix::fs::PermissionsExt;

    static GO: AtomicBool = AtomicBool::new(false);

    fn tools() -> &'static Tools {
        Tools::system()
    }

    fn tool(program: &str, args: &[&str], dir: &Path) {
        let done = Command::new(program)
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    fn has(bytes: &[u8], what: &[u8]) -> bool {
        bytes.windows(what.len()).any(|w| w == what)
    }

    /// The EXIF of a JPEG, as far as `keep` lets it be read. `None` if there is none.
    fn exif_of(path: &Path, keep: Keep) -> Option<Exif> {
        let bytes = std::fs::read(path).unwrap();
        Exif::parse(exif::split(&bytes).unwrap().exif?, keep)
    }

    fn sideways(path: &Path) -> Vec<u8> {
        let bytes = phone_jpeg(400, 200, 6, &phone_exif(6));
        std::fs::write(path, &bytes).unwrap();
        bytes
    }

    fn json(path: &Path) -> Value {
        let done = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(path)
            .output()
            .unwrap();
        serde_json::from_slice(&done.stdout).unwrap()
    }

    fn corner(path: &Path) -> (u32, u32, [u8; 3], [u8; 3]) {
        let picture = image::open(path).unwrap().to_rgb8();
        let (w, h) = picture.dimensions();
        (
            w,
            h,
            picture.get_pixel(2, 2).0,
            picture.get_pixel(w - 3, h - 3).0,
        )
    }

    fn red([r, g, b]: [u8; 3]) -> bool {
        r > 200 && g < 60 && b < 60
    }

    fn blue([r, g, b]: [u8; 3]) -> bool {
        b > 200 && r < 60 && g < 60
    }

    fn job(source: &Path, output: &Path, action: Action) -> Job {
        Job {
            source: source.into(),
            output: output.into(),
            sha256: None,
            name: "result".into(),
            action,
        }
    }

    fn make(source: &Path, output: &Path, action: Action) -> Result<Converted, ConvertError> {
        convert(&job(source, output, action), &GO, &mut |_| {})
    }

    #[test]
    fn an_original_that_changed_since_its_import_is_not_used() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let source = from.path().join("a.jpg");
        let mut bytes = sideways(&source);
        let recorded = Some(hex(&Sha256::digest(&bytes)));
        for action in [
            jpeg_action(None),
            Action::Copy {
                metadata: Metadata::Keep,
            },
        ] {
            let job = Job {
                sha256: recorded.clone(),
                ..job(&source, to.path(), action)
            };
            assert!(convert(&job, &GO, &mut |_| {}).is_ok());
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            std::fs::write(&source, &bytes).unwrap();
            let refused = convert(&job, &GO, &mut |_| {});
            assert!(matches!(refused, Err(ConvertError::Changed)));
            bytes[last] ^= 1;
            std::fs::write(&source, &bytes).unwrap();
        }
        assert_eq!(files(to.path()).len(), 2);
    }

    #[test]
    fn only_formats_with_more_than_8_bits_are_deep() {
        for deep in [
            "yuv420p10le",
            "yuv422p12be",
            "p010le",
            "p016le",
            "gray16",
            "yuv420p9",
        ] {
            assert!(is_deep(deep), "{deep}");
        }
        for usual in [
            "yuv420p", "nv12", "yuv410p", "yuvj420p", "rgb24", "gray", "",
        ] {
            assert!(!is_deep(usual), "{usual}");
        }
    }

    #[test]
    fn stopping_also_ends_the_check_of_the_result() {
        let to = tempfile::tempdir().unwrap();
        let out = Output::open(to.path(), &[]).unwrap();
        let mut partial = out.partial(".jpg").unwrap();
        let bytes = phone_jpeg(40, 20, 1, &phone_exif(1));
        partial.file.write_all(&bytes).unwrap();
        let hash = Some((hex(&Sha256::digest(&bytes)), bytes.len() as u64));
        let stop = AtomicBool::new(true);
        for hash in [hash, None] {
            let stopped = verify(tools(), &out, &partial, "jpg", false, hash, &stop);
            assert!(matches!(stopped, Err(ConvertError::Stopped)));
        }
    }

    #[test]
    fn a_picture_with_an_hdr_layer_says_what_it_loses() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let source = from.path().join("a.jpg");
        let mut bytes = sideways(&source);
        bytes.extend(b"http://ns.apple.com/HDRGainMap urn:com:apple:photo:2020:aux:hdrgainmap");
        std::fs::write(&source, bytes).unwrap();
        let none = Action::Copy {
            metadata: Metadata::None,
        };
        for action in [jpeg_action(None), none] {
            let made = make(&source, to.path(), action).unwrap();
            assert_eq!(made.notes, [Note::HdrPictureReduced]);
        }
        let keep = Action::Copy {
            metadata: Metadata::Keep,
        };
        assert!(make(&source, to.path(), keep).unwrap().notes.is_empty());
    }

    #[test]
    fn a_silent_program_works_as_long_as_its_file_changes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut life = Life {
            made: Some(file.path()),
            seen: None,
            last: Instant::now(),
        };
        assert!(!life.is_over(Duration::from_secs(60)));
        assert!(!life.is_over(Duration::ZERO));
        std::fs::write(file.path(), b"more").unwrap();
        assert!(!life.is_over(Duration::ZERO));
        assert!(life.is_over(Duration::ZERO));
        life.made = None;
        assert!(life.is_over(Duration::ZERO));
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn jpeg_action(side: Option<u32>) -> Action {
        Action::ToJpeg {
            quality: 85,
            longest_side: side,
        }
    }

    fn copy_action(metadata: Metadata) -> Action {
        Action::Copy { metadata }
    }

    #[test]
    fn the_tools_of_this_computer_are_known() {
        let can = capabilities();
        assert!(can.to_mp4() && can.heif_dec && can.tone_mapping, "{can:?}");
        let nothing = tempfile::tempdir().unwrap();
        let none = Tools::probe(nothing.path().into());
        assert_eq!(
            none.can,
            Capabilities {
                ffmpeg: false,
                ffprobe: false,
                heif_dec: false,
                h264: false,
                aac: false,
                tone_mapping: false
            }
        );
    }

    #[test]
    fn a_sideways_jpeg_becomes_upright_with_its_date_and_profile_and_nothing_else() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let source = dir.path().join("-i.jpg");
        sideways(&source);
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let result = make(&source, out.path(), jpeg_action(Some(100))).unwrap();
        let (w, h, top, bottom) = corner(&result.path);
        assert_eq!((w, h), (50, 100));
        assert!(red(top) && blue(bottom), "{top:?} {bottom:?}");
        let exif = exif_of(&result.path, Keep::Camera).expect("the result carries EXIF");
        assert_eq!(
            (exif.orientation(), exif.date_original().as_deref()),
            (Some(1), Some(DATE))
        );
        let bytes = std::fs::read(&result.path).unwrap();
        assert!(has(&bytes, &ICC[12 + 2..]), "the color profile was lost");
        for gone in [
            &b"Orchard"[..],
            b"Home!",
            b"SECRET",
            b"THUMBNAIL",
            b"xmpmeta",
            b"MOTIONVIDEO",
            b"COMMENT",
        ] {
            assert!(!has(&bytes, gone), "{}", String::from_utf8_lossy(gone));
        }
        assert_eq!(result.path.metadata().unwrap().modified().unwrap(), old);
        assert_eq!(files(out.path()), ["result.jpg"]);
        assert!(result.notes.is_empty(), "{:?}", result.notes);
        // Never larger than the original, and a second result does not take the first one's name.
        let again = make(&source, out.path(), jpeg_action(Some(5000))).unwrap();
        assert_eq!(corner(&again.path).0, 200);
        assert_eq!(files(out.path()), ["result (2).jpg", "result.jpg"]);
    }

    #[test]
    fn raw_pictures_give_their_date_or_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("a.dng");
        let mut notes = Vec::new();
        std::fs::write(&raw, phone_exif(1)).unwrap();
        let exif = metadata_of(&raw, "dng", &mut notes).unwrap().unwrap();
        assert_eq!(exif.date_original().as_deref(), Some(DATE));
        assert_eq!(notes, []);
        // One folder that holds only the date, as some cameras write it.
        let flat = [
            &b"MM\0*\0\0\0\x08\0\x01\x90\x03\0\x02\0\0\0\x14\0\0\0\x1a\0\0\0\0"[..],
            DATE.as_bytes(),
            b"\0",
        ]
        .concat();
        std::fs::write(&raw, flat).unwrap();
        let exif = metadata_of(&raw, "dng", &mut notes).unwrap().unwrap();
        assert_eq!(exif.date_original().as_deref(), Some(DATE));
        assert_eq!(notes, []);
        let undated = b"MM\0*\0\0\0\x08\0\0\0\0\0\0";
        for bytes in [&b"something else"[..], undated] {
            notes.clear();
            std::fs::write(&raw, bytes).unwrap();
            assert!(metadata_of(&raw, "dng", &mut notes).unwrap().is_none());
            assert_eq!(notes, [Note::MetadataUnreadable]);
        }
    }

    #[test]
    fn jpeg_copies_keep_the_picture_and_only_what_the_choice_allows() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let source = dir.path().join("a.jpg");
        let original = sideways(&source);
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let file = File::options().write(true).open(&source).unwrap();
        file.set_modified(old).unwrap();
        let copy = |metadata| make(&source, out.path(), copy_action(metadata)).map(|r| r.path);
        assert_eq!(
            std::fs::read(copy(Metadata::Keep).unwrap()).unwrap(),
            original
        );

        let without = copy(Metadata::WithoutLocation).unwrap();
        let bytes = std::fs::read(&without).unwrap();
        assert_eq!(corner(&without).0, 400, "the pixels are not turned");
        assert!(has(&bytes, &ICC[12 + 2..]) && has(&bytes, b"JFIF") && has(&bytes, b"Orchard"));
        for gone in [
            &b"Home!"[..],
            b"SECRET",
            b"UNIQUE",
            b"USER-COMMENT",
            b"THUMBNAIL",
            b"xmpmeta",
            b"IPTC",
            b"SECOND-PICTURE",
            b"COMMENT",
            b"MOTIONVIDEO",
        ] {
            assert!(!has(&bytes, gone), "{}", String::from_utf8_lossy(gone));
        }
        assert_eq!(
            &bytes[bytes.len() - 2..],
            [0xff, 0xd9],
            "nothing follows the end of the picture"
        );
        let exif = exif_of(&without, Keep::Camera).unwrap();
        assert_eq!(
            (exif.orientation(), exif.date_original().as_deref()),
            (Some(6), Some(DATE))
        );

        let none = copy(Metadata::None).unwrap();
        let bytes = std::fs::read(&none).unwrap();
        for gone in [
            &b"Orchard"[..],
            b"Home!",
            b"SECRET",
            b"THUMBNAIL",
            b"xmpmeta",
            b"MOTIONVIDEO",
            DATE.as_bytes(),
        ] {
            assert!(!has(&bytes, gone), "{}", String::from_utf8_lossy(gone));
        }
        assert!(has(&bytes, &ICC[12 + 2..]));
        let exif = exif_of(&none, Keep::Camera).unwrap();
        assert_eq!((exif.orientation(), exif.date_original()), (Some(6), None));
        assert_eq!(corner(&none).0, 400);
        // The time of the file would give the date away.
        let age = std::fs::metadata(&none)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed();
        assert!(age.is_ok_and(|age| age < Duration::from_secs(3600)));
        // A picture that stands upright needs no EXIF at all.
        std::fs::write(&source, phone_jpeg(40, 20, 1, &phone_exif(1))).unwrap();
        let upright = make(&source, out.path(), copy_action(Metadata::None))
            .unwrap()
            .path;
        assert!(
            exif_of(&upright, Keep::Camera).is_some_and(|e| e.orientation() == Some(1))
                || exif_of(&upright, Keep::Camera).is_none()
        );
    }

    #[test]
    fn exif_that_cannot_be_read_is_an_error_for_copies_and_a_note_for_exports() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let source = dir.path().join("a.jpg");
        let broken: [&[u8]; 3] = [
            b"MM\0*\0\0\0\x08\xff\xff",
            b"junk that is no TIFF block at all",
            // A first folder that claims a thousand entries in a short block.
            b"II*\0\x08\0\0\0\xe8\x03\x12\x01\x03\0\x01\0\0\0\x06\0",
        ];
        for exif in broken {
            std::fs::write(&source, phone_jpeg(40, 20, 6, exif)).unwrap();
            for metadata in [Metadata::WithoutLocation, Metadata::None] {
                let result = make(&source, out.path(), copy_action(metadata));
                assert!(
                    matches!(result, Err(ConvertError::Damaged(_))),
                    "{exif:?} {metadata:?}: {result:?}"
                );
            }
            let result = make(&source, out.path(), jpeg_action(None)).unwrap();
            assert_eq!(result.notes, [Note::MetadataUnreadable]);
        }
        assert!(
            files(out.path()).iter().all(|n| n.starts_with("result")),
            "{:?}",
            files(out.path())
        );
        assert_eq!(files(out.path()).len(), 3, "only the exports exist");
        // Without any EXIF there is nothing to read, and nothing is wrong.
        let plain = phone_jpeg(40, 20, 1, &phone_exif(1));
        let at = plain.windows(6).position(|w| w == b"Exif\0\0").unwrap() - 4;
        let length = usize::from(u16::from_be_bytes([plain[at + 2], plain[at + 3]]));
        let mut without = plain.clone();
        without.drain(at..at + 2 + length);
        std::fs::write(&source, without).unwrap();
        assert!(make(&source, out.path(), copy_action(Metadata::None)).is_ok());
    }

    #[test]
    fn heic_pictures_keep_their_date_and_a_deep_picture_says_what_it_loses() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let at = dir.path();
        sideways(&at.join("in.jpg"));
        tool("heif-enc", &["-q", "90", "in.jpg", "-o", "a.heic"], at);
        assert!(
            has(&std::fs::read(at.join("a.heic")).unwrap(), b"MM\0*"),
            "the test file has EXIF"
        );
        let result = make(&at.join("a.heic"), out.path(), jpeg_action(None)).unwrap();
        let (w, h, top, bottom) = corner(&result.path);
        assert_eq!((w, h), (200, 400));
        assert!(red(top) && blue(bottom), "{top:?} {bottom:?}");
        let exif = exif_of(&result.path, Keep::Camera).unwrap();
        assert_eq!(
            (exif.orientation(), exif.date_original().as_deref()),
            (Some(1), Some(DATE))
        );
        assert!(result.notes.is_empty());
        // The same bytes, when copied; and nothing is promised that needs encoding again.
        let kept = make(&at.join("a.heic"), out.path(), copy_action(Metadata::Keep)).unwrap();
        assert_eq!(
            std::fs::read(kept.path).unwrap(),
            std::fs::read(at.join("a.heic")).unwrap()
        );
        assert!(matches!(
            make(&at.join("a.heic"), out.path(), copy_action(Metadata::None)),
            Err(ConvertError::NotPossible(_))
        ));
        assert!(matches!(
            make(
                &at.join("a.heic"),
                out.path(),
                copy_action(Metadata::WithoutLocation)
            ),
            Err(ConvertError::NotPossible(_))
        ));

        // 16 bit in, 10 bit HEIC, 8 bit JPEG out.
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "gradients=size=64x64:duration=0.1",
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb48be",
                "deep.png",
            ],
            at,
        );
        tool("heif-enc", &["-q", "50", "deep.png", "-o", "deep.heic"], at);
        for name in ["deep.png", "deep.heic"] {
            let result = make(&at.join(name), out.path(), jpeg_action(None)).unwrap();
            assert_eq!(result.notes, [Note::ColorDepthReduced], "{name}");
        }
        image::RgbImage::new(8, 8)
            .save(at.join("flat.png"))
            .unwrap();
        assert!(
            make(&at.join("flat.png"), out.path(), jpeg_action(None))
                .unwrap()
                .notes
                .is_empty()
        );
    }

    #[test]
    fn videos_become_small_upright_mp4s_with_only_their_date() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let at = dir.path();
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x160:rate=10:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-c:v",
                "mpeg4",
                "base.mp4",
            ],
            at,
        );
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-display_rotation",
                "90",
                "-i",
                "base.mp4",
                "-c",
                "copy",
                "-movflags",
                "use_metadata_tags",
                "-metadata",
                "creation_time=2023-01-02T03:04:05Z",
                "-metadata",
                "location=+12.3456+045.6789/",
                "-metadata",
                "title=Holiday",
                "turned.mov",
            ],
            at,
        );
        let seen = std::cell::RefCell::new(Vec::new());
        let action = Action::ToMp4 {
            quality: Quality::Small,
            longest_side: Some(100),
        };
        let result = convert(
            &job(&at.join("turned.mov"), out.path(), action),
            &GO,
            &mut |p| seen.borrow_mut().push(p),
        )
        .unwrap();
        let info = json(&result.path);
        let streams = info["streams"].as_array().unwrap();
        let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        // Turned by the player before, now turned in the pixels: 320x160 lying down is 160x320 upright.
        assert_eq!(
            (video["width"].as_u64(), video["height"].as_u64()),
            (Some(50), Some(100))
        );
        assert!(
            video["side_data_list"]
                .as_array()
                .is_none_or(|d| d.iter().all(|x| x["side_data_type"] != "Display Matrix"))
        );
        assert_eq!(
            (video["codec_name"].as_str(), video["pix_fmt"].as_str()),
            (Some("h264"), Some("yuv420p"))
        );
        assert!(streams.iter().any(|s| s["codec_name"] == "aac"));
        let tags = info["format"]["tags"].as_object().unwrap();
        assert!(
            tags["creation_time"]
                .as_str()
                .unwrap()
                .starts_with("2023-01-02T03:04:05")
        );
        assert!(
            !tags.contains_key("location") && !tags.contains_key("title"),
            "{tags:?}"
        );
        let bytes = std::fs::read(&result.path).unwrap();
        let at_of = |tag: &[u8]| bytes.windows(4).position(|w| w == tag).unwrap();
        assert!(at_of(b"moov") < at_of(b"mdat"), "faststart");
        let seen = seen.into_inner();
        assert!(
            seen.windows(2).all(|w| w[0] <= w[1]) && seen.last() == Some(&1.0),
            "{seen:?}"
        );
        assert!(result.notes.is_empty());
        assert_eq!(files(out.path()), ["result.mp4"]);
        // A file that is called MOV is read as one, and not as whatever its contents look like.
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-i",
                "base.mp4",
                "-c",
                "copy",
                "-f",
                "matroska",
                "disguised.mov",
            ],
            at,
        );
        let result = make(&at.join("disguised.mov"), out.path(), action);
        assert!(
            matches!(result, Err(ConvertError::Damaged(_))),
            "{result:?}"
        );
    }

    #[test]
    fn hdr_becomes_normal_8_bit_with_an_honest_note() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x96:rate=10:duration=1",
                "-vf",
                "format=yuv420p10le",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p10le",
                "-x264-params",
                "colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc",
                "hdr.mov",
            ],
            dir.path(),
        );
        let source = dir.path().join("hdr.mov");
        assert_eq!(json(&source)["streams"][0]["pix_fmt"], "yuv420p10le");
        let action = Action::ToMp4 {
            quality: Quality::Balanced,
            longest_side: None,
        };
        let result = make(&source, out.path(), action).unwrap();
        assert_eq!(result.notes, [Note::ToneMapped]);
        let info = json(&result.path);
        assert_eq!(info["streams"][0]["pix_fmt"], "yuv420p");
        assert_eq!(info["streams"][0]["color_transfer"], "bt709");
        // The same depth without HDR loses only the depth.
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x96:rate=10:duration=1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p10le",
                "deep.mov",
            ],
            dir.path(),
        );
        let deep = make(&dir.path().join("deep.mov"), out.path(), action).unwrap();
        assert_eq!(deep.notes, [Note::ColorDepthReduced]);
        // Without the filters the same video still converts, and says what is wrong with it.
        let mut limited = Tools::probe(tools().path.clone());
        limited.can.tone_mapping = false;
        let result = convert_with(
            &limited,
            &job(&source, out.path(), action),
            &GO,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.notes, [Note::HdrNotToneMapped]);
        assert_eq!(json(&result.path)["streams"][0]["pix_fmt"], "yuv420p");
    }

    #[test]
    fn mov_copies_lose_every_location_entry_or_everything() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let at = dir.path();
        let places = [
            "location",
            "location-eng",
            "com.apple.quicktime.location.ISO6709",
            "com.apple.quicktime.location.accuracy.horizontal",
            "com.apple.quicktime.location.name",
            "Location-Extra",
        ];
        let mut args = vec![
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=10:duration=1",
            "-c:v",
            "mpeg4",
            "-movflags",
            "use_metadata_tags",
            "-metadata",
            "creation_time=2023-01-02T03:04:05Z",
            "-metadata",
            "title=Holiday",
            "-metadata",
            "com.apple.quicktime.make=Apple",
        ];
        let values: Vec<String> = places.iter().map(|p| format!("{p}=+12.3+45.6/")).collect();
        for value in &values {
            args.extend(["-metadata", value]);
        }
        args.push("v.mov");
        tool("ffmpeg", &args, at);
        let tags = |path: &Path| json(path)["format"]["tags"].as_object().unwrap().clone();
        let source = tags(&at.join("v.mov"));
        let found = source
            .keys()
            .filter(|k| {
                k.to_lowercase().starts_with("location")
                    || k.starts_with("com.apple.quicktime.location.")
            })
            .count();
        assert!(found >= 4, "the test file has location entries: {source:?}");
        let copy =
            |metadata| make(&at.join("v.mov"), out.path(), copy_action(metadata)).map(|r| r.path);
        let kept = tags(&copy(Metadata::Keep).unwrap());
        assert!(kept.keys().any(|k| k.contains("location")), "{kept:?}");
        let no_place = tags(&copy(Metadata::WithoutLocation).unwrap());
        assert!(
            !no_place
                .keys()
                .any(|k| k.to_lowercase().contains("location")),
            "{no_place:?}"
        );
        assert!(
            no_place.contains_key("creation_time")
                && no_place["title"] == "Holiday"
                && no_place.contains_key("com.apple.quicktime.make"),
            "{no_place:?}"
        );
        let none = tags(&copy(Metadata::None).unwrap());
        let allowed = ["major_brand", "minor_version", "compatible_brands"];
        assert!(
            none.keys().all(|k| allowed.contains(&k.as_str())),
            "{none:?}"
        );
        let stream = &json(&copy(Metadata::None).unwrap())["streams"][0]["tags"];
        assert!(
            stream.get("creation_time").is_none() && stream.get("encoder").is_none(),
            "{stream}"
        );
    }

    #[test]
    fn broken_files_and_missing_programs_are_errors_without_leftovers() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let at = dir.path();
        let whole = sideways(&at.join("whole.jpg"));
        std::fs::write(at.join("cut.jpg"), &whole[..whole.len() / 2]).unwrap();
        std::fs::write(at.join("noise.heic"), vec![7u8; 5000]).unwrap();
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x64:rate=10:duration=1",
                "-c:v",
                "mpeg4",
                "ok.mov",
            ],
            at,
        );
        let ok = std::fs::read(at.join("ok.mov")).unwrap();
        std::fs::write(at.join("cut.mov"), &ok[..ok.len() / 2]).unwrap();
        std::fs::write(at.join("empty.mp4"), b"").unwrap();
        for name in ["cut.jpg", "noise.heic"] {
            assert!(
                make(&at.join(name), out.path(), jpeg_action(None)).is_err(),
                "{name}"
            );
        }
        let video = Action::ToMp4 {
            quality: Quality::Small,
            longest_side: None,
        };
        for name in ["cut.mov", "empty.mp4"] {
            assert!(
                make(&at.join(name), out.path(), video).is_err(),
                "{name} video"
            );
            assert!(
                make(&at.join(name), out.path(), copy_action(Metadata::None)).is_err(),
                "{name} copy"
            );
        }
        // A JPEG that is cut off is neither exported nor copied, with or without changes.
        for metadata in [Metadata::Keep, Metadata::None, Metadata::WithoutLocation] {
            assert!(
                make(&at.join("cut.jpg"), out.path(), copy_action(metadata)).is_err(),
                "{metadata:?}"
            );
        }
        assert!(make(&at.join("missing.jpg"), out.path(), jpeg_action(None)).is_err());
        assert!(
            make(at, out.path(), jpeg_action(None)).is_err(),
            "a folder is no source"
        );
        assert!(files(out.path()).is_empty(), "{:?}", files(out.path()));

        // A computer without the programs says which one is missing.
        tool("heif-enc", &["-q", "50", "whole.jpg", "-o", "ok.heic"], at);
        let empty = tempfile::tempdir().unwrap();
        let bare = Tools::probe(empty.path().into());
        let with = |source: &str, action| {
            convert_with(
                &bare,
                &job(&at.join(source), out.path(), action),
                &GO,
                &mut |_| {},
            )
        };
        assert!(matches!(
            with("ok.mov", video),
            Err(ConvertError::MissingTool(_))
        ));
        assert!(matches!(
            with("ok.mov", copy_action(Metadata::None)),
            Err(ConvertError::MissingTool(_))
        ));
        assert!(matches!(
            with("ok.heic", jpeg_action(None)),
            Err(ConvertError::MissingTool("heif-dec"))
        ));
        assert!(
            with("whole.jpg", jpeg_action(None)).is_ok(),
            "pictures need no program"
        );
        let mut half = Tools::probe(tools().path.clone());
        half.can.aac = false;
        assert!(
            convert_with(
                &half,
                &job(&at.join("ok.mov"), out.path(), video),
                &GO,
                &mut |_| {}
            )
            .is_ok(),
            "no audio, no AAC needed"
        );
        assert!(
            files(out.path()).iter().all(|n| n.starts_with("result")),
            "{:?}",
            files(out.path())
        );
    }

    #[test]
    fn hostile_names_never_leave_the_output_or_become_options() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let at = dir.path();
        let odd = "-i\nname \u{202E}gpj.jpg";
        sideways(&at.join(odd));
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x64:rate=10:duration=1",
                "-c:v",
                "mpeg4",
                "./-i.mov",
            ],
            at,
        );
        let names = [
            "../../escape",
            "-i.jpg",
            "a\nb",
            "con",
            &"é".repeat(400),
            "x\u{202E}gpj",
            "...",
            "",
            "\u{E0041}",
        ];
        for name in names {
            let mut j = job(&at.join(odd), out.path(), jpeg_action(Some(64)));
            j.name = name.into();
            let result = convert(&j, &GO, &mut |_| {}).unwrap();
            assert_eq!(
                result.path.parent().unwrap(),
                out.path().canonicalize().unwrap()
            );
            assert!(result.path.file_name().unwrap().len() <= 200);
        }
        assert_eq!(files(out.path()).len(), names.len());
        assert!(!out.path().parent().unwrap().join("escape.jpg").exists());
        let video = Action::ToMp4 {
            quality: Quality::Small,
            longest_side: Some(32),
        };
        assert!(make(&at.join("-i.mov"), out.path(), video).is_ok());
        assert!(
            make(Path::new("-i.mov"), out.path(), video).is_err(),
            "relative names are looked up here, and are not there"
        );
    }

    #[test]
    fn nothing_is_written_into_an_archive_and_nothing_changes_in_it() {
        let src = tempfile::tempdir().unwrap();
        let bytes = sideways(&src.path().join("a.jpg"));
        let (archive, _) = archive_with(&[("DCIM/100APPLE/IMG_1.JPG", &bytes, None)]);
        let source = archive.path().join("DCIM/100APPLE/IMG_1.JPG");
        std::fs::create_dir_all(archive.path().join("fresh/folder")).unwrap();
        let before_with_folders = snapshot(archive.path());
        for output in [
            archive.path().to_path_buf(),
            archive.path().join("DCIM"),
            archive.path().join("fresh/folder"),
            archive.path().join("DCIM/../DCIM"),
        ] {
            let result = make(&source, &output, jpeg_action(None));
            assert!(
                matches!(
                    result,
                    Err(ConvertError::Output(OutputError::InsideArchive(_)))
                ),
                "{output:?}"
            );
        }
        let link = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(archive.path().join("DCIM"), link.path().join("in")).unwrap();
        assert!(matches!(
            make(&source, &link.path().join("in"), jpeg_action(None)),
            Err(ConvertError::Output(OutputError::InsideArchive(_)))
        ));
        // A second copy of the archive is no place for results either.
        std::fs::create_dir_all(link.path().join("copy/.orchard")).unwrap();
        assert!(matches!(
            make(&source, &link.path().join("copy"), jpeg_action(None)),
            Err(ConvertError::Output(OutputError::InsideArchive(_)))
        ));
        assert_eq!(snapshot(archive.path()), before_with_folders);
        // Reading from the archive into a folder elsewhere is the point.
        let out = tempfile::tempdir().unwrap();
        for action in [
            jpeg_action(None),
            copy_action(Metadata::None),
            copy_action(Metadata::WithoutLocation),
            copy_action(Metadata::Keep),
        ] {
            make(&source, out.path(), action).unwrap();
        }
        assert_eq!(snapshot(archive.path()), before_with_folders);
    }

    #[test]
    fn a_read_only_or_full_output_fails_cleanly() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let source = dir.path().join("a.jpg");
        sideways(&source);
        if is_root() {
            skipped(
                "read-only output",
                "running as root, permissions do not apply",
            );
        } else {
            std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
            let result = make(&source, out.path(), jpeg_action(None));
            std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                matches!(&result, Err(ConvertError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied),
                "{result:?}"
            );
            assert!(files(out.path()).is_empty());
        }
        let Some((_turn, full)) = full_folder() else {
            return skipped("full output", "there is no small file system");
        };
        for action in [jpeg_action(None), copy_action(Metadata::Keep)] {
            let result = make(&source, full.path(), action);
            assert!(
                matches!(&result, Err(ConvertError::Io(e)) if e.kind() == io::ErrorKind::StorageFull),
                "{result:?}"
            );
        }
        assert_eq!(files(full.path()), ["filler"]);
    }

    #[test]
    fn stopping_ends_the_encoder_within_a_second_and_leaves_nothing() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1280x720:rate=30:duration=30",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "long.mp4",
            ],
            dir.path(),
        );
        let stop = AtomicBool::new(false);
        let stopped_at = std::cell::Cell::new(None);
        let action = Action::ToMp4 {
            quality: Quality::High,
            longest_side: None,
        };
        let result = convert(
            &job(&dir.path().join("long.mp4"), out.path(), action),
            &stop,
            &mut |p| {
                if p > 0.0 && stopped_at.get().is_none() {
                    stopped_at.set(Some(Instant::now()));
                    stop.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(matches!(result, Err(ConvertError::Stopped)), "{result:?}");
        let late = stopped_at.get().expect("progress was reported").elapsed();
        assert!(late < Duration::from_secs(1), "{late:?}");
        assert!(files(out.path()).is_empty());
        // Before the start and between the steps of a picture, too.
        let picture = dir.path().join("a.jpg");
        sideways(&picture);
        let stopped = AtomicBool::new(true);
        assert!(matches!(
            convert(
                &job(&picture, out.path(), jpeg_action(None)),
                &stopped,
                &mut |_| {}
            ),
            Err(ConvertError::Stopped)
        ));
        let out_dir = Output::open(out.path(), &[&picture]).unwrap();
        let mut partial = out_dir.partial(".jpg").unwrap();
        assert!(matches!(
            rewrite_jpeg(&picture, &mut partial, Metadata::None, &stopped),
            Err(ConvertError::Stopped)
        ));
        assert!(matches!(
            to_jpeg(tools(), &picture, "jpg", &mut partial, 80, None, &stopped),
            Err(ConvertError::Stopped)
        ));
        drop(partial);
        assert!(files(out.path()).is_empty());
    }

    #[test]
    fn a_result_that_does_not_read_back_as_intended_is_not_published() {
        let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let picture = dir.path().join("a.jpg");
        let bytes = sideways(&picture);
        let output = Output::open(out.path(), &[&picture]).unwrap();
        let write = |content: &[u8]| {
            let mut partial = output.partial(".jpg").unwrap();
            partial.file.write_all(content).unwrap();
            partial
        };
        let good = write(&bytes);
        assert!(verify(tools(), &output, &good, "jpg", false, None, &GO).is_ok());
        let hash = hex(&Sha256::digest(&bytes));
        assert!(
            verify(
                tools(),
                &output,
                &good,
                "jpg",
                false,
                Some((hash.clone(), bytes.len() as u64)),
                &GO
            )
            .is_ok()
        );
        let wrong = Some(("0".repeat(64), bytes.len() as u64));
        assert!(
            verify(tools(), &output, &good, "jpg", false, wrong, &GO).is_err(),
            "other bytes than the source's"
        );
        // Not the kind of file that was asked for, cut off, or no picture inside.
        assert!(
            verify(
                tools(),
                &output,
                &write(b"GIF89a....................."),
                "jpg",
                false,
                None,
                &GO
            )
            .is_err()
        );
        assert!(
            verify(
                tools(),
                &output,
                &write(&bytes[..bytes.len() / 2]),
                "jpg",
                false,
                None,
                &GO
            )
            .is_err(),
            "cut off"
        );
        assert!(
            verify(
                tools(),
                &output,
                &write(&bytes[..60]),
                "jpg",
                false,
                None,
                &GO
            )
            .is_err()
        );
        assert!(
            verify(
                tools(),
                &output,
                &write(&[0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xd9]),
                "jpg",
                false,
                None,
                &GO
            )
            .is_err()
        );
        assert!(verify(tools(), &output, &write(b"short"), "mp4", false, None, &GO).is_err());
        // The name was given to another file in between.
        let swapped = write(&bytes);
        std::fs::remove_file(out.path().join(&swapped.name)).unwrap();
        std::fs::write(out.path().join(&swapped.name), &bytes).unwrap();
        assert!(verify(tools(), &output, &swapped, "jpg", false, None, &GO).is_err());
        drop((good, swapped));
        assert!(
            files(out.path()).is_empty()
                || files(out.path())
                    .iter()
                    .all(|n| n.starts_with(".orchard-partial-"))
        );
    }
}
