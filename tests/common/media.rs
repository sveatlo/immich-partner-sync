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
