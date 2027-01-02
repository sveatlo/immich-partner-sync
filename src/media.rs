use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use tempfile::{Builder, TempDir};

use crate::immich::{AssetDetails, Location};
use crate::{edited, edits::EditPlan};

mod hdr;

const MAX_IMAGE: u64 = 64 * 1024 * 1024;
const MAX_VIDEO: u64 = 512 * 1024 * 1024;
const MAX_PROBE_OUTPUT: u64 = 64 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const SPOOL_FILE: &str = "original";

pub struct Spool {
    dir: TempDir,
    pub checksum: String,
    len: u64,
}

pub struct PreparedMedia {
    spool: Spool,
    format: Format,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Jpeg,
    Png,
    Mp4,
    Mov,
}

impl Spool {
    pub fn download(mut reader: impl Read, kind: &str) -> Result<Self, String> {
        let limit = if kind == "IMAGE" {
            MAX_IMAGE
        } else {
            MAX_VIDEO
        };
        Self::write(limit, |file| {
            io::copy(&mut reader, file).map_err(|error| match error.kind() {
                io::ErrorKind::FileTooLarge => "original exceeds spool limit",
                _ => "could not spool media",
            })?;
            Ok(())
        })
        .map_err(str::to_owned)
    }

    fn write(
        limit: u64,
        fill: impl FnOnce(&mut BufWriter<SpoolWriter>) -> Result<(), &'static str>,
    ) -> Result<Self, &'static str> {
        let dir = Builder::new()
            .prefix("immich-send-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .map_err(|_| "could not create private media spool")?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.path().join(SPOOL_FILE))
            .map_err(|_| "could not open media spool")?;
        let mut writer = BufWriter::new(SpoolWriter {
            file,
            limit,
            hash: Sha1::new(),
            len: 0,
        });
        fill(&mut writer)?;
        let writer = writer
            .into_inner()
            .map_err(|_| "could not finish media spool")?;
        Ok(Self {
            dir,
            checksum: STANDARD.encode(writer.hash.finalize()),
            len: writer.len,
        })
    }

    pub fn classify(
        self,
        source: &AssetDetails,
        linked_motion: Option<&PreparedMedia>,
    ) -> Result<PreparedMedia, &'static str> {
        let kind = source.asset.kind.as_str();
        let mut file = BufReader::new(self.open().map_err(|_| "could not reopen media spool")?);
        let mut magic = [0; 8];
        file.read_exact(&mut magic)
            .map_err(|_| "invalid original container")?;
        let supported_image = match (kind, magic) {
            ("IMAGE", [0xff, 0xd8, 0xff, ..]) => Some(Format::Jpeg),
            ("IMAGE", bytes) if &bytes == b"\x89PNG\r\n\x1a\n" => {
                check_suffix(&mut file, b"\0\0\0\0IEND\xaeB`\x82")?;
                Some(Format::Png)
            }
            ("VIDEO", _) => {
                check_video_boxes(&mut file, self.len)?;
                None
            }
            _ => return Err("unsupported original format"),
        };
        let tags = inspect(&self.dir, true)?;
        let hdr = supported_image == Some(Format::Jpeg)
            && !source.asset.is_edited
            && tags.contains_key("XMP-GContainer:DirectoryItemSemantic");
        let diagnostics = if hdr {
            Diagnostics::Camera
        } else if source.asset.is_edited {
            Diagnostics::Strict
        } else {
            Diagnostics::Original
        };
        if !verified_metadata(&tags, diagnostics) {
            return Err("invalid or unverified original metadata");
        }
        if hdr {
            hdr::verify(&self, &tags, linked_motion)?;
        } else {
            if supported_image == Some(Format::Jpeg) {
                check_suffix(&mut file, b"\xff\xd9")?;
            }
            if tags.keys().any(|key| !basic_tag(key)) {
                return Err("embedded motion, pairing or auxiliary media");
            }
        }
        let format = match (
            tags.get("File:FileType").and_then(Value::as_str),
            supported_image,
        ) {
            (Some("JPEG"), Some(Format::Jpeg)) => Format::Jpeg,
            (Some("PNG"), Some(Format::Png)) => Format::Png,
            (Some("MP4"), None) => Format::Mp4,
            (Some("MOV"), None) => Format::Mov,
            _ => return Err("unsupported original format"),
        };
        for field in ["ImageWidth", "ImageHeight"] {
            if !tags.iter().any(|(key, value)| {
                tag(key) == field && value.as_u64().is_some_and(|dimension| dimension > 0)
            }) {
                return Err("invalid original dimensions");
            }
        }
        if supported_image.is_none()
            && !tags
                .iter()
                .any(|(key, value)| tag(key) == "HandlerType" && value.as_str() == Some("vide"))
        {
            return Err("original has no video track");
        }
        Ok(PreparedMedia {
            spool: self,
            format,
        })
    }

    pub fn verify_video_frames(&self) -> Result<(), &'static str> {
        self.decode_frames("mov", 2)
    }

    fn decode_frames(&self, demuxer: &str, frames: usize) -> Result<(), &'static str> {
        let mut command = media_command("ffmpeg", &self.dir);
        command.args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-max_alloc",
            "134217728",
            "-filter_threads",
            "1",
            "-protocol_whitelist",
            "file",
            "-f",
            demuxer,
            "-threads",
            "1",
            "-max_pixels",
            "32000000",
            "-err_detect",
            "explode",
        ]);
        if demuxer == "mov" {
            command.args(["-enable_drefs", "0", "-use_absolute_path", "0"]);
        }
        command.args([
            "-i",
            SPOOL_FILE,
            "-map",
            "0:v:0",
            "-vf",
            "scale=32:32",
            "-frames:v",
            &frames.to_string(),
            "-pix_fmt",
            "rgb24",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let output = probe(&mut command).ok_or("FFmpeg could not decode media")?;
        if output.len() != frames * 32 * 32 * 3 {
            return Err("FFmpeg decoded too few frames");
        }
        Ok(())
    }

    fn open(&self) -> Result<File, String> {
        File::open(self.dir.path().join(SPOOL_FILE))
            .map_err(|_| "could not reopen media spool".into())
    }
}

