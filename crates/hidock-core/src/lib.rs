//! HiDock P1 client. The wire format is documented in docs/protocol.md.
mod jensen;

#[cfg(any(target_os = "macos", target_os = "android"))]
pub mod usb;

pub use jensen::{
    Device, DeviceChange, DeviceInfo, DeviceSnapshot, Error, Recording, RecordingQuality,
    RecordingStatus, Transport,
};
