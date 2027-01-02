use std::io::Read;

use serde_json::{Map, Value};

use super::{
    PreparedMedia, SPOOL_FILE, Spool, basic_tag, bounded_output, inspect, media_command, tag,
};

const INVALID: &str = "unverified Ultra HDR container";
const PAIRING: &str = "embedded motion, pairing or auxiliary media";
const MOTION: &str = "embedded motion does not match linked video";

type Tags = Map<String, Value>;

pub(super) fn verify(
    spool: &Spool,
    validated: &Tags,
    linked: Option<&PreparedMedia>,
) -> Result<(), &'static str> {
    // -validate reports camera conformance problems even when every tag is readable.
    // Require a clean extraction as well as a matching MPF index and structured XMP directory.
    let tags = inspect(&spool.dir, false)?;
    if tags
        .keys()
        .any(|key| matches!(tag(key), "Error" | "Warning"))
    {
        return Err("invalid or unverified original metadata");
    }
    let directory = tags
        .get("XMP-GContainer:ContainerDirectory")
        .and_then(Value::as_array)
        .ok_or(INVALID)?;
    let roles: &[&str] = match directory.len() {
        2 => &["Primary", "GainMap"],
        3 => &["Primary", "GainMap", "MotionPhoto"],
        5 => &["Primary", "GainMap", "Original", "Depth", "Confidence"],
        _ => return Err(INVALID),
    };
    let motion = roles.last() == Some(&"MotionPhoto");
    if !validated
        .keys()
        .chain(tags.keys())
        .all(|key| allowed(key, motion))
    {
        return Err(PAIRING);
    }
    if validated["XMP-GContainer:DirectoryItemSemantic"] != serde_json::json!(roles)
        || tags.get("XMP-hdrgm:Version").and_then(Value::as_f64) != Some(1.0)
        || tags.get("MPF0:NumberOfImages").and_then(Value::as_u64) != Some(2)
    {
        return Err(INVALID);
    }
    let mut offset = number(&tags, "MPImage2:MPImageStart")?;
    let mut bytes = Vec::new();
    spool
        .open()
        .map_err(|_| INVALID)?
        .read_to_end(&mut bytes)
        .map_err(|_| INVALID)?;
    let trailer = bytes.get(offset..).ok_or(INVALID)?;
    if !bytes[..offset].ends_with(b"\xff\xd9")
        || tags.get("File:Trailer").and_then(Value::as_str)
            != Some(&format!(
                "(Binary data {} bytes, use -b option to extract)",
                trailer.len()
            ))
    {
        return Err(INVALID);
    }
    for (entry, &role) in directory.iter().zip(roles) {
        let item = &entry["Item"];
        let video = role == "MotionPhoto";
        if item["Semantic"] != role
            || item["Mime"] != if video { "video/mp4" } else { "image/jpeg" }
            || item.get("Padding").is_some_and(|value| value != 0)
        {
            return Err(INVALID);
        }
        if role == "Primary" {
            if item.get("Length").is_some_and(|value| value != 0) {
                return Err(INVALID);
            }
            continue;
        }
        let len = number(item.as_object().ok_or(INVALID)?, "Length")?;
        let end = offset.checked_add(len).ok_or(INVALID)?;
        let part = bytes.get(offset..end).ok_or(INVALID)?;
        if video {
            if tags.get("XMP-GCamera:MotionPhoto").and_then(Value::as_u64) != Some(1) {
                return Err(MOTION);
            }
            verify_motion(spool, part, linked.ok_or(MOTION)?)?;
        } else if !part.starts_with(b"\xff\xd8\xff")
            || !part.ends_with(b"\xff\xd9")
            || (role == "GainMap" && len != number(&tags, "MPImage2:MPImageLength")?)
        {
            return Err(INVALID);
        } else {
            Spool::download(part, "IMAGE")
                .map_err(|_| INVALID)?
                .decode_frames("jpeg_pipe", 1)?;
        }
        offset = end;
    }
    (offset == bytes.len()).then_some(()).ok_or(INVALID)
}

pub(super) fn camera_warning(warning: &str) -> bool {
    if let Some(minor) = warning.strip_prefix("[minor] ") {
        return matches!(
            minor,
            "Unknown APP11 segment"
                | "Unknown APP3 segment"
                | "Unknown APP3 'ALGO_COMMON' segment"
                | "Unknown APP4 'XIAOMI_CUSTOMIZE' segment"
                | "Unknown value for IFD0:Orientation"
                | "IFD0 tag 0x0100 ImageWidth is not allowed in JPEG"
                | "IFD0 tag 0x0101 ImageHeight is not allowed in JPEG"
        ) || minor.starts_with("Bad format (0) for MakerNotes entry ")
            || minor.starts_with("Unknown IFD0 tag 0x")
            || minor.starts_with("Unknown ExifIFD tag 0x")
            || minor.starts_with("Non-standard IFD0 tag 0x")
            || minor.starts_with("Non-standard ExifIFD tag 0x");
    }
    warning == "Non-standard format (string) for ExifIFD 0x9000 ExifVersion"
        || (warning.starts_with("Entries in ") && warning.contains(" are out of order"))
        || (warning.starts_with("Tag ID ") && warning.contains(" out of sequence in "))
        || (warning.starts_with("ExifIFD tag ") && warning.contains(" requires ExifVersion "))
}

fn number(tags: &Tags, key: &str) -> Result<usize, &'static str> {
    tags.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or(INVALID)
}

fn allowed(key: &str, motion: bool) -> bool {
    basic_tag(key)
        || key.starts_with("MPImage1:")
        || key.starts_with("MPImage2:")
        || matches!(
            key,
            "MPF0:MPFVersion"
                | "MPF0:NumberOfImages"
                | "File:Trailer"
                | "XMP-hdrgm:Version"
                | "XMP-hdrgm:Copy1:Version"
                | "XMP-GContainer:DirectoryItemSemantic"
                | "XMP-GContainer:ContainerDirectory"
        )
        || (motion
            && matches!(
                key,
                "XMP-GCamera:MotionPhoto"
                    | "XMP-GCamera:MotionPhotoVersion"
                    | "XMP-GCamera:MotionPhotoPresentationTimestampUs"
                    | "Google:MotionPhotoVideo"
            ))
}

fn verify_motion(spool: &Spool, part: &[u8], linked: &PreparedMedia) -> Result<(), &'static str> {
    if linked.len() != part.len() as u64 || part.get(4..8) != Some(b"ftyp") {
        return Err(MOTION);
    }
    // Immich prefers ExifTool's binary tag over the XMP range when extracting motion.
    let mut command = media_command("exiftool", &spool.dir);
    command.args(["-config", "", "-b", "-MotionPhotoVideo", SPOOL_FILE]);
    let mut extracted = bounded_output(&mut command, linked.len()).ok_or(MOTION)?;
    if extracted != part {
        return Err(MOTION);
    }
    linked
        .open()
        .map_err(|_| MOTION)?
        .read_exact(&mut extracted)
        .map_err(|_| MOTION)?;
    (extracted == part).then_some(()).ok_or(MOTION)
}
