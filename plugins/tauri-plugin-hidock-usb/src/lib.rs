#![cfg(target_os = "android")]

use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, Runtime,
};

pub struct HidockUsb<R: Runtime>(pub PluginHandle<R>);

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("hidock-usb")
        .setup(|app, api| {
            let plugin = api.register_android_plugin("dev.hidock.sync.usb", "HidockUsbPlugin")?;
            app.manage(HidockUsb(plugin));
            Ok(())
        })
        .build()
}
