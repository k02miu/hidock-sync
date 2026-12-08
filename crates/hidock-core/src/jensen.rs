use std::{
    collections::HashSet,
    io::{self, Write},
    time::{Duration, Instant},
};

mod controls;
mod deletion;
mod telemetry;
pub use controls::{DeviceChange, RecordingQuality};
pub use telemetry::DeviceSnapshot;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("USB communication failed: {0}")]
    Usb(String),
    #[error("timed out waiting for the P1")]
    Timeout,
    #[error("invalid Jensen response: {0}")]
    Protocol(&'static str),
    #[error("the session must be reopened after a failed operation")]
    ReopenRequired,
    #[error("the file is still recording")]
    RecordingActive,
    #[error("the file is empty and may still be recording")]
    RecordingEmpty,
    #[error("invalid recorder filename")]
    InvalidName,
    #[error("P1 本体設定の変更にはファームウェア 1.4.7 が必要です。")]
    UnsupportedSettingsFirmware,
    #[error("録音を停止してから P1 本体設定を変更してください。")]
    SettingWhileRecording,
    #[error("P1 本体設定の現在値を確認できませんでした。")]
    SettingUnavailable,
    #[error("P1 が設定変更を拒否しました（応答コード {0}）。")]
    SettingRejected(u8),
    #[error("設定変更後に読み戻した値が一致しません。P1 の状態を確認してください。")]
    SettingReadbackMismatch,
    #[error("P1 本体設定の変更結果を確認できません。状態を更新してください。")]
    UnconfirmedSettingChange(#[source] Box<Error>),
    #[error("P1 本体の録音を削除するにはファームウェア 1.4.7 が必要です。")]
    UnsupportedDeletionFirmware,
    #[error("録音を停止してから P1 本体の録音を削除してください。")]
    DeletionWhileRecording,
    #[error("削除前の照合に必要なサイズまたはハッシュが不正です。")]
    InvalidDeletionProof,
    #[error("削除対象の録音が P1 本体の一覧にありません。")]
    DeletionMissing,
    #[error("削除対象の録音のサイズまたは一覧情報が一致しません。")]
    DeletionCatalogMismatch,
    #[error("削除対象の録音の SHA-256 または MD5 が一致しません。")]
    DeletionHashMismatch,
    #[error("P1 本体からの録音削除が許可されていません。")]
    DeletionNotAuthorized,
    #[error("P1 が録音の削除を拒否しました（応答コード {0}）。")]
    DeletionRejected(u8),
    #[error("P1 本体の削除結果を確認できません。一覧を読み直して確認してください。")]
    UnconfirmedDeletion(#[source] Box<Error>),
    #[error("failed to save recording: {0}")]
    Output(#[from] io::Error),
}

/// One exclusive bulk session. Empty reads are permitted, including USB ZLPs.
pub trait Transport {
    fn send(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), Error>;
    fn receive(&mut self, timeout: Duration) -> Result<Vec<u8>, Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub firmware: [u8; 3],
    pub serial: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recording {
    pub name: String,
    pub size: u32,
    pub version: u8,
    /// Opaque bytes from the recorder's catalog.
    pub signature: [u8; 16],
}

#[derive(Debug, PartialEq, Eq)]
pub enum RecordingStatus {
    Idle,
    Active {
        name: String,
        kind: u8,
        seconds: u16,
    },
}

const HEADER_SIZE: usize = 12;
const MAX_BODY: usize = 1024 * 1024;
const MAX_CATALOG: usize = 32 * 1024 * 1024;
const MAX_RECORDINGS: usize = 65_536;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);

#[repr(u16)]
#[derive(Clone, Copy)]
enum Command {
    Info = 0x0001,
    Catalog = 0x0004,
    Download = 0x0005,
    Count = 0x0006,
    Delete = 0x0007,
    Settings = 0x000b,
    SetSettings = 0x000c,
    Storage = 0x0010,
    RecordingStatus = 0x001d,
    SetQuality = 0x001e,
    Quality = 0x001f,
    Battery = 0x1004,
}

pub struct Device<T> {
    transport: T,
    sequence: u32,
    pending: bool,
    buffer: Vec<u8>,
    consumed: usize,
}

impl<T: Transport> Device<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            sequence: 0,
            pending: false,
            buffer: Vec::new(),
            consumed: 0,
        }
    }

    pub fn info(&mut self) -> Result<DeviceInfo, Error> {
        let sequence = self.request(Command::Info, &[])?;
        let body = self.receive(Command::Info, sequence, COMMAND_TIMEOUT)?;
        if body.len() < 4 {
            return Err(Error::Protocol("truncated device information"));
        }
        let serial = trim_nuls(&body[4..]);
        if !serial.is_ascii() {
            return Err(Error::Protocol("invalid device serial"));
        }
        self.pending = false;
        Ok(DeviceInfo {
            firmware: [body[1], body[2], body[3]],
            serial: String::from_utf8_lossy(serial).into_owned(),
        })
    }

    pub fn recording_status(&mut self) -> Result<RecordingStatus, Error> {
        let sequence = self.request(Command::RecordingStatus, &[])?;
        let body = self.receive(Command::RecordingStatus, sequence, COMMAND_TIMEOUT)?;
        let status = parse_status(&body)?;
        self.pending = false;
        Ok(status)
    }

    pub fn list(&mut self) -> Result<Vec<Recording>, Error> {
        let sequence = self.request(Command::Count, &[])?;
        let count_bytes = self.receive(Command::Count, sequence, COMMAND_TIMEOUT)?;
        let count_bytes = count_bytes
            .try_into()
            .map_err(|_| Error::Protocol("invalid catalog count"))?;
        let count = u32::from_be_bytes(count_bytes);
        self.pending = false;

        let sequence = self.request(Command::Catalog, &[])?;
        let mut catalog = self.receive(Command::Catalog, sequence, STREAM_TIMEOUT)?;
        if catalog.is_empty() && count == 0 {
            self.pending = false;
            return Ok(Vec::new());
        }
        self.extend_catalog(sequence, &mut catalog, 2)?;
        let (count, mut offset) = if catalog.starts_with(&[0xff, 0xff]) {
            self.extend_catalog(sequence, &mut catalog, 6)?;
            (
                u32::from_be_bytes([catalog[2], catalog[3], catalog[4], catalog[5]]),
                6,
            )
        } else {
            (count, 0)
        };
        let count = count as usize;
        if count > MAX_RECORDINGS {
            return Err(Error::Protocol("catalog contains too many recordings"));
        }

        let mut entries = Vec::with_capacity(count);
        let mut names = HashSet::with_capacity(count);
        for _ in 0..count {
            self.extend_catalog(sequence, &mut catalog, offset + 4)?;
            let name_len = read_u24(&catalog[offset + 1..offset + 4]);
            if !(1..=1024).contains(&name_len) {
                return Err(Error::Protocol("invalid catalog filename length"));
            }
            let end = offset + 4 + name_len + 26;
            self.extend_catalog(sequence, &mut catalog, end)?;
            let entry = parse_entry(&catalog[offset..end], name_len)?;
            if !names.insert(entry.name.clone()) {
                return Err(Error::Protocol("duplicate catalog filename"));
            }
            entries.push(entry);
            offset = end;
        }
        if catalog.len() != offset {
            return Err(Error::Protocol("unexpected bytes after catalog"));
        }
        self.pending = false;
        Ok(entries)
    }

    /// Check the current recording before sending the transfer request.
    /// A failed transfer invalidates this session and leaves the sink unpublished.
    pub fn download(&mut self, recording: &Recording, mut sink: impl Write) -> Result<(), Error> {
        validate_name(&recording.name)?;
        if recording.size == 0 {
            return Err(Error::RecordingEmpty);
        }
        if let RecordingStatus::Active { name, .. } = self.recording_status()? {
            if name == recording.name {
                return Err(Error::RecordingActive);
            }
        }

        let sequence = self.request(Command::Download, recording.name.as_bytes())?;
        let mut remaining = recording.size as usize;
        while remaining > 0 {
            let body = self.receive(Command::Download, sequence, STREAM_TIMEOUT)?;
            if body.is_empty() || body.len() > remaining {
                return Err(Error::Protocol("download length differs from catalog"));
            }
            sink.write_all(&body)?;
            remaining -= body.len();
        }
        self.pending = false;
        Ok(())
    }

    fn extend_catalog(
        &mut self,
        sequence: u32,
        catalog: &mut Vec<u8>,
        required: usize,
    ) -> Result<(), Error> {
        while catalog.len() < required {
            let block = self.receive(Command::Catalog, sequence, STREAM_TIMEOUT)?;
            if block.is_empty() {
                return Err(Error::Protocol("catalog ended early"));
            }
            if catalog.len() + block.len() > MAX_CATALOG {
                return Err(Error::Protocol("catalog exceeds size limit"));
            }
            catalog.extend(block);
        }
        Ok(())
    }

    fn request(&mut self, command: Command, body: &[u8]) -> Result<u32, Error> {
        self.request_with_timeout(command, body, COMMAND_TIMEOUT)
    }

    fn request_with_timeout(
        &mut self,
        command: Command,
        body: &[u8],
        timeout: Duration,
    ) -> Result<u32, Error> {
        if self.pending {
            return Err(Error::ReopenRequired);
        }
        self.pending = true;
        self.sequence = self.sequence.checked_add(1).unwrap_or(1);
        let mut bytes = Vec::with_capacity(HEADER_SIZE + body.len());
        bytes.extend_from_slice(&[0x12, 0x34]);
        bytes.extend_from_slice(&(command as u16).to_be_bytes());
        bytes.extend_from_slice(&self.sequence.to_be_bytes());
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend_from_slice(body);
        self.transport.send(&bytes, timeout)?;
        Ok(self.sequence)
    }

    fn receive(
        &mut self,
        command: Command,
        sequence: u32,
        timeout: Duration,
    ) -> Result<Vec<u8>, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::Timeout);
            }
            let bytes = &self.buffer[self.consumed..];
            if bytes.len() >= HEADER_SIZE {
                if bytes[..2] != [0x12, 0x34] {
                    return Err(Error::Protocol("invalid frame magic"));
                }
                let body_size = read_u24(&bytes[9..12]);
                if body_size > MAX_BODY {
                    return Err(Error::Protocol("frame exceeds size limit"));
                }
                let size = HEADER_SIZE + body_size + usize::from(bytes[8]);
                if bytes.len() >= size {
                    self.consumed += size;
                    if bytes[2..4] == (command as u16).to_be_bytes()
                        && bytes[4..8] == sequence.to_be_bytes()
                    {
                        return Ok(bytes[HEADER_SIZE..HEADER_SIZE + body_size].to_vec());
                    }
                    continue;
                }
            }
            self.buffer.drain(..self.consumed);
            self.consumed = 0;
            self.buffer.extend(self.transport.receive(remaining)?);
        }
    }
}

