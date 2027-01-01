use std::io::{Cursor, Write};

use chrono::{DateTime, NaiveDateTime, Utc};
use exif::{Exif, Field, In, Rational, Tag, Value, experimental::Writer};
use image::{ExtendedColorType, ImageEncoder, RgbImage, codecs::jpeg::JpegEncoder, imageops};
use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

use crate::edits::{Axis, EditPlan, Step};
use crate::immich::Location;

const MAX_EDGE: usize = 8192;
const MAX_PIXELS: u64 = 32_000_000;
const CONTAINER: &str = "unsupported edited JPEG container";
const META: &str = "edited JPEG metadata unverified";
const DECODE: &str = "could not decode edited JPEG within limits";
const ENCODE: &str = "could not encode edited JPEG within limits";

pub fn render(
    bytes: &[u8],
    plan: &EditPlan,
    capture: DateTime<Utc>,
    local_capture: DateTime<Utc>,
    current_location: Option<Location>,
    output: &mut impl Write,
) -> Result<(), &'static str> {
    let tiff = jpeg_exif(bytes).ok_or(CONTAINER)?;
    let original = exif::Reader::new()
        .read_raw(tiff.to_vec())
        .map_err(|_| META)?;
    let orientation = match field(&original, Tag::Orientation)? {
        Some(Value::Short(values)) if matches!(values.as_slice(), [1] | [6]) => values[0],
        _ => return Err("unsupported edited JPEG orientation"),
    };
    let mut metadata = output_metadata(&original, capture, local_capture, current_location)?;
    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(MAX_EDGE)
        .set_max_height(MAX_EDGE)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().map_err(|_| DECODE)?;
    let info = decoder.info().ok_or(DECODE)?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    if u64::from(width) * u64::from(height) > MAX_PIXELS
        || decoder.input_colorspace() != Some(ColorSpace::YCbCr)
    {
        return Err(DECODE);
    }
    let mut pixels =
        RgbImage::from_raw(width, height, decoder.decode().map_err(|_| DECODE)?).ok_or(DECODE)?;

    // Immich crops in display coordinates after applying the embedded orientation.
    if orientation == 6 {
        pixels = imageops::rotate90(&pixels);
    }
    if let Some(crop) = plan.crop() {
        if crop
            .x
            .checked_add(crop.width)
            .is_none_or(|x| x > pixels.width())
            || crop
                .y
                .checked_add(crop.height)
                .is_none_or(|y| y > pixels.height())
        {
            return Err("edited crop outside oriented JPEG bounds");
        }
        pixels = imageops::crop_imm(&pixels, crop.x, crop.y, crop.width, crop.height).to_image();
    }
    for step in plan.steps() {
        match step {
            Step::Rotate(0) => (),
            Step::Rotate(90) => pixels = imageops::rotate90(&pixels),
            Step::Rotate(180) => imageops::rotate180_in_place(&mut pixels),
            Step::Rotate(270) => pixels = imageops::rotate270(&pixels),
            Step::Rotate(_) => return Err("unsupported edited rotation"),
            Step::Mirror(Axis::Horizontal) => imageops::flip_horizontal_in_place(&mut pixels),
            Step::Mirror(Axis::Vertical) => imageops::flip_vertical_in_place(&mut pixels),
        }
    }

    metadata.extend([
        (Tag::PixelXDimension, Value::Long(vec![pixels.width()])),
        (Tag::PixelYDimension, Value::Long(vec![pixels.height()])),
    ]);
    let fields = metadata
        .into_iter()
        .map(|(tag, value)| Field {
            tag,
            value,
            ifd_num: In::PRIMARY,
        })
        .collect::<Vec<_>>();
    let mut tiff = Cursor::new(Vec::new());
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    writer.write(&mut tiff, true).map_err(|_| ENCODE)?;
    let mut encoder = JpegEncoder::new_with_quality(output, 95);
    encoder
        .set_exif_metadata(tiff.into_inner())
        .map_err(|_| ENCODE)?;
    encoder
        .encode(
            pixels.as_raw(),
            pixels.width(),
            pixels.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|_| ENCODE)
}

fn jpeg_exif(mut bytes: &[u8]) -> Option<&[u8]> {
    bytes = bytes.strip_prefix(&[0xff, 0xd8])?;
    let (mut jfif, mut frame, mut tiff) = (false, false, None);
    for _ in 0..256 {
        let (&[prefix, marker, hi, lo], rest) = bytes.split_first_chunk::<4>()?;
        let size = usize::from(u16::from_be_bytes([hi, lo])).checked_sub(2)?;
        let (body, rest) = rest.split_at_checked(size)?;
        if prefix != 0xff {
            return None;
        }
        match marker {
            0xe0 if !jfif
                && body.starts_with(b"JFIF\0")
                && body.len() == 14
                && body[12..] == [0, 0] =>
            {
                jfif = true
            }
            0xe1 if tiff.is_none() => tiff = Some(body.strip_prefix(b"Exif\0\0")?),
            0xc0 if !frame && matches!(body, [8, _, _, _, _, 3, 1, _, _, 2, _, _, 3, _, _]) => {
                frame = true
            }
            0xc4 | 0xdb | 0xdd => (),
            0xda if jfif && frame && matches!(body, [3, 1, _, 2, _, 3, _, 0, 63, 0]) => {
                return single_scan(rest).then_some(tiff?);
            }
            _ => return None,
        }
        bytes = rest;
    }
    None
}

fn single_scan(mut bytes: &[u8]) -> bool {
    while let Some(index) = bytes.iter().position(|byte| *byte == 0xff) {
        match bytes.get(index + 1..) {
            Some([0x00 | 0xd0..=0xd7, rest @ ..]) => bytes = rest,
            Some([0xd9]) => return true,
            _ => return false,
        }
    }
    false
}

