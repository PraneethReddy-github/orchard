//! Small pictures of photos and videos.
//!
//! Every input is untrusted. Common formats are decoded by memory-safe code in this
//! process. The rest goes to external programs that run without a shell, with limits
//! on time, memory and output.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader, Limits, Rgb, RgbImage};
use rustix::process::{Pid, Resource, Rlimit, Signal, kill_process_group, prlimit};

use crate::media::{Format, extension, format, is_raw};

const PATIENCE: Duration = Duration::from_secs(20);
const MEMORY: u64 = 4 << 30;
/// Largest side of an accepted picture. A 48 megapixel photo has 8064.
const MAX_SIDE: u32 = 30_000;
const MAX_DECODED: u64 = 512 << 20;
const MAX_OUTPUT: u64 = 256 << 20;

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error("{0} is needed to show this format")]
    MissingTool(&'static str),
    #[error("this format cannot be shown")]
    Unsupported,
    #[error("the file is damaged, or this computer cannot read its format")]
    Damaged(String),
    #[error("decoding took too long")]
    TooSlow,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Renders a picture as JPEG that fits into a square of `side` pixels.
pub fn render(source: &Path, side: u32) -> Result<Vec<u8>, PreviewError> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    encode(picture(source, side, &path)?.image, side, 82, None)
}

/// A decoded picture and the color profile that came with it.
pub(crate) struct Decoded {
    pub image: DynamicImage,
    pub icc: Option<Vec<u8>>,
}

/// The first picture of a file, upright. Videos give a frame that fits `side`.
/// The programs are looked up in `path` only.
pub(crate) fn picture(source: &Path, side: u32, path: &OsStr) -> Result<Decoded, PreviewError> {
    let name = source.to_string_lossy();
    let mut file = File::open(source)?;
    // Raw files are TIFF files whose first picture is sensor data or a tiny icon.
    let embedded = if is_raw(&name) {
        embedded_jpeg(&mut file)?
    } else {
        None
    };
    file.seek(SeekFrom::Start(0))?;
    let picture = if let Some(embedded) = embedded {
        decode_with_profile(Cursor::new(embedded))?.ok_or(PreviewError::Unsupported)?
    } else if let Some(picture) = decode_with_profile(BufReader::new(&file))? {
        picture
    } else if matches!(extension(&name).as_str(), "heic" | "heif" | "avif") {
        let folder = tempfile::tempdir()?;
        let out = folder.path().join("out.png");
        run(
            path,
            "heif-dec",
            &[OsStr::new("--quiet"), source.as_ref(), out.as_ref()],
        )?;
        // A file with several pictures gives several numbered results.
        let first = File::open(&out).or_else(|_| File::open(folder.path().join("out-1.png")))?;
        decode_with_profile(BufReader::new(first))?
            .ok_or_else(|| PreviewError::Damaged("no picture came out".into()))?
    } else if format(&name) == Format::Video {
        let mut input = OsStr::new("file:").to_owned();
        input.push(source);
        let scale = format!("scale={side}:{side}:force_original_aspect_ratio=decrease");
        let png = run(
            path,
            "ffmpeg",
            &[
                "-nostdin".as_ref(),
                "-loglevel".as_ref(),
                "error".as_ref(),
                "-protocol_whitelist".as_ref(),
                "file".as_ref(),
                "-threads".as_ref(),
                "2".as_ref(),
                "-i".as_ref(),
                input.as_ref(),
                "-an".as_ref(),
                "-frames:v".as_ref(),
                "1".as_ref(),
                "-vf".as_ref(),
                scale.as_ref(),
                "-f".as_ref(),
                "image2pipe".as_ref(),
                "-c:v".as_ref(),
                "png".as_ref(),
                "pipe:1".as_ref(),
            ],
        )?;
        decode_with_profile(Cursor::new(png))?
            .ok_or_else(|| PreviewError::Damaged("the video has no picture".into()))?
    } else {
        return Err(PreviewError::Unsupported);
    };
    Ok(picture)
}

/// Shrinks a picture that is in memory already.
pub fn small(bytes: &[u8], side: u32) -> Result<Vec<u8>, PreviewError> {
    let picture = decode(Cursor::new(bytes))?.ok_or(PreviewError::Unsupported)?;
    encode(picture, side, 82, None)
}

/// Returns nothing if the contents are of no kind that is decoded here.
fn decode(input: impl io::BufRead + Seek) -> Result<Option<DynamicImage>, PreviewError> {
    Ok(decode_with_profile(input)?.map(|decoded| decoded.image))
}

