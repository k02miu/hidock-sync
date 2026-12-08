//! Read-only P1 capture and local recording import shared by the CLI and app.
mod local;
mod maintenance;

use std::{fs, io, path::Path};

use anyhow::{Context, Result};
use hidock_core::{Device, Error, Transport};
use serde::Serialize;
use sync_engine::Queue;

pub use local::{catalog_entry, save, CatalogEntry, Metadata, Saved};
pub use maintenance::{delete_synced_recordings, prune_local_copies};

#[derive(Default, Serialize)]
pub struct ImportReport {
    pub local_files: usize,
    pub downloaded: usize,
    pub deferred: usize,
    pub errors: Vec<String>,
}

pub fn adopt_file(queue: &mut Queue, file: &Path, synced_by: &str, report: &mut ImportReport) {
    let result = Metadata::load(file)
        .and_then(|metadata| queue.enqueue(&metadata.into_recording(synced_by), file));
    match result {
        Ok(_) => report.local_files += 1,
        Err(error) => report.errors.push(format!("{}: {error:#}", file.display())),
    }
}

pub fn recover_captures(
    queue: &mut Queue,
    captures: &Path,
    synced_by: &str,
    report: &mut ImportReport,
) {
    let devices = match fs::read_dir(captures) {
        Ok(devices) => devices,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            report.errors.push(format!("保存済み録音の一覧: {error}"));
            return;
        }
    };

    for device in devices {
        let recovered = (|| -> io::Result<()> {
            let device = device?;
            if device.file_type()?.is_dir() {
                for receipt in fs::read_dir(device.path())? {
                    let receipt = receipt?;
                    if receipt.file_type()?.is_file() {
                        let name = receipt.file_name();
                        if let Some(audio) =
                            name.to_str().and_then(|name| name.strip_suffix(".json"))
                        {
                            adopt_file(queue, &device.path().join(audio), synced_by, report);
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = recovered {
            report
                .errors
                .push(format!("保存済み録音の読み取り: {error}"));
        }
    }
}

/// Read catalogued recordings into the local queue. Reports the number of
/// processed catalogue entries and the total before each file, and reports
/// the total once more when the scan finishes.
#[cfg(target_os = "macos")]
pub fn capture_mac(
    queue: &mut Queue,
    captures: &Path,
    usb_serial: Option<&str>,
    synced_by: &str,
    report: &mut ImportReport,
    progress: impl FnMut(usize, usize),
) -> Result<()> {
    let mut device = Device::new(hidock_core::usb::UsbTransport::open(usb_serial)?);
    capture_device(&mut device, queue, captures, synced_by, report, progress)
}

/// Save and enqueue recordings from an already connected, read-only P1 session.
pub fn capture_device(
    device: &mut Device<impl Transport>,
    queue: &mut Queue,
    captures: &Path,
    synced_by: &str,
    report: &mut ImportReport,
    mut progress: impl FnMut(usize, usize),
) -> Result<()> {
    let info = device.info().context("Jensen デバイス情報 (0x0001)")?;
    let directory = maintenance::device_capture_directory(captures, &info.serial);
    let recordings = device.list()?;
    let total = recordings.len();
    for (index, recording) in recordings.iter().enumerate() {
        progress(index, total);
        let destination = directory.join(&recording.name);
        if fs::symlink_metadata(&destination)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            if let Ok(receipt) = Metadata::load(&destination) {
                if receipt.matches(&catalog_entry(recording), &info.serial)
                    && queue.completed(&receipt.key())?
                {
                    continue;
                }
            }
        }
        let saved = match save(device, recording, &info.serial, &directory) {
            Ok(saved) => saved,
            Err(error)
                if matches!(
                    error.downcast_ref::<Error>(),
                    Some(Error::RecordingActive | Error::RecordingEmpty)
                ) =>
            {
                report.deferred += 1;
                continue;
            }
            Err(error) => {
                if error.downcast_ref::<Error>().is_some() {
                    return Err(error);
                }
                report.errors.push(format!("{}: {error:#}", recording.name));
                continue;
            }
        };
        report.downloaded += usize::from(saved.new_audio);
        if let Err(error) = queue.enqueue(
            &saved.metadata.into_recording(synced_by),
            &directory.join(&recording.name),
        ) {
            report.errors.push(format!("{}: {error:#}", recording.name));
        }
    }
    progress(total, total);
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn capture_mac(
    _: &mut Queue,
    _: &Path,
    _: Option<&str>,
    _: &str,
    _: &mut ImportReport,
    _: impl FnMut(usize, usize),
) -> Result<()> {
    anyhow::bail!("USB からの取り込みには macOS が必要です。キューの処理のみなら --skip-usb を指定してください。")
}