fn output_metadata(
    original: &Exif,
    capture: DateTime<Utc>,
    local_capture: DateTime<Utc>,
    current_location: Option<Location>,
) -> Result<Vec<(Tag, Value)>, &'static str> {
    let date = ascii(original, Tag::DateTimeOriginal)?.ok_or(META)?;
    let offset = ascii(original, Tag::OffsetTimeOriginal)?.ok_or(META)?;
    if date.len() != 19 || offset.len() != 6 || field(original, Tag::SubSecTimeOriginal)?.is_some()
    {
        return Err(META);
    }
    let clock = NaiveDateTime::parse_from_str(date, "%Y:%m:%d %H:%M:%S").map_err(|_| META)?;
    let time = DateTime::parse_from_str(&format!("{date} {offset}"), "%Y:%m:%d %H:%M:%S %:z")
        .map_err(|_| META)?;
    if time.to_utc() != capture || clock != local_capture.naive_utc() {
        return Err("edited JPEG capture time does not match Immich");
    }
    match field(original, Tag::ColorSpace)? {
        None => (),
        Some(Value::Short(values)) if values.as_slice() == [1] => (),
        _ => return Err(META),
    }
    if ascii(original, Tag::InteroperabilityIndex)?.is_some_and(|index| index != "R98") {
        return Err(META);
    }

    let ascii_value = |text: &str| Value::Ascii(vec![text.as_bytes().to_vec()]);
    let mut metadata = vec![
        (Tag::Orientation, Value::Short(vec![1])),
        (Tag::XResolution, Value::Rational(vec![(72, 1).into()])),
        (Tag::YResolution, Value::Rational(vec![(72, 1).into()])),
        (Tag::ResolutionUnit, Value::Short(vec![2])),
        (Tag::YCbCrPositioning, Value::Short(vec![1])),
        (Tag::ExifVersion, Value::Undefined(b"0232".to_vec(), 0)),
        (Tag::FlashpixVersion, Value::Undefined(b"0100".to_vec(), 0)),
        (Tag::ColorSpace, Value::Short(vec![1])),
        (
            Tag::ComponentsConfiguration,
            Value::Undefined(vec![1, 2, 3, 0], 0),
        ),
        (Tag::DateTimeOriginal, ascii_value(date)),
        (Tag::OffsetTimeOriginal, ascii_value(offset)),
    ];
    for tag in [Tag::Make, Tag::Model] {
        if let Some(value) = ascii(original, tag)? {
            metadata.push((tag, ascii_value(value)));
        }
    }

    let lat = coordinates(
        original,
        Tag::GPSLatitude,
        Tag::GPSLatitudeRef,
        ["N", "S"],
        90.0,
    )?;
    let lon = coordinates(
        original,
        Tag::GPSLongitude,
        Tag::GPSLongitudeRef,
        ["E", "W"],
        180.0,
    )?;
    match (lat, lon) {
        (None, None) => (),
        (Some(lat), Some(lon)) => {
            let embedded = Location::new(lat.signed, lon.signed);
            if embedded.is_some() && embedded == current_location {
                metadata.extend([
                    (Tag::GPSVersionID, Value::Byte(vec![2, 3, 0, 0])),
                    (Tag::GPSLatitude, Value::Rational(lat.parts.to_vec())),
                    (Tag::GPSLatitudeRef, ascii_value(lat.reference)),
                    (Tag::GPSLongitude, Value::Rational(lon.parts.to_vec())),
                    (Tag::GPSLongitudeRef, ascii_value(lon.reference)),
                ]);
            }
        }
        _ => return Err(META),
    }
    Ok(metadata)
}

fn field(exif: &Exif, tag: Tag) -> Result<Option<&Value>, &'static str> {
    let mut candidates = exif
        .fields()
        .filter(|field| field.tag == tag && field.ifd_num == In::PRIMARY);
    let field = candidates.next();
    if candidates.next().is_some() {
        return Err(META);
    }
    Ok(field.map(|field| &field.value))
}

fn ascii(exif: &Exif, tag: Tag) -> Result<Option<&str>, &'static str> {
    match field(exif, tag)? {
        None => Ok(None),
        Some(Value::Ascii(values)) if matches!(values.as_slice(), [text] if (1..=64).contains(&text.len()) && text.iter().all(|b| matches!(b, b' '..=b'~'))) => {
            Ok(Some(std::str::from_utf8(&values[0]).map_err(|_| META)?))
        }
        _ => Err(META),
    }
}

struct Coordinate<'a> {
    parts: &'a [Rational; 3],
    reference: &'a str,
    signed: f64,
}

fn coordinates<'a>(
    exif: &'a Exif,
    value: Tag,
    direction: Tag,
    directions: [&str; 2],
    limit: f64,
) -> Result<Option<Coordinate<'a>>, &'static str> {
    match (field(exif, value)?, ascii(exif, direction)?) {
        (None, None) => Ok(None),
        (Some(Value::Rational(parts)), Some(reference)) if directions.contains(&reference) => {
            let parts: &[Rational; 3] = parts.as_slice().try_into().map_err(|_| META)?;
            let [degrees, minutes, seconds] = parts;
            if parts.iter().any(|part| part.denom == 0) {
                return Err(META);
            }
            let (d, m, s) = (degrees.to_f64(), minutes.to_f64(), seconds.to_f64());
            let value = d + m / 60.0 + s / 3600.0;
            if m >= 60.0 || s >= 60.0 || value > limit {
                return Err(META);
            }
            let signed = if reference == directions[1] {
                -value
            } else {
                value
            };
            Ok(Some(Coordinate {
                parts,
                reference,
                signed,
            }))
        }
        _ => Err(META),
    }
}