fn decode_with_profile(input: impl io::BufRead + Seek) -> Result<Option<Decoded>, PreviewError> {
    let mut reader = ImageReader::new(input).with_guessed_format()?;
    if reader.format().is_none() {
        return Ok(None);
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODED);
    reader.limits(limits);
    let damaged = |error: image::ImageError| PreviewError::Damaged(error.to_string());
    let mut decoder = match reader.into_decoder() {
        Ok(decoder) => decoder,
        // Raw files look like TIFF until their contents are read.
        Err(image::ImageError::Unsupported(_)) => return Ok(None),
        Err(error) => return Err(damaged(error)),
    };
    // The limits above bind only some decoders, and a tiny file can claim any size.
    if decoder.total_bytes() > MAX_DECODED {
        return Err(PreviewError::Damaged("the picture is too large".into()));
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let icc = decoder.icc_profile().ok().flatten();
    let mut image = DynamicImage::from_decoder(decoder).map_err(damaged)?;
    image.apply_orientation(orientation);
    Ok(Some(Decoded { image, icc }))
}

/// Takes the picture, so that a picture that needs no change is not copied.
pub(crate) fn encode(
    picture: DynamicImage,
    side: u32,
    quality: u8,
    icc: Option<Vec<u8>>,
) -> Result<Vec<u8>, PreviewError> {
    let small = if picture.width() > side || picture.height() > side {
        picture.thumbnail(side, side)
    } else {
        picture
    };
    let flat = if small.color().has_alpha() {
        // JPEG has no transparency, so what shines through becomes white.
        let mut flat = RgbImage::new(small.width(), small.height());
        for (to, from) in flat.pixels_mut().zip(small.to_rgba8().pixels()) {
            let [r, g, b, a] = from.0.map(u32::from);
            *to = Rgb([r, g, b].map(|c| ((c * a + 255 * (255 - a)) / 255) as u8));
        }
        flat
    } else {
        small.into_rgb8()
    };
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, quality);
    // The pixels are RGB now, so a profile for gray or print colors would falsify them.
    if let Some(icc) = icc.filter(|icc| icc.get(16..20) == Some(b"RGB ")) {
        // A profile the encoder refuses is dropped, the picture is still fine.
        let _ = encoder.set_icc_profile(icc);
    }
    encoder
        .encode_image(&flat)
        .map_err(|e| PreviewError::Damaged(e.to_string()))?;
    Ok(jpeg)
}

/// Runs a decoder that reads one file and answers on standard output or in a file.
fn run(path: &OsStr, program: &'static str, args: &[&OsStr]) -> Result<Vec<u8>, PreviewError> {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", path)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => PreviewError::MissingTool(program),
            _ => error.into(),
        })?;
    let pid = Pid::from_child(&child);
    for (resource, most) in [(Resource::As, MEMORY), (Resource::Fsize, MAX_OUTPUT)] {
        let limit = Rlimit {
            current: Some(most),
            maximum: Some(most),
        };
        // Without its limits the program must not run.
        if let Err(error) = prlimit(Some(pid), resource, limit) {
            let _ = kill_process_group(pid, Signal::KILL);
            let _ = child.wait();
            return Err(io::Error::from(error).into());
        }
    }
    let output = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(output) = output {
            // Stopping early closes the pipe, which ends a program that writes too much.
            output.take(MAX_OUTPUT).read_to_end(&mut bytes)?;
        }
        Ok::<_, io::Error>(bytes)
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if started.elapsed() > PATIENCE {
            let _ = kill_process_group(pid, Signal::KILL);
            child.wait()?;
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let bytes = reader
        .join()
        .map_err(|_| io::Error::other("the output could not be read"))??;
    match status {
        None => Err(PreviewError::TooSlow),
        Some(status) if status.success() => Ok(bytes),
        Some(status) => Err(PreviewError::Damaged(format!("{program} {status}"))),
    }
}

/// Finds the largest JPEG inside a TIFF based raw file, which cameras store for viewing.
fn embedded_jpeg(file: &mut File) -> io::Result<Option<Vec<u8>>> {
    let length = file.metadata()?.len();
    if length < 8 {
        return Ok(None);
    }
    let mut head = [0; 8];
    file.read_exact(&mut head)?;
    let little = match &head[..4] {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return Ok(None),
    };
    let mut tiff = Tiff { file, little };
    let mut folders = vec![u64::from(tiff.u32(&head[4..8]))];
    let mut best: Option<(u64, u64)> = None;
    // Real files have a handful of folders. The limit ends loops in hostile ones.
    let mut visited = 0;
    while let Some(at) = folders.pop() {
        visited += 1;
        if at == 0 || at >= length || visited > 32 {
            continue;
        }
        let Ok(entries) = tiff.folder(at) else {
            continue;
        };
        folders.extend(entries.next);
        folders.extend(entries.children);
        if let Some((start, size)) = entries.jpeg
            && size <= MAX_OUTPUT
            && start.checked_add(size).is_some_and(|end| end <= length)
            && best.is_none_or(|(_, other)| size > other)
        {
            best = Some((start, size));
        }
    }
    let Some((start, size)) = best else {
        return Ok(None);
    };
    let mut jpeg = vec![0; size as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut jpeg)?;
    Ok(Some(jpeg))
}

