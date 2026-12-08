use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

#[cfg(any(not(target_os = "android"), test))]
use std::process::Command;

use anyhow::{bail, Context, Result};
use hidock_core::{Device, Recording, Transport};
use md5::Md5;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::Builder;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct CatalogEntry {
    pub original_name: String,
    size_bytes: u32,
    catalog_version: u8,
    catalog_signature: String,
}

pub fn catalog_entry(recording: &Recording) -> CatalogEntry {
    CatalogEntry {
        original_name: recording.name.clone(),
        size_bytes: recording.size,
        catalog_version: recording.version,
        catalog_signature: recording
            .signature
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    }
}

#[derive(Deserialize, Serialize)]
pub struct Metadata {
    catalog: CatalogEntry,
    recorder_serial: String,
    #[serde(flatten)]
    hashes: Hashes,
    audio: Option<Audio>,
    probe_error: Option<String>,
}

impl Metadata {
    pub fn load(audio: &Path) -> Result<Self> {
        let sidecar = receipt_path(audio);
        let bytes = read_metadata(&sidecar)?
            .with_context(|| format!("録音メタデータが見つかりません ({})", sidecar.display()))?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("録音メタデータを読み取れません ({})", sidecar.display()))
    }

    pub(crate) fn recorder_serial(&self) -> &str {
        &self.recorder_serial
    }

    pub(crate) fn matches(&self, catalog: &CatalogEntry, serial: &str) -> bool {
        &self.catalog == catalog && self.recorder_serial == serial
    }

    pub(crate) fn key(&self) -> String {
        self.as_recording("").identity()
    }

    pub(crate) fn media_matches(&self, path: &Path) -> Result<bool> {
        if path.file_name() != Some(std::ffi::OsStr::new(&self.catalog.original_name)) {
            return Ok(false);
        }
        match fs::symlink_metadata(path) {
            Ok(metadata)
                if metadata.is_file() && metadata.len() == u64::from(self.catalog.size_bytes) => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        Ok(file_hashes(path, self.catalog.size_bytes)?.as_ref() == Some(&self.hashes))
    }

    fn as_recording(&self, synced_by: &str) -> sync_engine::Recording {
        let (codec, channels, duration_seconds) = match &self.audio {
            Some(audio) => (
                Some(audio.codec.clone()),
                audio.channels,
                audio.duration_seconds,
            ),
            None => (None, None, None),
        };
        sync_engine::Recording {
            original_name: self.catalog.original_name.clone(),
            size_bytes: u64::from(self.catalog.size_bytes),
            sha256: self.hashes.sha256.clone(),
            md5: self.hashes.md5.clone(),
            codec,
            channels,
            duration_seconds,
            synced_by: synced_by.to_owned(),
        }
    }

    pub fn into_recording(self, synced_by: &str) -> sync_engine::Recording {
        self.as_recording(synced_by)
    }
}

fn receipt_path(audio: &Path) -> PathBuf {
    let mut sidecar = audio.as_os_str().to_owned();
    sidecar.push(".json");
    PathBuf::from(sidecar)
}

#[derive(Deserialize, Serialize)]
struct Audio {
    codec: String,
    channels: Option<u32>,
    sample_rate_hz: Option<u32>,
    duration_seconds: Option<f64>,
}

#[derive(Deserialize, Serialize)]
pub struct Saved {
    pub metadata: Metadata,
    pub new_audio: bool,
}

pub fn save(
    device: &mut Device<impl Transport>,
    recording: &Recording,
    recorder_serial: &str,
    directory: &Path,
) -> Result<Saved> {
    let mut components = Path::new(&recording.name).components();
    if !matches!(components.next(), Some(Component::Normal(name)) if name == recording.name.as_str())
        || components.next().is_some()
        || recording.name.contains('\\')
    {
        return Err(hidock_core::Error::InvalidName.into());
    }
    if recording.size == 0 {
        return Err(hidock_core::Error::RecordingEmpty.into());
    }
    fs::create_dir_all(directory)?;
    let directory = directory.canonicalize()?;
    let destination = directory.join(&recording.name);
    let sidecar = receipt_path(&destination);
    let catalog = catalog_entry(recording);

    let existing = read_metadata(&sidecar)?;
    if let Some(ref data) = existing {
        let metadata: Metadata =
            serde_json::from_slice(data).context("既存の録音メタデータが読み取れません。")?;
        if metadata.catalog != catalog || metadata.recorder_serial != recorder_serial {
            bail!("同じ名前の別の録音が保存されています。別の保存先を指定してください。");
        }
        if let Some(hashes) = file_hashes(&destination, recording.size)? {
            if hashes != metadata.hashes {
                bail!("既存の録音のハッシュが保存済みの値と一致しません。");
            }
            return Ok(Saved {
                metadata,
                new_audio: false,
            });
        }
    }

    let mut audio_file = Builder::new()
        .prefix(".hidock-audio-")
        .suffix(".part")
        .tempfile_in(&directory)?;
    let hashes = {
        let mut sink = HashWriter::new(audio_file.as_file_mut());
        device.download(recording, &mut sink)?;
        sink.finish()
    };
    audio_file.as_file_mut().sync_all()?;

    if let Some(ref data) = existing {
        let metadata: Metadata = serde_json::from_slice(data)?;
        if hashes != metadata.hashes {
            bail!("P1 の録音が保存済みメタデータのハッシュと一致しません。");
        }
    }
    let audio = probe(audio_file.path());
    let probe_error = audio
        .is_none()
        .then(|| "音声形式を特定できませんでした。".into());
    let metadata = Metadata {
        catalog,
        recorder_serial: recorder_serial.into(),
        hashes,
        audio,
        probe_error,
    };

    let staged_metadata = if existing.is_none() {
        let mut file = Builder::new()
            .prefix(".hidock-json-")
            .suffix(".part")
            .tempfile_in(&directory)?;
        serde_json::to_writer_pretty(file.as_file_mut(), &metadata)?;
        file.write_all(b"\n")?;
        file.as_file_mut().sync_all()?;
        Some(file)
    } else {
        None
    };
    let new_audio = match audio_file.persist_noclobber(&destination) {
        Ok(_) => true,
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            if file_hashes(&destination, recording.size)?.as_ref() != Some(&metadata.hashes) {
                bail!("保存先に内容の異なるファイルがあります。");
            }
            false
        }
        Err(error) => return Err(error.into()),
    };
    if let Some(file) = staged_metadata {
        file.persist_noclobber(&sidecar)?;
    }
    Ok(Saved {
        metadata,
        new_audio,
    })
}

