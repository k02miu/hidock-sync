use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek},
    path::Path,
};

use anyhow::{bail, ensure, Context};
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use symphonia::core::{
    codecs::CODEC_TYPE_MP3, formats::FormatOptions, io::MediaSourceStream, meta::MetadataOptions,
    probe::Hint,
};

use crate::Result;

pub(crate) const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Recording {
    pub original_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub md5: String,
    pub codec: Option<String>,
    pub channels: Option<u32>,
    pub duration_seconds: Option<f64>,
    pub synced_by: String,
}

impl Recording {
    /// Identity is stable across peers and independent of local paths.
    pub fn identity(&self) -> String {
        key(&["recording-v1", &self.original_name, &self.sha256])
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.details()?;
        ensure!(self.size_bytes > 0, "空の録音はキューに追加できません。");
        ensure!(
            hex_digest(&self.sha256, 64) && hex_digest(&self.md5, 32),
            "録音ハッシュの形式が不正です。"
        );
        ensure!(
            !self.synced_by.trim().is_empty() && self.synced_by.len() <= 200,
            "同期端末名が不正です。"
        );
        ensure!(
            self.duration_seconds
                .is_none_or(|value| value.is_finite() && value >= 0.0),
            "録音時間が不正です。"
        );
        Ok(())
    }

    pub(crate) fn details(&self) -> Result<RecordingDetails> {
        let name = &self.original_name;
        ensure!(
            safe_component(name) && name.len() <= 255,
            "録音ファイル名が不正です。"
        );
        let stem = name
            .strip_suffix(".hda")
            .or_else(|| name.strip_suffix(".mp3"))
            .context("録音の拡張子は .hda または .mp3 を指定してください。")?;
        let mut parts = stem.splitn(3, '-');
        let date = parts.next().unwrap_or_default().replace(' ', "");
        let time = parts.next().unwrap_or_default();
        let suffix = parts.next().unwrap_or_default();
        ensure!(
            time.len() == 6 && time.bytes().all(|byte| byte.is_ascii_digit()),
            "録音名に有効な時刻がありません。"
        );
        let stamp = format!("{date}-{time}");
        let recorded_at = match date.len() {
            9 if date.is_ascii() => NaiveDateTime::parse_from_str(&stamp, "%Y%b%d-%H%M%S"),
            8 if date.bytes().all(|byte| byte.is_ascii_digit()) => {
                NaiveDateTime::parse_from_str(&stamp, "%Y%m%d-%H%M%S")
            }
            8 if date.is_ascii() => NaiveDateTime::parse_from_str(
                &format!("{}0{}-{time}", &date[..7], &date[7..]),
                "%Y%b%d-%H%M%S",
            ),
            _ => bail!("録音名の日時形式を解釈できません。"),
        }
        .context("録音名の日時を解釈できません。")?;
        let mode_len = suffix.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        let (mode, sequence) = suffix.split_at(mode_len);
        ensure!(
            !mode.is_empty()
                && mode.len() <= 64
                && mode.bytes().all(|byte| byte.is_ascii_alphanumeric())
                && (1..=10).contains(&sequence.len()),
            "録音名に有効なモード・連番がありません。"
        );
        Ok(RecordingDetails {
            recorded_at,
            mode: mode.into(),
            sequence: sequence.into(),
        })
    }
}

pub(crate) struct RecordingDetails {
    pub recorded_at: NaiveDateTime,
    pub mode: String,
    pub sequence: String,
}

impl RecordingDetails {
    pub fn stem(&self) -> String {
        format!(
            "{}_{}_{}",
            self.recorded_at.format("%Y-%m-%d_%H%M%S"),
            self.mode,
            self.sequence
        )
    }
}

#[derive(Clone)]
pub struct Layout {
    root: String,
    pattern: Vec<String>,
}

impl Layout {
    pub fn new(root: &str, pattern: &str) -> Result<Self> {
        let parts: Vec<_> = if pattern.is_empty() {
            Vec::new()
        } else {
            pattern.split('/').map(str::to_owned).collect()
        };
        ensure!(
            safe_component(root)
                && parts.len() <= 12
                && parts.iter().all(|part| safe_component(part)),
            "Drive のルート名か階層パターンが不正です。"
        );
        Ok(Self {
            root: root.into(),
            pattern: parts,
        })
    }

