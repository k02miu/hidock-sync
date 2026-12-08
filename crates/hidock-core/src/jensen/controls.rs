use serde::{Deserialize, Serialize};

use super::{telemetry, Command, Device, Error, RecordingStatus, Transport, COMMAND_TIMEOUT};

/// One explicit P1 setting change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "setting", content = "value", rename_all = "snake_case")]
pub enum DeviceChange {
    Quality(RecordingQuality),
    AutoRecord(bool),
    Notification(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingQuality {
    Normal,
    High,
}

impl RecordingQuality {
    pub(super) fn from_code(code: u32) -> Option<Self> {
        match code {
            0 | 2 => Some(Self::Normal),
            1 => Some(Self::High),
            _ => None,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::High => "high",
        }
    }

    fn write_code(self) -> u32 {
        match self {
            Self::Normal => 0,
            Self::High => 1,
        }
    }
}

impl<T: Transport> Device<T> {
    /// Apply one explicitly requested setting on an idle P1 running firmware
    /// 1.4.7, and confirm it by reading the setting back.
    pub fn set_setting(&mut self, change: DeviceChange) -> Result<(), Error> {
        if self.info()?.firmware != [1, 4, 7] {
            return Err(Error::UnsupportedSettingsFirmware);
        }
        let current = self.read_setting(change)?;
        if self.recording_status()? != RecordingStatus::Idle {
            return Err(Error::SettingWhileRecording);
        }
        if current == change {
            return Ok(());
        }

        // Wire layouts documented by hidock-python (MIT), at the audited revision.
        // https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/device.py#L124
        // A missing reply can follow a successful write, so send exactly once.
        let (command, words): (Command, &[u32]) = match change {
            DeviceChange::Quality(quality) => (Command::SetQuality, &[quality.write_code()]),
            DeviceChange::AutoRecord(enabled) => (Command::SetSettings, &[switch_code(enabled)]),
            DeviceChange::Notification(enabled) => {
                // Leave the auto-record and auto-play fields unchanged.
                (Command::SetSettings, &[0, 0, switch_code(enabled)])
            }
        };
        let payload: Vec<_> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
        let body = self
            .setting_exchange(command, &payload)
            .map_err(unconfirmed)?;
        match body.as_slice() {
            [0] => {}
            [code] => return Err(Error::SettingRejected(*code)),
            _ => {
                return Err(unconfirmed(Error::Protocol(
                    "invalid setting acknowledgement",
                )))
            }
        }
        if self.read_setting(change).map_err(unconfirmed)? != change {
            return Err(Error::SettingReadbackMismatch);
        }
        Ok(())
    }

    fn read_setting(&mut self, field: DeviceChange) -> Result<DeviceChange, Error> {
        let command = match field {
            DeviceChange::Quality(_) => Command::Quality,
            DeviceChange::AutoRecord(_) | DeviceChange::Notification(_) => Command::Settings,
        };
        let body = self.setting_exchange(command, &[])?;
        let value = match field {
            DeviceChange::Quality(_) => body
                .as_slice()
                .try_into()
                .ok()
                .map(u32::from_be_bytes)
                .and_then(RecordingQuality::from_code)
                .map(DeviceChange::Quality),
            DeviceChange::AutoRecord(_) => {
                telemetry::settings(&body).0.map(DeviceChange::AutoRecord)
            }
            DeviceChange::Notification(_) => {
                telemetry::settings(&body).1.map(DeviceChange::Notification)
            }
        };
        value.ok_or(Error::SettingUnavailable)
    }

    fn setting_exchange(&mut self, command: Command, payload: &[u8]) -> Result<Vec<u8>, Error> {
        let sequence = self.request(command, payload)?;
        let body = self.receive(command, sequence, COMMAND_TIMEOUT)?;
        self.pending = false;
        Ok(body)
    }
}

fn switch_code(enabled: bool) -> u32 {
    if enabled {
        1
    } else {
        2
    }
}

fn unconfirmed(error: Error) -> Error {
    Error::UnconfirmedSettingChange(Box::new(error))
}