struct Tiff<'a> {
    file: &'a mut File,
    little: bool,
}

#[derive(Default)]
struct Entries {
    children: Vec<u64>,
    next: Option<u64>,
    jpeg: Option<(u64, u64)>,
}

impl Tiff<'_> {
    fn u16(&self, b: &[u8]) -> u16 {
        let b = [b[0], b[1]];
        if self.little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        }
    }

    fn u32(&self, b: &[u8]) -> u32 {
        let b = [b[0], b[1], b[2], b[3]];
        if self.little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    }

    fn folder(&mut self, at: u64) -> io::Result<Entries> {
        const SUB_FOLDERS: u16 = 330;
        const COMPRESSION: u16 = 259;
        const STRIP_OFFSETS: u16 = 273;
        const STRIP_SIZES: u16 = 279;
        const PREVIEW_START: u16 = 513;
        const PREVIEW_SIZE: u16 = 514;
        const PHOTOMETRIC: u16 = 262;

        let mut count = [0; 2];
        self.file.seek(SeekFrom::Start(at))?;
        self.file.read_exact(&mut count)?;
        let mut table = vec![0; usize::from(self.u16(&count)) * 12];
        self.file.read_exact(&mut table)?;
        let mut next = [0; 4];
        self.file.read_exact(&mut next)?;

        let mut found = Entries {
            next: Some(u64::from(self.u32(&next))),
            ..Entries::default()
        };
        let (mut start, mut size, mut compression, mut viewable) = (None, None, 0, true);
        for entry in table.chunks_exact(12) {
            let (tag, kind) = (self.u16(entry), self.u16(&entry[2..]));
            let (count, value) = (self.u32(&entry[4..]), self.u32(&entry[8..]));
            let short = self.u16(&entry[8..]);
            match tag {
                SUB_FOLDERS if count == 1 => found.children.push(value.into()),
                SUB_FOLDERS if count <= 16 => {
                    let mut list = vec![0; count as usize * 4];
                    self.file.seek(SeekFrom::Start(value.into()))?;
                    self.file.read_exact(&mut list)?;
                    for offset in list.chunks_exact(4) {
                        found.children.push(self.u32(offset).into());
                    }
                }
                COMPRESSION => compression = short,
                // Sensor data and transparency masks can also be stored as JPEG.
                PHOTOMETRIC => viewable = short <= 6,
                STRIP_OFFSETS | PREVIEW_START if count == 1 => start = Some(value),
                STRIP_SIZES | PREVIEW_SIZE if count == 1 => {
                    size = Some(if kind == 3 { short.into() } else { value });
                }
                _ => {}
            }
        }
        if viewable
            && matches!(compression, 6 | 7)
            && let (Some(start), Some(size)) = (start, size)
        {
            found.jpeg = Some((start.into(), size.into()));
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Red on the left, blue on the right.
    fn two_colors(width: u32, height: u32) -> DynamicImage {
        RgbImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                Rgb([250, 0, 0])
            } else {
                Rgb([0, 0, 250])
            }
        })
        .into()
    }

    fn size_and_corner(jpeg: &[u8]) -> ((u32, u32), [u8; 3]) {
        let picture = image::load_from_memory(jpeg).unwrap().to_rgb8();
        (picture.dimensions(), picture.get_pixel(2, 2).0)
    }

    fn is_red([r, g, b]: [u8; 3]) -> bool {
        r > 200 && g < 60 && b < 60
    }

    fn jpeg(picture: &DynamicImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        picture
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
            .unwrap();
        bytes
    }

    fn tool(program: &str, args: &[&str], dir: &Path) {
        let done = Command::new(program)
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    #[test]
    fn a_color_profile_for_other_colors_is_left_out() {
        let picture = || DynamicImage::ImageRgb8(RgbImage::new(4, 4));
        for (space, is_kept) in [(b"RGB ", true), (b"GRAY", false), (b"CMYK", false)] {
            let profile = [&[b'P'; 16][..], space].concat();
            let made = encode(picture(), 4, 80, Some(profile)).unwrap();
            assert_eq!(made.windows(4).any(|w| w == space), is_kept);
        }
    }

    #[test]
    fn pictures_shrink_turn_upright_and_lose_transparency() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.HEIC");
        // A JPEG with a wrong extension, held sideways: the right side of the camera is up.
        let mut bytes = jpeg(&two_colors(400, 200));
        let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        bytes.splice(2..2, exif.iter().copied());
        std::fs::write(&path, bytes).unwrap();
        let (size, corner) = size_and_corner(&render(&path, 100).unwrap());
        assert_eq!(size, (50, 100));
        assert!(is_red(corner), "{corner:?}");

        let path = dir.path().join("a.png");
        image::RgbaImage::new(20, 10).save(&path).unwrap();
        let (size, corner) = size_and_corner(&render(&path, 100).unwrap());
        assert_eq!((size, corner), ((20, 10), [255; 3]), "never enlarged");
    }

    #[test]
    fn photos_and_videos_of_the_device_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        two_colors(640, 320).save(at.join("in.png")).unwrap();
        tool("heif-enc", &["-q", "90", "in.png", "-o", "a.heic"], at);
        tool(
            "ffmpeg",
            &[
                "-loglevel",
                "error",
                "-loop",
                "1",
                "-i",
                "in.png",
                "-t",
                "0.2",
                "-c:v",
                "mpeg4",
                "-q:v",
                "2",
                "a.mov",
            ],
            at,
        );
        for name in ["a.heic", "a.mov"] {
            let (size, corner) = size_and_corner(&render(&at.join(name), 160).unwrap());
            assert_eq!(size, (160, 80), "{name}");
            assert!(is_red(corner), "{name} {corner:?}");
        }
    }

    #[test]
    fn a_raw_photo_shows_its_embedded_preview() {
        let preview = jpeg(&two_colors(300, 100));
        // One folder for the sensor data that names a second one with the preview.
        let folder = |entries: &[(u16, u16, u32)]| {
            let mut out = (entries.len() as u16).to_le_bytes().to_vec();
            for (tag, kind, value) in entries {
                out.extend(tag.to_le_bytes());
                out.extend(kind.to_le_bytes());
                out.extend(1u32.to_le_bytes());
                out.extend(value.to_le_bytes());
            }
            out.extend([0; 4]);
            out
        };
        let mut raw = b"II*\0\x08\0\0\0".to_vec();
        raw.extend(folder(&[(330, 4, 38), (259, 3, 52546)]));
        raw.resize(38, 0);
        raw.extend(folder(&[
            (259, 3, 7),
            (262, 3, 6),
            (273, 4, 200),
            (279, 4, preview.len() as u32),
        ]));
        raw.resize(200, 0);
        raw.extend(&preview);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.DNG");
        std::fs::write(&path, &raw).unwrap();
        let (size, corner) = size_and_corner(&render(&path, 150).unwrap());
        assert_eq!(size, (150, 50));
        assert!(is_red(corner));
        // Cut off or looping files end without a picture and without a panic.
        for cut in [0, 4, 9, 30, 60, 210] {
            std::fs::write(&path, &raw[..cut]).unwrap();
            assert!(render(&path, 150).is_err(), "{cut}");
        }
        raw[4] = 8;
        raw[34..38].copy_from_slice(&8u32.to_le_bytes());
        raw[18..22].copy_from_slice(&8u32.to_le_bytes());
        std::fs::write(&path, &raw).unwrap();
        assert!(render(&path, 150).is_err());
    }

    #[test]
    fn a_small_file_that_claims_a_huge_picture_is_refused() {
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg)
            .encode_image(&RgbImage::new(16, 16))
            .unwrap();
        let frame = jpeg.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
        jpeg[frame + 5..frame + 7].copy_from_slice(&30_000u16.to_be_bytes());
        jpeg[frame + 7..frame + 9].copy_from_slice(&30_000u16.to_be_bytes());
        let started = Instant::now();
        assert!(matches!(
            decode(Cursor::new(&jpeg)),
            Err(PreviewError::Damaged(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_heic_with_several_pictures_shows_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("heif-enc");
        for (name, color) in [("1.png", [220, 20, 20]), ("2.png", [20, 20, 220])] {
            let path = dir.path().join(name);
            RgbImage::from_pixel(64, 64, Rgb(color))
                .save(&path)
                .unwrap();
            command.arg(path);
        }
        let heic = dir.path().join("a.heic");
        let status = command.arg("-o").arg(&heic).output().unwrap().status;
        assert!(status.success());
        let (_, corner) = size_and_corner(&render(&heic, 50).unwrap());
        assert!(is_red(corner));
    }

    #[test]
    fn what_cannot_be_shown_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.jpg", "a.heic", "a.mov", "a.dng", "a.aae"] {
            let path = dir.path().join(name);
            std::fs::write(&path, "not a picture at all, but long enough").unwrap();
            let result = render(&path, 100);
            assert!(
                matches!(
                    result,
                    Err(PreviewError::Damaged(_) | PreviewError::Unsupported)
                ),
                "{name}: {result:?}"
            );
        }
        assert!(matches!(
            run(OsStr::new("/usr/bin"), "orchard-no-such-tool", &[]),
            Err(PreviewError::MissingTool(_))
        ));
    }
}