struct SpoolWriter {
    file: File,
    limit: u64,
    hash: Sha1,
    len: u64,
}

impl Write for SpoolWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() as u64 > self.limit - self.len {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let count = self.file.write(data)?;
        self.hash.update(&data[..count]);
        self.len += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl PreparedMedia {
    pub fn verify_frames(&self) -> Result<(), &'static str> {
        match self.format {
            Format::Jpeg => self.spool.decode_frames("jpeg_pipe", 1),
            Format::Png => self.spool.decode_frames("png_pipe", 1),
            Format::Mp4 | Format::Mov => self.spool.verify_video_frames(),
        }
    }

    pub fn render(
        self,
        plan: &EditPlan,
        capture: DateTime<Utc>,
        local_capture: DateTime<Utc>,
        current_location: Option<Location>,
    ) -> Result<Self, &'static str> {
        if self.format != Format::Jpeg {
            return Err("only JPEG edits are supported");
        }
        let mut bytes = Vec::new();
        self.open()
            .map_err(|_| "could not reopen edited JPEG source")?
            .take(MAX_IMAGE + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "could not read edited JPEG source")?;
        if bytes.len() as u64 != self.len() {
            return Err("unexpected edited JPEG source size");
        }
        let spool = Spool::write(MAX_IMAGE, |output| {
            edited::render(
                &bytes,
                plan,
                capture,
                local_capture,
                current_location,
                output,
            )
        })?;
        Ok(Self {
            spool,
            format: Format::Jpeg,
        })
    }

    pub fn len(&self) -> u64 {
        self.spool.len
    }

    pub fn checksum(&self) -> &str {
        &self.spool.checksum
    }

    pub fn open(&self) -> Result<File, String> {
        self.spool.open()
    }

    pub fn filename(&self) -> &'static str {
        match self.format {
            Format::Jpeg => "original.jpg",
            Format::Png => "original.png",
            Format::Mp4 => "original.mp4",
            Format::Mov => "original.mov",
        }
    }

    pub fn mime(&self) -> &'static str {
        match self.format {
            Format::Jpeg => "image/jpeg",
            Format::Png => "image/png",
            Format::Mp4 => "video/mp4",
            Format::Mov => "video/quicktime",
        }
    }
}

fn tag(grouped: &str) -> &str {
    grouped.rsplit(':').next().unwrap_or(grouped)
}

fn basic_tag(key: &str) -> bool {
    matches!(
        tag(key),
        "SourceFile"
            | "Validate"
            | "Error"
            | "Warning"
            | "FileType"
            | "ImageWidth"
            | "ImageHeight"
            | "HandlerType"
    )
}

fn check_suffix(file: &mut (impl Read + Seek), suffix: &[u8]) -> Result<(), &'static str> {
    let mut buffer = [0; 12];
    let tail = &mut buffer[..suffix.len()];
    file.seek(SeekFrom::End(-(tail.len() as i64)))
        .and_then(|_| file.read_exact(tail))
        .map_err(|_| "invalid original container")?;
    if tail != suffix {
        return Err("invalid original or trailing media");
    }
    Ok(())
}

