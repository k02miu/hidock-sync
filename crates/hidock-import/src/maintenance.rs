use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use hidock_core::{Device, Error, RecordingStatus, Transport};
use sha2::{Digest, Sha256};
use sync_engine::{Engine, Queue};

use crate::{catalog_entry, Metadata};

pub(crate) fn device_capture_directory(captures: &Path, serial: &str) -> PathBuf {
    captures.join(format!("{:x}", Sha256::digest(serial.as_bytes())))
}

/// Purge only locally managed, verified media whose audio and sidecar were
/// both uploaded. Keep short receipts to avoid re-downloading from the P1.
pub fn prune_local_copies(queue: &Queue, captures: &Path, days: u16) -> Result<usize> {
    if days == 0 {
        return Ok(0);
    }
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    let cutoff = now - i64::from(days) * 86_400;
    let expired = queue.expired(cutoff)?;
    if expired.is_empty() {
        return Ok(0);
    }
    let mut removed = 0;
    if let Some(devices) = read_dir_if_exists(captures)? {
        for device in devices {
            let device = device?;
            if !device.file_type()?.is_dir()
                || !device
                    .file_name()
                    .to_str()
                    .is_some_and(capture_directory_name)
            {
                continue;
            }
            for file in fs::read_dir(device.path())? {
                let file = file?;
                if !file.file_type()?.is_file() {
                    continue;
                }
                let media = file.path();
                if !media
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| matches!(ext, "hda" | "mp3"))
                {
                    continue;
                }
                let Ok(receipt) = Metadata::load(&media) else {
                    continue;
                };
                if !expired.contains(&receipt.key())
                    || device_capture_directory(captures, receipt.recorder_serial())
                        != device.path()
                    || !receipt.media_matches(&media)?
                {
                    continue;
                }
                match fs::remove_file(&media) {
                    Ok(()) => removed += 1,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).context("期限切れのローカル音声を削除できませんでした。")
                    }
                }
            }
        }
    }
    removed += queue.prune_expired_spool(cutoff)?;
    Ok(removed)
}

fn capture_directory_name(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn read_dir_if_exists(path: &Path) -> io::Result<Option<fs::ReadDir>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::read_dir(path).map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Remove only recordings present on this P1 with their original local receipt,
/// independently verified Drive audio/sidecar, and fresh on-device content.
pub async fn delete_synced_recordings<T: Transport>(
    device: &mut Device<T>,
    queue: &mut Queue,
    captures: &Path,
    engine: &Engine,
    enabled: impl Fn() -> bool,
) -> Result<usize> {
    if !enabled() || device.recording_status()? != RecordingStatus::Idle {
        return Ok(0);
    }
    let serial = device.info()?.serial;
    if serial.is_empty() {
        return Ok(0);
    }
    let directory = device_capture_directory(captures, &serial);
    if !fs::symlink_metadata(&directory).is_ok_and(|meta| meta.is_dir()) {
        return Ok(0);
    }
    let mut keys = HashSet::new();
    for recording in device.list()? {
        let Ok(receipt) = Metadata::load(&directory.join(&recording.name)) else {
            continue;
        };
        if receipt.matches(&catalog_entry(&recording), &serial) {
            keys.insert(receipt.key());
        }
    }
    if keys.is_empty() {
        return Ok(0);
    }

    let proofs = engine.verified_deletions(queue, &keys).await?;
    let mut removed = 0;
    for proof in proofs {
        if !enabled() {
            break;
        }
        let mut latch_error = None;
        let result = device.delete_verified_if(
            &proof.original_name,
            proof.size_bytes,
            &proof.sha256,
            &proof.md5,
            || {
                if !enabled() {
                    return false;
                }
                match queue.reserve_device_deletion(&proof.key) {
                    Ok(reserved) => reserved && enabled(),
                    Err(error) => {
                        latch_error = Some(error);
                        false
                    }
                }
            },
        );
        if let Some(error) = latch_error {
            return Err(error).context("P1 削除の試行を記録できませんでした。");
        }
        match result {
            Ok(()) => removed += 1,
            Err(Error::DeletionNotAuthorized) => break,
            Err(error) => return Err(error).context("P1 本体の削除を完了できませんでした。"),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use md5::Md5;
    use serde_json::json;

    #[test]
    fn retention_removes_verified_media_and_spool_but_keeps_receipt_and_changed_file() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let captures = temp.path().join("captures");
        let queue_path = temp.path().join("queue");
        let directory = device_capture_directory(&captures, "test-recorder");
        fs::create_dir_all(&directory)?;
        let mut queue = Queue::open(&queue_path)?;
        let bytes = b"synthetic recording";
        let paths = ["2026Dec08-120000-Rec00.hda", "2026Dec08-120000-Rec01.hda"]
            .map(|name| directory.join(name));

        let mut keys = Vec::new();
        for path in &paths {
            let name = path.file_name().unwrap().to_str().unwrap();
            fs::write(path, bytes)?;
            fs::write(
                path.with_extension("hda.json"),
                serde_json::to_vec(&json!({
                    "catalog": {
                        "original_name": name,
                        "size_bytes": bytes.len(),
                        "catalog_version": 1,
                        "catalog_signature": "00000000000000000000000000000000",
                    },
                    "recorder_serial": "test-recorder",
                    "sha256": format!("{:x}", Sha256::digest(bytes)),
                    "md5": format!("{:x}", Md5::digest(bytes)),
                    "audio": null,
                    "probe_error": null,
                }))?,
            )?;
            let receipt = Metadata::load(path)?;
            keys.push(queue.enqueue(&receipt.into_recording("test"), path)?);
        }

        drop(queue);
        let database = rusqlite::Connection::open(queue_path.join("queue.sqlite3"))?;
        database.execute(
            "UPDATE jobs SET audio_complete=1, metadata_complete=1, completed_at=0",
            [],
        )?;
        drop(database);
        let queue = Queue::open(&queue_path)?;
        fs::write(&paths[1], b"manually replaced recording")?;

        assert_eq!(prune_local_copies(&queue, &captures, 0)?, 0);
        assert!(paths[0].exists());
        assert_eq!(prune_local_copies(&queue, &captures, 1)?, 3);
        assert!(!paths[0].exists());
        assert!(paths[0].with_extension("hda.json").exists());
        assert!(paths[1].exists());
        for key in keys {
            assert!(queue.completed(&key)?);
            assert!(!queue_path.join("spool").join(key).exists());
        }
        assert_eq!(prune_local_copies(&queue, &captures, 1)?, 0);
        Ok(())
    }
}
