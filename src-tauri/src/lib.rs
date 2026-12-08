#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
mod android_native;
#[cfg(target_os = "macos")]
mod desktop;
#[cfg(target_os = "macos")]
mod oauth;
#[cfg(target_os = "macos")]
mod scheduler;
mod settings;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "android")]
    android::run();
    #[cfg(target_os = "macos")]
    desktop::run();
}
