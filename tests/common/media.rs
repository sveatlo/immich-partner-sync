use std::io::Write;
use std::process::{Command, Output, Stdio};

pub const CAPTURED: &str = "2024-01-15T12:34:56.000Z";

pub struct Media {
    pub name: &'static str,
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

impl Media {
    pub fn still(seed: u8) -> Self {
        // Space colors apart so FFmpeg's YUV quantization does not merge adjacent fixtures.
        let red = seed.wrapping_mul(11);
        let color = format!("color=c=0x{red:02x}4080:s=64x48");
        let output = ffmpeg()
            .args([
                "-f",
                "lavfi",
                "-i",
                &color,
                "-vf",
                "drawbox=x=0:y=0:w=6:h=6:color=white:t=fill",
                "-frames:v",
                "1",
                "-threads",
                "1",
                "-c:v",
                "png",
                "-f",
                "image2pipe",
                "pipe:1",
            ])
            .output()
            .expect("run FFmpeg to generate still");
        Self {
            name: "still.png",
            mime: "image/png",
            bytes: successful(output),
        }
    }

    pub fn edited_jpeg(dir: &std::path::Path) -> Self {
        use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};

        let pixels = RgbImage::from_fn(192, 144, |x, y| {
            let (u, v) = (143 - y, x);
            Rgb(match (u, v) {
                (16..=71, 72..=119) => [240, 20, 20],
                (72..=127, 72..=119) => [20, 220, 20],
                (16..=71, 120..=167) => [20, 20, 240],
                (72..=127, 120..=167) => [230, 220, 20],
                (20..=55, 20..=55) => [20, 220, 220],
                _ => [12, 12, 12],
            })
        });
        let source = dir.join("edited-fixture.jpg");
        let thumbnail = dir.join("fixture-thumbnail.jpg");
        for (file, image) in [(&source, &pixels), (&thumbnail, &pixels)] {
            JpegEncoder::new_with_quality(std::fs::File::create(file).unwrap(), 97)
                .encode_image(image)
                .unwrap();
        }
        let output = Command::new("exiftool")
            .args([
                "-config",
                "",
                "-overwrite_original",
                "-IFD0:Orientation#=6",
                "-EXIF:DateTimeOriginal=2024:02:01 01:10:00",
                "-EXIF:OffsetTimeOriginal=+02:00",
                "-EXIF:ColorSpace#=1",
                "-EXIF:ExifImageWidth=192",
                "-EXIF:ExifImageHeight=144",
                "-EXIF:Make=Fixture Camera",
                "-EXIF:Model=Synthetic Model",
                "-GPSLatitude=33.125",
                "-GPSLatitudeRef=S",
                "-GPSLongitude=70.25",
                "-GPSLongitudeRef=W",
                "-EXIF:UserComment=do not copy this metadata",
            ])
            .arg(format!("-ThumbnailImage<={}", thumbnail.display()))
            .arg(&source)
            .output()
            .unwrap();
        successful(output);
        let validation = Command::new("exiftool")
            .args([
                "-config",
                "",
                "-validate",
                "-warning",
                "-error",
                "-a",
                "-ee",
            ])
            .arg(&source)
            .output()
            .unwrap();
        let validation = String::from_utf8(successful(validation)).unwrap();
        assert!(validation.contains("OK"), "fixture metadata: {validation}");
        Self {
            name: "edited-fixture.jpg",
            mime: "image/jpeg",
            bytes: std::fs::read(source).unwrap(),
        }
    }

