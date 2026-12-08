use std::time::{Duration, Instant};

use serde::Serialize;

use super::{Command, Device, Error, RecordingQuality, RecordingStatus, Transport};

const TELEMETRY_TIMEOUT: Duration = Duration::from_secs(2);
const MIB: u64 = 1024 * 1024;

/// A read-only sample of the P1. Unavailable optional data is represented by `None`.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct DeviceSnapshot {
    pub firmware: String,
    pub recording: String,
    pub recording_seconds: Option<u16>,
    pub recording_kind: Option<u8>,
    pub count: Option<u32>,
    pub battery_percent: Option<u8>,
    pub battery_state: Option<String>,
    pub storage_total_bytes: Option<u64>,
    pub storage_free_bytes: Option<u64>,
    pub quality: Option<String>,
    pub auto_record: Option<bool>,
    pub notification: Option<bool>,
}

impl<T: Transport> Device<T> {
    /// Read current status and telemetry without modifying the recorder.
    pub fn snapshot(&mut self) -> Result<DeviceSnapshot, Error> {
        let [major, minor, patch] = self.info()?.firmware;
        let (recording, recording_seconds, recording_kind) = match self.recording_status()? {
            RecordingStatus::Idle => ("idle", None, None),
            RecordingStatus::Active { seconds, kind, .. } => ("active", Some(seconds), Some(kind)),
        };

        // Response formats follow the P1 examples in hidock-python (MIT).
        // https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/protocol.py
        let count = self.optional(Command::Count).as_deref().and_then(word);
        let (battery_percent, battery_state) = self
            .optional(Command::Battery)
            .as_deref()
            .and_then(battery)
            .map_or((None, None), |(percent, state)| {
                (Some(percent), Some(state.to_owned()))
            });
        let (storage_total_bytes, storage_free_bytes) = self
            .optional(Command::Storage)
            .as_deref()
            .and_then(storage)
            .map_or((None, None), |(total, free)| (Some(total), Some(free)));
        let quality = self
            .optional(Command::Quality)
            .as_deref()
            .and_then(word)
            .map(|code| {
                RecordingQuality::from_code(code).map_or("unknown", RecordingQuality::label)
            })
            .map(str::to_owned);
        let (auto_record, notification) = self
            .optional(Command::Settings)
            .as_deref()
            .map_or((None, None), settings);

        Ok(DeviceSnapshot {
            firmware: format!("{major}.{minor}.{patch}"),
            recording: recording.to_owned(),
            recording_seconds,
            recording_kind,
            count,
            battery_percent,
            battery_state,
            storage_total_bytes,
            storage_free_bytes,
            quality,
            auto_record,
            notification,
        })
    }

    fn optional(&mut self, command: Command) -> Option<Vec<u8>> {
        // A transport/framing failure leaves the session pending. Fully consumed
        // replies are safe to parse independently, even if their format is unknown.
        let start = Instant::now();
        let sequence = self
            .request_with_timeout(command, &[], TELEMETRY_TIMEOUT)
            .ok()?;
        let remaining = TELEMETRY_TIMEOUT.saturating_sub(start.elapsed());
        let body = self.receive(command, sequence, remaining).ok()?;
        self.pending = false;
        Some(body)
    }
}

fn word(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn battery(bytes: &[u8]) -> Option<(u8, &'static str)> {
    let [state, percent @ 0..=100, _, _, _, _] = bytes else {
        return None;
    };
    let state = match state {
        0 => "idle",
        1 => "charging",
        2 => "full",
        _ => "unknown",
    };
    Some((*percent, state))
}

fn storage(bytes: &[u8]) -> Option<(u64, u64)> {
    bytes.get(8..12)?; // The third word is an opaque status code.
    let free_mib = word(bytes.get(..4)?)?;
    let total_mib = word(bytes.get(4..8)?)?;
    if !(100..=256 * 1024).contains(&total_mib) || free_mib > total_mib {
        return None;
    }
    Some((u64::from(total_mib) * MIB, u64::from(free_mib) * MIB))
}

pub(super) fn settings(bytes: &[u8]) -> (Option<bool>, Option<bool>) {
    if bytes.len() < 8 || !bytes.len().is_multiple_of(4) {
        return (None, None);
    }
    let setting = |range| match bytes.get(range).and_then(word) {
        Some(1) => Some(true),
        Some(2) => Some(false),
        _ => None,
    };
    (setting(0..4), setting(8..12))
}
