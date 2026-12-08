//! Native bulk transport for a P1.
use std::{thread, time::Duration};

use nusb::{
    descriptors::{ConfigurationDescriptor, TransferType},
    transfer::{Buffer, Bulk, In, Out, TransferError},
    Endpoint, ErrorKind, MaybeFuture,
};

use crate::{Error, Transport};

const VENDOR: u16 = 0x10d6;
const PRODUCT: u16 = 0xb00e;
const INTERFACE: u8 = 0;
const BULK_IN: u8 = 0x82;
const BULK_OUT: u8 = 0x01;
const READ_WINDOW: usize = 8192;
const CLAIM_SETTLE: Duration = Duration::from_millis(300);

pub struct UsbTransport {
    input: Endpoint<Bulk, In>,
    output: Endpoint<Bulk, Out>,
    read_size: usize,
}

impl UsbTransport {
    /// Select the only P1, or match an explicit USB descriptor serial.
    #[cfg(target_os = "macos")]
    pub fn open(serial: Option<&str>) -> Result<Self, Error> {
        let mut matches = nusb::list_devices()
            .wait()
            .map_err(connection_error)?
            .filter(|device| {
                device.vendor_id() == VENDOR
                    && device.product_id() == PRODUCT
                    && serial.is_none_or(|value| device.serial_number() == Some(value))
            });
        let info = matches.next().ok_or_else(|| {
            Error::Usb(
                "P1 (10d6:b00e) が見つかりません。USB データケーブルと接続を確認してください。"
                    .into(),
            )
        })?;
        if matches.next().is_some() {
            return Err(Error::Usb(
                "複数の P1 が見つかりました。--usb-serial で指定してください。".into(),
            ));
        }

        let device = info.open().wait().map_err(connection_error)?;
        Self::claim(device)
    }

    /// Claim the recorder using a descriptor previously opened by Android's UsbManager.
    /// nusb owns this descriptor for the lifetime of the device and its endpoints.
    #[cfg(target_os = "android")]
    pub fn from_fd(fd: std::os::fd::OwnedFd) -> Result<Self, Error> {
        let device = nusb::Device::from_fd(fd).wait().map_err(connection_error)?;
        let descriptor = device.device_descriptor();
        if descriptor.vendor_id() != VENDOR || descriptor.product_id() != PRODUCT {
            return Err(Error::Usb(
                "USB デバイスは HiDock P1 (10d6:b00e) ではありません。".into(),
            ));
        }
        Self::claim(device)
    }

    fn claim(device: nusb::Device) -> Result<Self, Error> {
        match device.active_configuration() {
            Ok(active) if has_recording_interface(&active) => {}
            Ok(_) => {
                return Err(Error::Usb(
                    "構成済みの P1 に録音用 USB インターフェースが見つかりません。".into(),
                ))
            }
            Err(_) => {
                let configuration = device
                    .configurations()
                    .find(has_recording_interface)
                    .ok_or_else(|| Error::Usb("録音用 USB 構成が見つかりません。".into()))?
                    .configuration_value();
                return Err(Error::Usb(format!(
                    "P1 の USB 構成 {configuration} が有効になっていません。P1 を再接続してください。"
                )));
            }
        }
        let interface = device
            .claim_interface(INTERFACE)
            .wait()
            .map_err(connection_error)?;
        let input = interface
            .endpoint::<Bulk, In>(BULK_IN)
            .map_err(connection_error)?;
        let output = interface
            .endpoint::<Bulk, Out>(BULK_OUT)
            .map_err(connection_error)?;
        let max_packet = input.max_packet_size();
        if max_packet == 0 || max_packet > READ_WINDOW {
            return Err(Error::Usb("USB 最大パケットサイズが不正です。".into()));
        }
        thread::sleep(CLAIM_SETTLE);
        Ok(Self {
            input,
            output,
            read_size: READ_WINDOW - READ_WINDOW % max_packet,
        })
    }
}

fn has_recording_interface(configuration: &ConfigurationDescriptor<'_>) -> bool {
    configuration.interface_alt_settings().any(|interface| {
        if interface.interface_number() != INTERFACE
            || interface.alternate_setting() != 0
            || interface.class() != 0xff
        {
            return false;
        }
        [BULK_IN, BULK_OUT].into_iter().all(|address| {
            interface.endpoints().any(|endpoint| {
                endpoint.address() == address && endpoint.transfer_type() == TransferType::Bulk
            })
        })
    })
}

impl Transport for UsbTransport {
    fn send(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), Error> {
        let mut buffer = Buffer::new(bytes.len());
        buffer.extend_from_slice(bytes);
        let completion = self.output.transfer_blocking(buffer, timeout);
        completion
            .status
            .map_err(|error| transfer_error(error, "OUT"))?;
        if completion.actual_len != bytes.len() {
            return Err(Error::Usb(
                "USB コマンドを最後まで送信できませんでした。".into(),
            ));
        }
        Ok(())
    }

    fn receive(&mut self, timeout: Duration) -> Result<Vec<u8>, Error> {
        self.input
            .transfer_blocking(Buffer::new(self.read_size), timeout)
            .into_result()
            .map(Buffer::into_vec)
            .map_err(|error| transfer_error(error, "IN"))
    }
}

fn connection_error(error: nusb::Error) -> Error {
    let context = match error.kind() {
        ErrorKind::Busy => "USB インターフェースは使用中です。HiNotes アプリや接続中のブラウザータブで P1 を切断し、再試行してください。",
        #[cfg(target_os = "macos")]
        ErrorKind::PermissionDenied => "macOS が USB へのアクセスを拒否しました。アクセサリの接続許可を確認してください。",
        #[cfg(target_os = "android")]
        ErrorKind::PermissionDenied => "Android が USB へのアクセスを拒否しました。P1 の接続許可を確認してください。",
        ErrorKind::Disconnected => "P1 が USB から切断されました。",
        _ => "P1 の USB インターフェースを開けませんでした。",
    };
    Error::Usb(format!("{context} ({error})"))
}

fn transfer_error(error: TransferError, direction: &str) -> Error {
    match error {
        TransferError::Cancelled => {
            Error::Usb(format!("P1 の USB {direction} がタイムアウトしました。"))
        }
        _ => Error::Usb(format!("P1 の USB 転送に失敗しました。({error})")),
    }
}