fn read_metadata(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(16 * 1024).read_to_end(&mut bytes)?;
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn file_hashes(path: &Path, expected_size: u32) -> Result<Option<Hashes>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let state = file.metadata()?;
    if !state.is_file() || state.len() != u64::from(expected_size) {
        bail!("同名の保存先が存在し、録音とサイズが一致しません。");
    }
    let mut sink = HashWriter::new(io::sink());
    let copied = io::copy(&mut file, &mut sink)?;
    if copied != u64::from(expected_size) {
        bail!("確認中にローカルの録音サイズが変化しました。");
    }
    Ok(Some(sink.finish()))
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
struct Hashes {
    sha256: String,
    md5: String,
}

struct HashWriter<W> {
    inner: W,
    sha256: Sha256,
    md5: Md5,
}

impl<W> HashWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            sha256: Sha256::new(),
            md5: Md5::new(),
        }
    }

    fn finish(self) -> Hashes {
        Hashes {
            sha256: format!("{:x}", self.sha256.finalize()),
            md5: format!("{:x}", self.md5.finalize()),
        }
    }
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.sha256.update(&bytes[..written]);
        self.md5.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(not(target_os = "android"))]
#[derive(Deserialize)]
struct ProbeResult {
    streams: Vec<ProbeStream>,
    format: Option<ProbeFormat>,
}

#[cfg(not(target_os = "android"))]
#[derive(Deserialize)]
struct ProbeStream {
    codec_name: String,
    channels: Option<u32>,
    sample_rate: Option<String>,
    duration: Option<String>,
}

#[cfg(not(target_os = "android"))]
#[derive(Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
}

#[cfg(not(target_os = "android"))]
fn probe(file: &Path) -> Option<Audio> {
    let executables: &[&str] = if cfg!(target_os = "macos") {
        &[
            "ffprobe",
            "/opt/homebrew/bin/ffprobe",
            "/usr/local/bin/ffprobe",
        ]
    } else {
        &["ffprobe"]
    };
    let output = executables.iter().find_map(|executable| {
        Command::new(executable)
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=codec_name,channels,sample_rate,duration:format=duration",
                "-of",
                "json",
                "-i",
            ])
            .arg(file)
            .output()
            .ok()
    })?;
    if !output.status.success() {
        return None;
    }
    let result: ProbeResult = serde_json::from_slice(&output.stdout).ok()?;
    let stream = result.streams.into_iter().next()?;
    let duration = stream
        .duration
        .and_then(parse_duration)
        .or_else(|| result.format?.duration.and_then(parse_duration));
    Some(Audio {
        codec: stream.codec_name,
        channels: stream.channels,
        sample_rate_hz: stream.sample_rate.and_then(|rate| rate.parse().ok()),
        duration_seconds: duration,
    })
}

#[cfg(not(target_os = "android"))]
fn parse_duration(value: String) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
}

