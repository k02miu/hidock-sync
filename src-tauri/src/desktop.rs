use crate::{oauth, scheduler, settings};

use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use anyhow::{Context, Result};
use serde::Serialize;
use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager, State, WindowEvent,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

use scheduler::Wake;
use settings::{SaveSettings, Settings, SettingsView};

#[derive(Clone, Serialize)]
pub(crate) struct Status {
    pub phase: &'static str,
    pub message: String,
    pub connected: bool,
    pub busy: bool,
    pub pending: usize,
}

pub(crate) struct AppState {
    pub(crate) settings: Mutex<Settings>,
    pub(crate) settings_write: Mutex<()>,
    pub(crate) status: Mutex<Status>,
    pub(crate) connected: AtomicBool,
    wake: mpsc::Sender<Wake>,
    pub(crate) auth: AsyncMutex<()>,
    pub(crate) usb_session: Arc<AsyncMutex<()>>,
    pub(crate) data: PathBuf,
}

impl AppState {
    pub(crate) fn notify_worker(&self, wake: Wake) {
        // Repeated input is coalesced when the queue is full, so the worker
        // still observes a wake after its current session.
        let _ = self.wake.try_send(wake);
    }
}

struct TrayStatus(MenuItem<tauri::Wry>);

pub(crate) fn publish(
    app: &AppHandle,
    phase: &'static str,
    message: impl Into<String>,
    busy: bool,
    pending: Option<usize>,
) {
    let state = app.state::<AppState>();
    let update = {
        let mut status = state.status.lock().expect("status lock");
        status.phase = phase;
        status.message = message.into();
        status.busy = busy;
        status.connected = state.connected.load(Ordering::Acquire);
        if let Some(pending) = pending {
            status.pending = pending;
        }
        status.clone()
    };
    emit_status(app, &update);
}

pub(crate) fn emit_status(app: &AppHandle, status: &Status) {
    let text = status.message.chars().take(74).collect::<String>();
    if let Some(tray) = app.try_state::<TrayStatus>() {
        let _ = tray.0.set_text(text);
    }
    let _ = app.emit("sync-status", status);
    if std::env::var_os("HIDOCK_DEBUG_STATUS").is_some() {
        eprintln!(
            "HiDock Sync: {} connected={} busy={} pending={}",
            status.phase, status.connected, status.busy, status.pending
        );
    }
}

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> Status {
    state.status.lock().expect("status lock").clone()
}

