mod sync;

use std::{num::NonZeroUsize, path::PathBuf};

#[cfg(target_os = "macos")]
use anyhow::Context;
use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
#[cfg(target_os = "macos")]
use hidock_core::{Device, Error, RecordingStatus, Transport};
#[cfg(target_os = "macos")]
use hidock_import::{catalog_entry, save};
#[cfg(target_os = "macos")]
use serde_json::json;

#[derive(Parser)]
#[command(version, about = "Read-only USB import and Drive sync for HiDock P1")]
struct Args {
    /// Select one device using its USB descriptor serial.
    #[arg(long, global = true)]
    usb_serial: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Usb(UsbCommand),
    /// Queue local recordings saved by download or download-all, then upload them.
    Upload {
        /// Audio paths with adjacent Phase 1 <file>.json receipts.
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        #[command(flatten)]
        options: sync::Options,
    },
    /// Import recordings from USB and process the persistent Drive upload queue.
    Sync {
        /// Process the local queue without opening the USB recorder.
        #[arg(long)]
        skip_usb: bool,
        #[command(flatten)]
        options: sync::Options,
    },
}

#[derive(Subcommand)]
enum UsbCommand {
    /// Read model, firmware and serial from the P1.
    Info {
        /// Also read the current recording snapshot.
        #[arg(long)]
        recording_status: bool,
    },
    /// Read the recording catalog as JSON.
    List,
    /// Download one exact original filename and write its metadata JSON.
    Download {
        name: String,
        /// Directory where the original file and its JSON will be saved.
        #[arg(short, long, default_value = ".")]
        output_dir: PathBuf,
    },
    /// Download recordings that have no verified local copy.
    DownloadAll {
        /// Directory where originals and metadata will be saved.
        output_dir: PathBuf,
        /// Limit the number of newly downloaded recordings.
        #[arg(long)]
        limit: Option<NonZeroUsize>,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    match args.command {
        Command::Usb(command) => run_usb(command, args.usb_serial.as_deref()),
        Command::Upload { files, options } => sync::upload(&files, options).await,
        Command::Sync { skip_usb, options } => {
            sync::run(args.usb_serial.as_deref(), skip_usb, options).await
        }
    }
}

#[cfg(target_os = "macos")]
fn run_usb(command: UsbCommand, serial: Option<&str>) -> Result<()> {
    let transport = hidock_core::usb::UsbTransport::open(serial)?;
    run_usb_command(&mut Device::new(transport), command)
}

#[cfg(not(target_os = "macos"))]
fn run_usb(_: UsbCommand, _: Option<&str>) -> Result<()> {
    bail!("この CLI の USB アダプターは macOS 向けです。")
}

#[cfg(target_os = "macos")]
fn run_usb_command(device: &mut Device<impl Transport>, command: UsbCommand) -> Result<()> {
    let result = match command {
        UsbCommand::Info { recording_status } => {
            let info = device.info().context("Jensen デバイス情報 (0x0001)")?;
            let [major, minor, patch] = info.firmware;
            let mut result = json!({
                "model": "HiDock P1",
                "firmware": format!("{major}.{minor}.{patch}"),
                "serial": info.serial,
            });
            if recording_status {
                result["recording_status"] = match device
                    .recording_status()
                    .context("Jensen 録音状態 (0x001D)")?
                {
                    RecordingStatus::Idle => json!({"state": "idle"}),
                    RecordingStatus::Active {
                        name,
                        kind,
                        seconds,
                    } => {
                        json!({"state": "active", "name": name, "kind": kind, "seconds": seconds})
                    }
                };
            }
            result
        }
        UsbCommand::List => json!(device.list()?.iter().map(catalog_entry).collect::<Vec<_>>()),
        UsbCommand::Download { name, output_dir } => {
            let serial = device
                .info()
                .context("Jensen デバイス情報 (0x0001)")?
                .serial;
            let catalog = device.list()?;
            let Some(recording) = catalog.iter().find(|recording| recording.name == name) else {
                bail!("指定した名前の録音は P1 に見つかりません。");
            };
            json!(save(device, recording, &serial, &output_dir)?.metadata)
        }
        UsbCommand::DownloadAll { output_dir, limit } => {
            let serial = device
                .info()
                .context("Jensen デバイス情報 (0x0001)")?
                .serial;
            let catalog = device.list()?;
            let mut result = Vec::new();
            let mut downloaded = 0;
            let mut deferred = 0;
            for recording in &catalog {
                match save(device, recording, &serial, &output_dir) {
                    Ok(saved) => {
                        downloaded += usize::from(saved.new_audio);
                        result.push(saved);
                        if limit.is_some_and(|limit| downloaded == limit.get()) {
                            break;
                        }
                    }
                    Err(error)
                        if matches!(
                            error.downcast_ref::<Error>(),
                            Some(Error::RecordingActive | Error::RecordingEmpty)
                        ) =>
                    {
                        deferred += 1
                    }
                    Err(error) => return Err(error),
                }
            }
            json!({
                "catalog_count": catalog.len(),
                "downloaded": downloaded,
                "deferred": deferred,
                "recordings": result,
            })
        }
    };
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