fn check_video_boxes(file: &mut (impl Read + Seek), total: u64) -> Result<(), &'static str> {
    let invalid = "invalid video container";
    let mut offset = 0;
    let mut movie = false;
    let mut media = false;
    for _ in 0..16_384 {
        if offset == total {
            return (movie && media).then_some(()).ok_or(invalid);
        }
        file.seek(SeekFrom::Start(offset)).map_err(|_| invalid)?;
        let mut header = [0; 8];
        file.read_exact(&mut header).map_err(|_| invalid)?;
        let [a, b, c, d, kind @ ..] = header;
        let (size, header_size) = match u32::from_be_bytes([a, b, c, d]) {
            0 => (total - offset, 8),
            1 => {
                let mut extended = [0; 8];
                file.read_exact(&mut extended).map_err(|_| invalid)?;
                (u64::from_be_bytes(extended), 16)
            }
            ordinary => (u64::from(ordinary), 8),
        };
        if size < header_size || size > total - offset {
            return Err(invalid);
        }
        match &kind {
            b"moov" if !movie && size > header_size => movie = true,
            b"mdat" if size > header_size => media = true,
            b"uuid" if size >= header_size + 45 => {
                let mut header = [0; 45];
                file.read_exact(&mut header).map_err(|_| invalid)?;
                if !header.starts_with(b"\xd8\xfe\xc3\xd6\x1b\x0e\x48\x3c\x92\x97\x58\x28\x87\x7e\xc4\x81\0\0\0\0manifest\0")
                    || &header[41..] != b"jumb"
                    || !(8..=size - header_size - 37).contains(&u64::from(u32::from_be_bytes(header[37..41].try_into().unwrap())))
                {
                    return Err("unrecognized or auxiliary video box");
                }
            }
            b"ftyp" | b"wide" | b"free" | b"skip" | b"moof" | b"mfra" | b"styp" | b"sidx"
            | b"prft" => {}
            _ => return Err("unrecognized or auxiliary video box"),
        }
        offset += size;
    }
    Err("too many video boxes to verify")
}

enum Diagnostics {
    Strict,
    Original,
    Camera,
}

fn verified_metadata(tags: &Map<String, Value>, policy: Diagnostics) -> bool {
    let Some(validation) = tags.get("ExifTool:Validate").and_then(Value::as_str) else {
        return false;
    };
    let mut warnings = 0;
    let mut minor = 0;
    for (key, value) in tags {
        match tag(key) {
            "Error" => return false,
            "Warning" => {
                let Some(message) = value.as_str() else {
                    return false;
                };
                let ordinary = message.strip_prefix("[minor] ").is_some_and(|text| {
                    text.starts_with("Odd offset for ") || text == "XMP is missing xpacket wrapper"
                });
                if !match policy {
                    Diagnostics::Strict => false,
                    Diagnostics::Original => ordinary,
                    Diagnostics::Camera => ordinary || hdr::camera_warning(message),
                } {
                    return false;
                }
                warnings += 1;
                minor += usize::from(message.starts_with("[minor] "));
            }
            _ => {}
        }
    }
    validation == format!("0 {warnings} {minor}")
}

fn inspect(dir: &TempDir, validate: bool) -> Result<Map<String, Value>, &'static str> {
    let mut command = media_command("exiftool", dir);
    command
        .args([
            "-config",
            "",
            "-j",
            "-G1:4",
            "-a",
            "-n",
            "-ee",
            if validate { "-validate" } else { "-struct" },
            "-warning",
            "-error",
            "-filetype",
            "-imagewidth",
            "-imageheight",
            "-handlertype",
            "-contentidentifier",
            "-mediagroupuuid",
            "-stillimagetime",
            "-livephoto*",
            "-motionphoto*",
            "-samsungmotionphoto*",
            "-microvideo*",
            "-embeddedvideo*",
            "-directoryitemsemantic",
            "-containerdirectory",
            "-XMP-hdrgm:Version",
            "-animationframes",
            "-mpf:all",
            "-trailer",
        ])
        .arg(SPOOL_FILE);
    let bytes = probe(&mut command).ok_or("ExifTool could not verify original")?;
    let [tags] = serde_json::from_slice::<[Map<String, Value>; 1]>(&bytes)
        .map_err(|_| "invalid ExifTool response")?;
    Ok(tags)
}

fn media_command(program: &str, dir: &TempDir) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("LC_ALL", "C")
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    command
}

fn probe(command: &mut Command) -> Option<Vec<u8>> {
    bounded_output(command, MAX_PROBE_OUTPUT)
}

fn bounded_output(command: &mut Command, limit: u64) -> Option<Vec<u8>> {
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take().expect("media probe stdout is piped");
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let bytes = reader.join().ok()?.ok()?;
    (success && bytes.len() as u64 <= limit).then_some(bytes)
}
