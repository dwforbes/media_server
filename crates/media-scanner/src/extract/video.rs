use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use media_db::TechInfo;
use serde_json::Value;

/// A chapter marker from the container, times in ms. Title is empty when
/// the chapter is unnamed.
#[derive(Debug, Clone)]
pub struct Chapter {
    pub start_ms: i64,
    pub end_ms: i64,
    pub title: String,
}

/// Probe a video file with ffprobe. Returns the technical attributes plus
/// any genre embedded in the container tags and the chapter markers.
pub fn probe(ffprobe: &str, path: &Path) -> Result<(TechInfo, Option<String>, Vec<Chapter>)> {
    let output = Command::new(ffprobe)
        .args([
            "-v", "error", "-print_format", "json",
            "-show_format", "-show_streams", "-show_chapters",
        ])
        .arg(path)
        .output()
        .with_context(|| format!("running {ffprobe}"))?;
    if !output.status.success() {
        bail!(
            "ffprobe failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let json: Value = serde_json::from_slice(&output.stdout).context("parsing ffprobe JSON")?;

    let mut tech = TechInfo::default();
    if let Some(format) = json.get("format") {
        tech.duration_ms = format
            .get("duration")
            .and_then(|d| d.as_str())
            .and_then(|d| d.parse::<f64>().ok())
            .map(|secs| (secs * 1000.0) as i64);
        tech.container = format
            .get("format_name")
            .and_then(|f| f.as_str())
            .map(|f| f.split(',').next().unwrap_or(f).to_string());
    }
    let mut genre = None;
    if let Some(tags) = json.pointer("/format/tags") {
        for key in ["genre", "GENRE", "Genre"] {
            if let Some(g) = tags.get(key).and_then(|v| v.as_str()) {
                genre = Some(g.to_string());
                break;
            }
        }
    }
    if let Some(streams) = json.get("streams").and_then(|s| s.as_array()) {
        tech.audio_languages = audio_languages(streams);
        for stream in streams {
            let codec_type = stream.get("codec_type").and_then(|t| t.as_str());
            let codec_name = stream
                .get("codec_name")
                .and_then(|c| c.as_str())
                .map(str::to_string);
            match codec_type {
                Some("video") if tech.video_codec.is_none() => {
                    tech.video_codec = codec_name;
                    tech.width = stream.get("width").and_then(|w| w.as_i64());
                    tech.height = stream.get("height").and_then(|h| h.as_i64());
                    // avg_frame_rate is the honest figure for VFR files;
                    // r_frame_rate (the base rate) fills in when the
                    // average is unknown ("0/0" on some streams).
                    tech.frame_rate = ["avg_frame_rate", "r_frame_rate"]
                        .iter()
                        .find_map(|key| {
                            parse_frame_rate(stream.get(*key).and_then(|v| v.as_str())?)
                        });
                    tech.video_bit_depth = bit_depth(stream);
                    tech.dynamic_range = Some(dynamic_range(stream));
                }
                Some("audio") if tech.audio_codec.is_none() => {
                    let profile = stream.get("profile").and_then(|p| p.as_str());
                    tech.audio_profile = codec_name
                        .as_deref()
                        .map(|c| super::audio::ffprobe_label(c, profile));
                    tech.audio_codec = codec_name;
                    let num = |key: &str| {
                        stream.get(key).and_then(|v| {
                            v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                        })
                    };
                    tech.audio_bitrate = num("bit_rate").map(|bps| bps / 1000).filter(|k| *k > 0);
                    tech.audio_sample_rate = num("sample_rate");
                    tech.audio_channels = num("channels");
                    tech.audio_bit_depth = num("bits_per_raw_sample")
                        .or_else(|| num("bits_per_sample"))
                        .filter(|b| *b > 0);
                }
                _ => {}
            }
        }
    }
    let chapters = parse_chapters(&json);
    Ok((tech, genre, chapters))
}

/// ffprobe frame rates are rationals ("24000/1001", "25/1"); "0/0" means
/// unknown. Rejects the nonsensical (zero, or beyond any real video).
fn parse_frame_rate(text: &str) -> Option<f64> {
    let (num, den) = text.split_once('/').unwrap_or((text, "1"));
    let (num, den) = (num.trim().parse::<f64>().ok()?, den.trim().parse::<f64>().ok()?);
    let fps = num / den;
    (fps.is_finite() && fps > 0.0 && fps <= 1000.0).then_some(fps)
}

/// Bits per component. Every decoder reports a pixel format, whose name
/// carries the depth when it isn't 8 ("yuv420p10le", "gbrp12le",
/// "gray10le"); bits_per_raw_sample is only filled in by some.
fn bit_depth(stream: &Value) -> Option<i64> {
    let text = |key: &str| stream.get(key).and_then(|v| v.as_str());
    if let Some(format) = text("pix_fmt") {
        if let Some(name) = format.strip_suffix("le").or_else(|| format.strip_suffix("be")) {
            // Only formats wider than a byte have an endianness.
            let digits = name.trim_start_matches(|c: char| !c.is_ascii_digit());
            let digits = digits.rsplit(|c: char| !c.is_ascii_digit()).next()?;
            if let Some(bits) = digits.parse().ok().filter(|b| (9..=16).contains(b)) {
                return Some(bits);
            }
        } else if format.starts_with("yuv") || format.starts_with("nv") {
            return Some(8);
        }
    }
    text("bits_per_raw_sample")?.parse().ok().filter(|b| (8..=16).contains(b))
}

/// The dynamic range the picture is graded for, from its transfer
/// function; a stream that names none is shown as SDR, so it is SDR.
/// Dolby Vision comes from its configuration record and also names what
/// the base layer looks like to a player without it, unless the record
/// says the base layer is no use alone (compatibility id 0, profile 5).
/// HDR10+ is per-frame metadata that a header probe can't see, and
/// reports as the "hdr10" it is compatible with.
fn dynamic_range(stream: &Value) -> String {
    let base = match stream.get("color_transfer").and_then(|t| t.as_str()) {
        Some("smpte2084") => "hdr10",
        Some("arib-std-b67") => "hlg",
        _ => "sdr",
    };
    let dolby = stream
        .get("side_data_list")
        .and_then(|l| l.as_array())
        .and_then(|l| l.iter().find(|d| d.get("dv_profile").is_some()));
    match dolby {
        None => base.to_string(),
        Some(record) => match record.get("dv_bl_signal_compatibility_id").and_then(|v| v.as_i64()) {
            None | Some(0) => "dolby-vision".to_string(),
            Some(_) => format!("dolby-vision,{base}"),
        },
    }
}

/// The distinct languages of the audio tracks, in track order, leaving
/// out commentaries: an English director talking over a Japanese film
/// does not make it available in English.
fn audio_languages(streams: &[Value]) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    for stream in streams {
        if stream.get("codec_type").and_then(|t| t.as_str()) != Some("audio")
            || stream.pointer("/disposition/comment").and_then(|c| c.as_i64()) == Some(1)
        {
            continue;
        }
        let tag = stream.pointer("/tags/language").and_then(|l| l.as_str());
        if let Some(language) = tag.and_then(super::language::bcp47) {
            if !out.contains(&language) {
                out.push(language);
            }
        }
    }
    (!out.is_empty()).then(|| out.join(","))
}

fn parse_chapters(json: &Value) -> Vec<Chapter> {
    let mut chapters = Vec::new();
    if let Some(list) = json.get("chapters").and_then(|c| c.as_array()) {
        for chapter in list {
            let secs = |key: &str| {
                chapter
                    .get(key)
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .map(|s| (s * 1000.0) as i64)
            };
            let (Some(start_ms), Some(end_ms)) = (secs("start_time"), secs("end_time")) else {
                continue;
            };
            let title = chapter
                .pointer("/tags/title")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            chapters.push(Chapter { start_ms, end_ms, title });
        }
    }
    chapters
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bit_depth_reads_the_pixel_format() {
        let depth = |f: &str| bit_depth(&json!({ "pix_fmt": f }));
        assert_eq!(depth("yuv420p"), Some(8));
        assert_eq!(depth("yuvj420p"), Some(8));
        assert_eq!(depth("nv12"), Some(8));
        assert_eq!(depth("yuv420p10le"), Some(10));
        assert_eq!(depth("yuv444p12be"), Some(12));
        assert_eq!(depth("p010le"), Some(10));
        assert_eq!(depth("gray10le"), Some(10));
        assert_eq!(depth("mystery"), None);
        assert_eq!(bit_depth(&json!({ "bits_per_raw_sample": "8" })), Some(8));
        assert_eq!(bit_depth(&json!({})), None);
    }

    #[test]
    fn dynamic_range_names_dolby_vision_with_its_fallback() {
        let record = |profile: i64, compat: i64| {
            json!([{ "side_data_type": "DOVI configuration record",
                     "dv_profile": profile, "dv_bl_signal_compatibility_id": compat }])
        };
        assert_eq!(dynamic_range(&json!({})), "sdr");
        assert_eq!(dynamic_range(&json!({ "color_transfer": "bt709" })), "sdr");
        assert_eq!(dynamic_range(&json!({ "color_transfer": "smpte2084" })), "hdr10");
        assert_eq!(dynamic_range(&json!({ "color_transfer": "arib-std-b67" })), "hlg");
        let p5 = json!({ "color_transfer": "smpte2084", "side_data_list": record(5, 0) });
        assert_eq!(dynamic_range(&p5), "dolby-vision");
        let p8 = json!({ "color_transfer": "smpte2084", "side_data_list": record(8, 1) });
        assert_eq!(dynamic_range(&p8), "dolby-vision,hdr10");
        // Mastering-display side data alone is not Dolby Vision.
        let hdr10 = json!({ "color_transfer": "smpte2084",
                            "side_data_list": [{ "side_data_type": "Mastering display metadata" }] });
        assert_eq!(dynamic_range(&hdr10), "hdr10");
    }

    #[test]
    fn audio_languages_are_distinct_and_skip_commentary() {
        let audio = |lang: &str, comment: i64| {
            json!({ "codec_type": "audio", "tags": { "language": lang },
                    "disposition": { "comment": comment } })
        };
        let streams = [
            json!({ "codec_type": "video", "tags": { "language": "ger" } }),
            audio("jpn", 0), audio("jpn", 0), audio("eng", 1), audio("fre", 0), audio("und", 0),
        ];
        assert_eq!(audio_languages(&streams).as_deref(), Some("ja,fr"));
        assert_eq!(audio_languages(&[audio("und", 0)]), None);
    }
}