#[tauri::command]
async fn get_device_status(
    state: State<'_, AppState>,
) -> Result<hidock_core::DeviceSnapshot, String> {
    // Hand off an owned guard to the blocking USB request. An ongoing import
    // always keeps its exclusive session until all USB transfers finish.
    let guard = state
        .usb_session
        .clone()
        .try_lock_owned()
        .map_err(|_| "P1 の取り込みが終わってから本体状態を更新してください。".to_owned())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        let transport = hidock_core::usb::UsbTransport::open(None)?;
        hidock_core::Device::new(transport).snapshot()
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_device_setting(
    state: State<'_, AppState>,
    change: hidock_core::DeviceChange,
) -> Result<(), String> {
    let guard = state
        .usb_session
        .clone()
        .try_lock_owned()
        .map_err(|_| "P1 の取り込みが終わってから本体設定を変更してください。".to_owned())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        let transport = hidock_core::usb::UsbTransport::open(None)?;
        hidock_core::Device::new(transport).set_setting(change)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[tauri::command]
fn get_settings(app: AppHandle, state: State<'_, AppState>) -> Result<SettingsView, String> {
    settings_view(&app, &state).map_err(message)
}

pub(crate) fn coordinator_token() -> Result<Option<String>> {
    match oauth::coordinator_token()? {
        Some(token) => Ok(Some(token)),
        None => Ok(std::env::var("HIDOCK_COORDINATOR_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())),
    }
}

fn settings_view(app: &AppHandle, state: &AppState) -> Result<SettingsView> {
    Ok(SettingsView {
        values: state.settings.lock().expect("settings lock").clone(),
        autostart: app.autolaunch().is_enabled()?,
        platform: "macos",
        has_coordinator_token: coordinator_token()?.is_some(),
        drive_connected: oauth::drive_auth()?.is_some(),
        oauth_configured: oauth::configured(),
    })
}

#[tauri::command]
fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: SaveSettings,
) -> Result<SettingsView, String> {
    save(&app, &state, settings).map_err(message)
}

fn save(app: &AppHandle, state: &AppState, mut input: SaveSettings) -> Result<SettingsView> {
    let _save = state.settings_write.lock().expect("settings writer lock");
    input.validate_delete_activation(&state.settings.lock().expect("settings lock"))?;
    input.values.coordinator_url = input.values.coordinator_url.trim().into();
    let token = input
        .coordinator_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    input.values.validate(token)?;
    let autostart = app.autolaunch();
    let previous = autostart.is_enabled()?;
    if previous != input.autostart {
        if input.autostart {
            autostart.enable()?;
        } else {
            autostart.disable()?;
        }
    }
    let persistence: Result<()> = (|| {
        if let Some(token) = token {
            oauth::set_coordinator_token(token)?;
        }
        input
            .values
            .save(&state.data.join("settings.json"), &state.data)?;
        *state.settings.lock().expect("settings lock") = input.values;
        Ok(())
    })();
    if persistence.is_err() && previous != input.autostart {
        let _ = if previous {
            autostart.enable()
        } else {
            autostart.disable()
        };
    }
    persistence?;
    state.notify_worker(Wake::Settings);
    settings_view(app, state)
}

#[tauri::command]
async fn connect_google(state: State<'_, AppState>) -> Result<(), String> {
    let _guard = state.auth.lock().await;
    oauth::connect().await.map_err(message)?;
    state.notify_worker(Wake::Settings);
    Ok(())
}

#[tauri::command]
async fn disconnect_google(state: State<'_, AppState>) -> Result<(), String> {
    let _guard = state.auth.lock().await;
    oauth::disconnect().await.map_err(message)?;
    state.notify_worker(Wake::Settings);
    Ok(())
}

#[tauri::command]
fn sync_now(state: State<'_, AppState>) {
    state.notify_worker(Wake::Manual);
}

fn message(error: anyhow::Error) -> String {
    format!("{error:#}")
}

fn show_settings(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn setup(app: &mut tauri::App) -> Result<()> {
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    let handle = app.handle().clone();
    let data = match std::env::var_os("HIDOCK_STATE_DIR") {
        Some(path) => PathBuf::from(path),
        None => handle
            .path()
            .app_data_dir()
            .context("アプリの作業領域を取得できません。")?,
    };
    fs::create_dir_all(&data)?;
    oauth::configure_path(data.join("google-client.json"));
    let settings = Settings::load(&data.join("settings.json"))?;
    let (tx, rx) = mpsc::channel(8);
    app.manage(AppState {
        settings: Mutex::new(settings),
        settings_write: Mutex::new(()),
        status: Mutex::new(Status {
            phase: "waiting",
            message: "待機中".into(),
            connected: false,
            busy: false,
            pending: 0,
        }),
        connected: AtomicBool::new(false),
        wake: tx,
        auth: AsyncMutex::new(()),
        usb_session: Arc::new(AsyncMutex::new(())),
        data,
    });

    let status_line = MenuItem::with_id(app, "sync-status-line", "待機中", false, None::<&str>)?;
    let now = MenuItem::with_id(app, "sync", "今すぐ同期", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "設定…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "HiDock Sync を終了", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&status_line, &separator, &now, &settings, &quit])?;
    app.manage(TrayStatus(status_line));
    TrayIconBuilder::with_id("hidock-sync")
        .menu(&menu)
        .icon_templated(Image::from_bytes(include_bytes!("../icons/tray.png"))?)
        .tooltip("HiDock Sync")
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "sync" => app.state::<AppState>().notify_worker(Wake::Manual),
            "settings" => show_settings(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;

    tauri::async_runtime::spawn(scheduler::work(handle.clone(), rx));
    tauri::async_runtime::spawn(scheduler::watch_usb(handle));
    Ok(())
}

pub fn run() {
    tauri::Builder::default()
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .macos_launcher(MacosLauncher::LaunchAgent)
                .build(),
        )
        .plugin(tauri_plugin_notification::init())
        .setup(|app| setup(app).map_err(Into::into))
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            get_device_status,
            set_device_setting,
            get_settings,
            save_settings,
            connect_google,
            disconnect_google,
            sync_now,
        ])
        .build(tauri::generate_context!())
        .expect("HiDock Sync could not start")
        .run(|app, event| {
            if let tauri::RunEvent::Reopen { .. } = event {
                show_settings(app);
            }
        });
}