// Android recordings are commonly raw MPEG Layer III or Ogg Opus. The
// demuxer supplies metadata directly without an external audio executable.
#[cfg(target_os = "android")]
fn probe(file: &Path) -> Option<Audio> {
    use std::io::Seek;
    use symphonia::{
        core::{
            codecs::{CODEC_TYPE_MP3, CODEC_TYPE_OPUS},
            formats::FormatOptions,
            io::MediaSourceStream,
            meta::MetadataOptions,
            probe::Hint,
        },
        default::get_probe,
    };

    let mut input = File::open(file).ok()?;
    let mut signature = [0; 4];
    input.read_exact(&mut signature).ok()?;
    let (expected_codec, codec) = if &signature == b"OggS" {
        (CODEC_TYPE_OPUS, "opus")
    } else if signature.starts_with(b"ID3") || signature[0] == 0xff && signature[1] & 0xe0 == 0xe0 {
        (CODEC_TYPE_MP3, "mp3")
    } else {
        return None;
    };
    input.rewind().ok()?;
    let stream = MediaSourceStream::new(Box::new(input), Default::default());
    let media = get_probe()
        .format(
            &Hint::new(),
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    let parameters = &media
        .format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec == expected_codec)?
        .codec_params;
    let duration_seconds =
        parameters
            .n_frames
            .zip(parameters.time_base)
            .map(|(frames, time_base)| {
                let duration = time_base.calc_time(frames);
                duration.seconds as f64 + duration.frac
            });
    Some(Audio {
        codec: codec.into(),
        channels: parameters.channels.map(|channels| channels.count() as u32),
        sample_rate_hz: parameters.sample_rate,
        duration_seconds,
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, time::Duration};

    use hidock_core::Error;

    use super::*;

    #[derive(Default)]
    struct Mock {
        replies: VecDeque<Vec<u8>>,
    }

    impl Transport for Mock {
        fn send(&mut self, _: &[u8], _: Duration) -> Result<(), Error> {
            Ok(())
        }

        fn receive(&mut self, _: Duration) -> Result<Vec<u8>, Error> {
            self.replies.pop_front().ok_or(Error::Timeout)
        }
    }

    fn response(command: u16, sequence: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x12, 0x34];
        bytes.extend(command.to_be_bytes());
        bytes.extend(sequence.to_be_bytes());
        bytes.extend((body.len() as u32).to_be_bytes());
        bytes.extend(body);
        bytes
    }

    fn transfer(bytes: &[u8]) -> Device<Mock> {
        Device::new(Mock {
            replies: [response(0x1d, 1, &[]), response(5, 2, bytes)].into(),
        })
    }

    fn minimal_wav() -> Vec<u8> {
        let mut wav = b"RIFF".to_vec();
        wav.extend(164u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(8_000u32.to_le_bytes());
        wav.extend(16_000u32.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(128u32.to_le_bytes());
        wav.extend([0; 128]);
        wav
    }

    fn recording(size: usize) -> Recording {
        Recording {
            name: "sample.hda".into(),
            size: size as u32,
            version: 5,
            signature: [0; 16],
        }
    }

    #[test]
    fn failed_transfer_leaves_no_published_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut device = transfer(b"short");
        assert!(save(&mut device, &recording(10), "test", directory.path()).is_err());
        assert!(directory.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn reads_phase_one_receipt_for_upload_when_probe_metadata_is_absent() {
        let directory = tempfile::tempdir().unwrap();
        let audio = directory.path().join("local copy.hda");
        fs::write(
            receipt_path(&audio),
            r#"{
                "catalog": {
                    "original_name":"2026Jan01-120000-Rec00.hda",
                    "size_bytes":18,
                    "catalog_version":5,
                    "catalog_signature":"opaque"
                },
                "recorder_serial":"local-recorder",
                "sha256":"original-sha256",
                "md5":"original-md5",
                "audio":null,
                "probe_error":"unavailable"
            }"#,
        )
        .unwrap();
        let recording = Metadata::load(&audio)
            .unwrap()
            .into_recording("example device");
        assert_eq!(recording.original_name, "2026Jan01-120000-Rec00.hda");
        assert_eq!(recording.size_bytes, 18);
        assert_eq!(recording.sha256, "original-sha256");
        assert_eq!(recording.md5, "original-md5");
        assert!(recording.codec.is_none());
        assert_eq!(recording.synced_by, "example device");
    }

    #[test]
    fn saves_original_and_metadata_then_reuses_verified_copy() {
        let directory = tempfile::tempdir().unwrap();
        let wav = minimal_wav();
        let recording = recording(wav.len());
        let stored = save(&mut transfer(&wav), &recording, "test", directory.path()).unwrap();
        assert!(stored.new_audio);
        assert_eq!(fs::read(directory.path().join("sample.hda")).unwrap(), wav);
        if Command::new("ffprobe").arg("-version").output().is_ok() {
            let audio = stored.metadata.audio.unwrap();
            assert_eq!(audio.codec, "pcm_s16le");
            assert_eq!(audio.channels, Some(1));
        }
        let existing = save(
            &mut Device::new(Mock::default()),
            &recording,
            "test",
            directory.path(),
        )
        .unwrap();
        assert!(!existing.new_audio);
    }

    #[test]
    fn preserves_same_size_conflicting_destination() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("sample.hda");
        fs::write(&file, b"existing").unwrap();
        assert!(save(
            &mut transfer(b"new data"),
            &recording(8),
            "test",
            directory.path()
        )
        .is_err());
        assert_eq!(fs::read(file).unwrap(), b"existing");
        assert!(!directory.path().join("sample.hda.json").exists());
    }
}