    pub(crate) fn folders(&self, date: NaiveDateTime) -> Vec<String> {
        let year = date.format("%Y").to_string();
        let month = date.format("%m").to_string();
        let day = date.format("%d").to_string();
        std::iter::once(self.root.clone())
            .chain(self.pattern.iter().map(|part| {
                part.replace("YYYY", &year)
                    .replace("MM", &month)
                    .replace("DD", &day)
            }))
            .collect()
    }
}

pub(crate) fn key(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

pub(crate) fn hex_digest(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn safe_component(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= 255
        && !matches!(value, "." | "..")
        && !value.contains(['/', '\\'])
        && !value.chars().any(char::is_control)
}

pub(crate) fn is_mp3(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut prefix = [0u8; 3];
    let count = file.read(&mut prefix)?;
    // Restrict the probe to an ID3 tag or a frame at the start of the file.
    // Searching arbitrary container payloads can misidentify embedded bytes.
    if count < prefix.len()
        || (&prefix != b"ID3" && (prefix[0] != 0xff || prefix[1] & 0xe0 != 0xe0))
    {
        return Ok(false);
    }
    file.rewind()?;
    let input = MediaSourceStream::new(Box::new(file), Default::default());
    match symphonia::default::get_probe().format(
        &Hint::new(),
        input,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) {
        Ok(audio) => Ok(audio
            .format
            .tracks()
            .iter()
            .any(|track| track.codec_params.codec == CODEC_TYPE_MP3)),
        Err(_) => Ok(false),
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Reservation {
    pub primary_id: String,
    pub sidecar_id: Option<String>,
    pub parent_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Audio,
    Metadata,
}

impl Part {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Metadata => "metadata",
        }
    }
}

pub(crate) fn folder_properties(folder_key: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("hidock_folder_v1".into(), folder_key.into())])
}

pub(crate) fn recording_properties(recording: &Recording, part: Part) -> BTreeMap<String, String> {
    let mut properties = BTreeMap::from([
        ("hidock_recording_v1".into(), recording.identity()),
        ("hidock_part".into(), part.name().into()),
        ("sha256".into(), recording.sha256.clone()),
    ]);
    if "original_name".len() + recording.original_name.len() <= 124 {
        properties.insert("original_name".into(), recording.original_name.clone());
    }
    properties
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Sidecar {
    pub original_name: String,
    pub recorded_at: NaiveDateTime,
    pub size_bytes: u64,
    pub mode: String,
    pub sequence: String,
    pub codec: Option<String>,
    pub channels: Option<u32>,
    pub duration_seconds: Option<f64>,
    pub sha256: String,
    pub md5: String,
    pub drive_file_id: String,
    pub synced_by: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn names_and_folders_use_the_recorders_wall_time() -> Result<()> {
        for original_name in [
            "2026Dec08-091203-Rec07.hda",
            "2026Dec 8-091203-Rec07.hda",
            "20261208-091203-Rec07.hda",
        ] {
            let sample = Recording {
                original_name: original_name.into(),
                size_bytes: 1,
                sha256: "a".repeat(64),
                md5: "b".repeat(32),
                codec: None,
                channels: None,
                duration_seconds: None,
                synced_by: "test".into(),
            };
            sample.validate()?;
            let details = sample.details()?;
            assert_eq!(details.stem(), "2026-12-08_091203_Rec_07");
            let folders = Layout::new("Recordings", "YYYY/MM/YYYY-MM-DD")?;
            assert_eq!(
                folders.folders(details.recorded_at),
                ["Recordings", "2026", "12", "2026-12-08"]
            );
            assert_eq!(
                Layout::new("Recordings", "")?.folders(details.recorded_at),
                ["Recordings"]
            );
        }
        assert!(Layout::new("Recordings", "YYYY/../DD").is_err());
        Ok(())
    }

    #[test]
    fn mp3_classification_uses_media_bytes_not_filename_or_embedded_frames() -> Result<()> {
        // Two MPEG-1 Layer III frames at 96 kbps, 48 kHz, mono.
        let mut frame = [0; 288];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x74, 0xc4]);
        let mut raw = tempfile::NamedTempFile::new()?;
        raw.write_all(&frame)?;
        raw.write_all(&frame)?;
        assert!(is_mp3(raw.path())?);

        let mut container = tempfile::NamedTempFile::new()?;
        container.write_all(b"OggS")?;
        container.write_all(&frame)?;
        container.write_all(&frame)?;
        assert!(!is_mp3(container.path())?);
        Ok(())
    }
}