fn read_u24(bytes: &[u8]) -> usize {
    usize::from(bytes[0]) << 16 | usize::from(bytes[1]) << 8 | usize::from(bytes[2])
}

fn trim_nuls(mut bytes: &[u8]) -> &[u8] {
    while let Some(prefix) = bytes.strip_suffix(&[0]) {
        bytes = prefix;
    }
    bytes
}

fn validate_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(Error::InvalidName);
    }
    Ok(())
}

fn parse_entry(bytes: &[u8], name_len: usize) -> Result<Recording, Error> {
    let name = std::str::from_utf8(trim_nuls(&bytes[4..4 + name_len]))
        .map_err(|_| Error::Protocol("invalid catalog filename encoding"))?;
    validate_name(name)?;
    let fields = &bytes[4 + name_len..];
    let size = u32::from_be_bytes([fields[0], fields[1], fields[2], fields[3]]);
    let mut signature = [0; 16];
    signature.copy_from_slice(&fields[10..26]);
    Ok(Recording {
        name: name.to_owned(),
        size,
        version: bytes[0],
        signature,
    })
}

fn parse_status(bytes: &[u8]) -> Result<RecordingStatus, Error> {
    if bytes.is_empty() {
        return Ok(RecordingStatus::Idle);
    }
    if bytes.len() < 5 {
        return Err(Error::Protocol("truncated recording status"));
    }
    let name_end = 2 + usize::from(bytes[1]);
    if bytes.len() < name_end + 3 || bytes.len() != name_end + 3 + usize::from(bytes[name_end + 2])
    {
        return Err(Error::Protocol("invalid recording status length"));
    }
    let name = std::str::from_utf8(trim_nuls(&bytes[2..name_end]))
        .map_err(|_| Error::Protocol("invalid active filename encoding"))?;
    validate_name(name)?;
    Ok(RecordingStatus::Active {
        name: name.to_owned(),
        kind: bytes[0],
        seconds: u16::from_be_bytes([bytes[name_end], bytes[name_end + 1]]),
    })
}

#[cfg(test)]
mod tests;