    pub fn ultra_hdr(portrait: bool, motion: Option<&[u8]>) -> Self {
        use image::{RgbImage, codecs::jpeg::JpegEncoder};

        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg)
            .encode_image(&RgbImage::new(64, 48))
            .unwrap();
        let mut items = vec![
            ("Primary", "image/jpeg", 0),
            ("GainMap", "image/jpeg", jpeg.len()),
        ];
        if portrait {
            for role in ["Original", "Depth", "Confidence"] {
                items.push((role, "image/jpeg", jpeg.len()));
            }
        }
        let camera = if let Some(video) = motion {
            items.push(("MotionPhoto", "video/mp4", video.len()));
            r#"GCamera:MotionPhoto="1" GCamera:MotionPhotoVersion="1""#
        } else {
            ""
        };
        let entries = items.iter().map(|(role, mime, len)| format!(
            r#"<rdf:li rdf:parseType="Resource"><Container:Item Item:Semantic="{role}" Item:Mime="{mime}" Item:Length="{len}"/></rdf:li>"#
        )).collect::<String>();
        let xmp = format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/"
 xmlns:GCamera="http://ns.google.com/photos/1.0/camera/"
 xmlns:Container="http://ns.google.com/photos/1.0/container/"
 xmlns:Item="http://ns.google.com/photos/1.0/container/item/"
 hdrgm:Version="1.0" {camera}>
<Container:Directory><rdf:Seq>{entries}</rdf:Seq></Container:Directory>
</rdf:Description></rdf:RDF></x:xmpmeta>"#
        );
        let mut bytes = b"\xff\xd8\xff\xeb\x00\x06test\xff\xe1".to_vec();
        let prefix = b"http://ns.adobe.com/xap/1.0/\0";
        bytes.extend(
            u16::try_from(2 + prefix.len() + xmp.len())
                .unwrap()
                .to_be_bytes(),
        );
        bytes.extend(prefix);
        bytes.extend(xmp.as_bytes());
        bytes.extend(b"\xff\xe2\x00\x58MPF\0");
        let tiff = bytes.len();
        bytes.extend(b"MM\0\x2a\0\0\0\x08\0\x03");
        bytes.extend(b"\xb0\0\0\x07\0\0\0\x040100");
        bytes.extend(b"\xb0\x01\0\x04\0\0\0\x01\0\0\0\x02");
        bytes.extend(b"\xb0\x02\0\x07\0\0\0\x20\0\0\0\x32\0\0\0\0");
        let primary = tiff + 82 + jpeg.len() - 2;
        for (kind, len, offset) in [(0x30000_u32, primary, 0), (0, jpeg.len(), primary - tiff)] {
            bytes.extend(kind.to_be_bytes());
            bytes.extend(u32::try_from(len).unwrap().to_be_bytes());
            bytes.extend(u32::try_from(offset).unwrap().to_be_bytes());
            bytes.extend([0; 4]);
        }
        bytes.extend(&jpeg[2..]);
        for (_, mime, _) in items.into_iter().skip(1) {
            bytes.extend(if mime == "image/jpeg" {
                &jpeg
            } else {
                motion.unwrap()
            });
        }
        Self {
            name: "hdr.jpg",
            mime: "image/jpeg",
            bytes,
        }
    }

    pub fn motion() -> Self {
        let output = ffmpeg()
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x48:rate=6:duration=1",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+empty_moov+frag_keyframe",
                "-f",
                "mp4",
                "pipe:1",
            ])
            .output()
            .expect("run FFmpeg to generate motion");
        Self {
            name: "motion.mp4",
            mime: "video/mp4",
            bytes: successful(output),
        }
    }

    pub fn assert_playable(bytes: &[u8]) {
        let mut child = ffmpeg()
            .args([
                "-protocol_whitelist",
                "pipe",
                "-f",
                "mp4",
                "-i",
                "pipe:0",
                "-map",
                "0:v:0",
                "-frames:v",
                "2",
                "-threads",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run FFmpeg to decode motion playback");
        child
            .stdin
            .take()
            .expect("FFmpeg stdin")
            .write_all(bytes)
            .expect("send motion bytes to FFmpeg");
        let decoded = successful(
            child
                .wait_with_output()
                .expect("wait for motion playback decode"),
        );
        let frame_size = 64 * 48 * 3;
        assert_eq!(
            decoded.len(),
            frame_size * 2,
            "playback did not decode two RGB frames"
        );
        assert!(
            decoded[..frame_size] != decoded[frame_size..],
            "playback did not show motion"
        );
    }
}

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    command
}

fn successful(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "FFmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.stdout.is_empty(), "FFmpeg produced no bytes");
    output.stdout
}
