use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use tauri_plugin_hidock_usb::HidockUsb;

use crate::{
    android_native,
    settings::{SaveSettings, Settings, SettingsView},
};

struct StateData {
    path: PathBuf,
    settings_write: tokio::sync::Mutex<()>,
}

async fn mobile<T: DeserializeOwned>(
    app: &AppHandle,
    command: &str,
    payload: impl Serialize,
) -> Result<T, String> {
    app.state::<HidockUsb<tauri::Wry>>()
        .0
        .run_mobile_plugin_async(command, payload)
        .await
        .map_err(|error| error.to_string())
}

fn root(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app.state::<StateData>().path.clone())
}

#[tauri::command]
async fn get_status(app: AppHandle) -> Result<serde_json::Value, String> {
    let mut status =
        serde_json::to_value(android_native::status()).map_err(|error| error.to_string())?;
    if !status["busy"].as_bool().unwrap_or(false) {
        if let Ok(presence) = mobile::<serde_json::Value>(&app, "getPresence", ()).await {
            if let Some(connected) = presence["connected"].as_bool() {
                status["connected"] = connected.into();
            }
        }
    }
    Ok(status)
}

#[derive(Deserialize)]
struct DriveStatus {
    drive_connected: bool,
    has_coordinator_token: bool,
}

#[tauri::command]
async fn get_settings(app: AppHandle) -> Result<SettingsView, String> {
    let values =
        Settings::load(&root(&app)?.join("settings.json")).map_err(|error| format!("{error:#}"))?;
    let drive: DriveStatus = mobile(&app, "getDriveStatus", ()).await?;
    Ok(SettingsView {
        values,
        autostart: false,
        platform: "android",
        has_coordinator_token: drive.has_coordinator_token,
        drive_connected: drive.drive_connected,
        oauth_configured: true,
    })
}

#[tauri::command]
async fn save_settings(app: AppHandle, mut settings: SaveSettings) -> Result<SettingsView, String> {
    let app_state = app.state::<StateData>();
    let _guard = app_state.settings_write.lock().await;
    let path = root(&app)?;
    let previous =
        Settings::load(&path.join("settings.json")).map_err(|error| format!("{error:#}"))?;
    settings
        .validate_delete_activation(&previous)
        .map_err(|error| format!("{error:#}"))?;
    settings.values.coordinator_url = settings.values.coordinator_url.trim().into();
    let token = settings
        .coordinator_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty());
    settings
        .values
        .validate(token)
        .map_err(|error| format!("{error:#}"))?;
    if let Some(token) = token {
        let _: serde_json::Value = mobile(
            &app,
            "setCoordinatorToken",
            serde_json::json!({"token": token}),
        )
        .await?;
    }
    settings
        .values
        .save(&path.join("settings.json"), &path)
        .map_err(|error| format!("{error:#}"))?;
    let _: serde_json::Value =
        mobile(&app, "startUsb", serde_json::json!({"manual": false})).await?;
    get_settings(app.clone()).await
}

#[tauri::command]
async fn connect_google(app: AppHandle) -> Result<(), String> {
    let _: serde_json::Value = mobile(&app, "connectGoogle", ()).await?;
    Ok(())
}

#[tauri::command]
async fn disconnect_google(app: AppHandle) -> Result<(), String> {
    let _: serde_json::Value = mobile(&app, "disconnectGoogle", ()).await?;
    Ok(())
}

#[tauri::command]
async fn get_device_status(app: AppHandle) -> Result<serde_json::Value, String> {
    probe_usb(app).await
}

#[tauri::command]
async fn probe_usb(app: AppHandle) -> Result<serde_json::Value, String> {
    mobile(&app, "probeUsb", ()).await
}

#[tauri::command]
async fn set_device_setting(
    app: AppHandle,
    change: hidock_core::DeviceChange,
) -> Result<(), String> {
    let _: serde_json::Value = mobile(&app, "setDeviceSetting", change).await?;
    Ok(())
}

#[tauri::command]
async fn sync_now(app: AppHandle) -> Result<(), String> {
    let _: serde_json::Value =
        mobile(&app, "startUsb", serde_json::json!({"manual": true})).await?;
    Ok(())
}

fn setup(app: &mut tauri::App) -> Result<()> {
    let handle = app.handle().clone();
    let path = handle
        .path()
        .app_data_dir()
        .context("Android の作業領域を取得できません。")?;
    std::fs::create_dir_all(&path)?;
    app.manage(StateData {
        path: path.clone(),
        settings_write: tokio::sync::Mutex::new(()),
    });
    android_native::configure(handle.clone());
    tauri::async_runtime::spawn(async move {
        if let Err(error) =
            mobile::<serde_json::Value>(&handle, "configure", serde_json::json!({"data_dir":path}))
                .await
        {
            eprintln!("HiDock Sync Android initialization: {error}");
        }
    });
    Ok(())
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_hidock_usb::init())
        .setup(|app| setup(app).map_err(Into::into))
        .invoke_handler(tauri::generate_handler![
            get_status,
            get_device_status,
            set_device_setting,
            get_settings,
            save_settings,
            connect_google,
            disconnect_google,
            sync_now,
            probe_usb
        ])
        .run(tauri::generate_context!())
        .expect("HiDock Sync could not start");
}
