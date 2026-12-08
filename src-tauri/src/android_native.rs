//! JNI bridge for the Android foreground USB service and upload worker.
use std::{
    os::fd::BorrowedFd,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        LazyLock, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError,
    },
};

use anyhow::{ensure, Context, Result};
use hidock_core::{usb::UsbTransport, Device};
use hidock_import::{
    capture_device, delete_synced_recordings, prune_local_copies, recover_captures, ImportReport,
};
use jni::{
    objects::{JClass, JString},
    sys::{jboolean, jint, jstring},
    JNIEnv,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sync_engine::{Coordinator, DriveAuth, DriveClient, Engine, Layout, Queue};
use tauri::{AppHandle, Emitter};

static APP: OnceLock<AppHandle> = OnceLock::new();
static STATUS: LazyLock<Mutex<Status>> = LazyLock::new(|| Mutex::new(Status::default()));
static WORKER: Mutex<()> = Mutex::new(());
static UPLOAD_ALLOWED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Serialize)]
pub struct Status {
    phase: String,
    message: String,
    connected: bool,
    busy: bool,
    pending: usize,
    next_retry_at: Option<i64>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            phase: "waiting".into(),
            message: "待機中".into(),
            connected: false,
            busy: false,
            pending: 0,
            next_retry_at: None,
        }
    }
}

#[derive(Deserialize)]
struct StatusPatch {
    phase: Option<String>,
    message: Option<String>,
    connected: Option<bool>,
    busy: Option<bool>,
    pending: Option<usize>,
}

#[derive(Deserialize)]
struct Config {
    #[serde(flatten)]
    settings: crate::settings::Settings,
    #[serde(default)]
    manual: bool,
    #[serde(default)]
    cleanup_only: bool,
}

pub fn configure(app: AppHandle) {
    let _ = APP.set(app);
}

pub fn status() -> Status {
    STATUS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn update(change: impl FnOnce(&mut Status)) -> Status {
    let snapshot = {
        let mut current = STATUS.lock().unwrap_or_else(PoisonError::into_inner);
        change(&mut current);
        current.clone()
    };
    if let Some(app) = APP.get() {
        let _ = app.emit("sync-status", &snapshot);
    }
    snapshot
}

fn set_stage(phase: &str, message: impl Into<String>, busy: bool) -> Status {
    update(|status| {
        status.phase = phase.into();
        status.message = message.into();
        status.busy = busy;
    })
}

fn try_worker() -> Option<MutexGuard<'static, ()>> {
    match WORKER.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

// The caller owns UsbDeviceConnection until this synchronous JNI method
// returns. nusb receives a duplicate and can close it independently.
fn open_device(fd: jint) -> Result<Device<UsbTransport>> {
    ensure!(fd >= 0, "P1 の USB ハンドルを取得できません。");
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let owned = borrowed
        .try_clone_to_owned()
        .context("P1 の USB ハンドルを保持できません。")?;
    Ok(Device::new(UsbTransport::from_fd(owned)?))
}

struct RunInput<'a> {
    fd: jint,
    data_dir: &'a Path,
    config: Config,
    access_token: String,
    coordinator_token: String,
    allow_upload: bool,
}

fn run(input: RunInput<'_>) -> Result<Status> {
    ensure!(input.fd >= -1, "P1 の USB ハンドルが不正です。");
    ensure!(input.data_dir.is_absolute(), "アプリの保存先を開けません。");
    let connected = input.fd >= 0;
    let Some(_guard) = try_worker() else {
        return Ok(status());
    };
    if input.config.cleanup_only {
        return cleanup_device(input);
    }
    update(|status| {
        status.busy = true;
        status.next_retry_at = None;
        if connected {
            status.connected = true;
        }
    });

    let mut queue = Queue::open(&input.data_dir.join("queue"))?;
    let captures = input.data_dir.join("captures");
    let mut import = ImportReport::default();
    if connected {
        set_stage("connecting", "P1 に接続中", true);
    }
    recover_captures(&mut queue, &captures, "Android", &mut import);
    let capture_error = if connected {
        open_device(input.fd)
            .and_then(|mut device| {
                capture_device(
                    &mut device,
                    &mut queue,
                    &captures,
                    "Android",
                    &mut import,
                    |processed, total| {
                        set_stage(
                            "downloading",
                            format!("ダウンロード中 {processed}/{total}"),
                            true,
                        );
                    },
                )
            })
            .err()
            .map(|error| format!("{error:#}"))
    } else {
        None
    };
    let capture_error = capture_error.or_else(|| {
        (!import.errors.is_empty()).then(|| {
            format!(
                "ローカルに保存できない録音が {} 件あります。",
                import.errors.len()
            )
        })
    });

    if let Err(error) = prune_local_copies(&queue, &captures, input.config.settings.retention_days)
    {
        import.errors.push(format!("ローカル保持処理: {error:#}"));
    }
    let pending = queue.pending_count()?;
    update(|status| status.pending = pending);
    let finish = |message| match capture_error.as_deref() {
        Some(error) => set_stage("error", error, false),
        None => set_stage("waiting", message, false),
    };
    if pending == 0 {
        return Ok(finish(if connected {
            "取り込み済みです"
        } else {
            "待機中"
        }));
    }
    if !input.allow_upload || !UPLOAD_ALLOWED.load(Ordering::Acquire) {
        return Ok(finish(
            "ローカル保存済み · 許可されたネットワークを待っています",
        ));
    }
    if input.access_token.is_empty() {
        return Ok(finish("ローカル保存済み · Google Drive を接続してください"));
    }
    if input.config.settings.coordinator_url.is_empty() || input.coordinator_token.is_empty() {
        return Ok(finish(
            "ローカル保存済み · 共有 ID サーバーを設定してください",
        ));
    }

    set_stage(
        "uploading",
        format!("Google Drive と同期中 · {pending} 件"),
        true,
    );
    let layout =
        sync_engine::Layout::new(&input.config.settings.root, &input.config.settings.layout)?;
    let coordinator = Coordinator::new(
        &input.config.settings.coordinator_url,
        &input.coordinator_token,
    )?;
    let drive = DriveClient::new(DriveAuth::AccessToken(input.access_token))?
        .with_request_gate(|| UPLOAD_ALLOWED.load(Ordering::Acquire));
    let engine = Engine::new(drive, coordinator, layout);
    let report = tauri::async_runtime::block_on(engine.drain(&mut queue, input.config.manual))?;
    update(|status| {
        status.pending = report.pending;
        status.next_retry_at = report.next_retry_at;
    });
    Ok(if let Some(error) = capture_error {
        set_stage("error", error, false)
    } else if let Some(issue) = report.issues.first() {
        set_stage("retrying", format!("再試行待ち · {}", issue.message), false)
    } else if report.pending > 0 {
        set_stage(
            "retrying",
            format!("再試行待ち · {} 件", report.pending),
            false,
        )
    } else if report.audio_completed > 0 || report.metadata_completed > 0 {
        set_stage(
            "complete",
            format!("{pending} 件の録音を Google Drive に保存しました"),
            false,
        )
    } else {
        set_stage("waiting", "同期済みです", false)
    })
}

fn cleanup_device(input: RunInput<'_>) -> Result<Status> {
    let previous = status();
    if input.fd < 0
        || !input.allow_upload
        || !input.config.settings.delete_after_upload
        || input.access_token.is_empty()
        || input.coordinator_token.is_empty()
    {
        return Ok(previous);
    }
    let root = input.data_dir;
    let expected_server = &input.config.settings.coordinator_url;
    let enabled = || {
        UPLOAD_ALLOWED.load(Ordering::Acquire)
            && crate::settings::Settings::load(&root.join("settings.json")).is_ok_and(|current| {
                current.delete_after_upload && current.coordinator_url == *expected_server
            })
    };
    if !enabled() {
        return Ok(previous);
    }
    let mut queue = Queue::open(&root.join("queue"))?;
    if queue.pending_count()? != 0 {
        return Ok(previous);
    }
    let layout = Layout::new(&input.config.settings.root, &input.config.settings.layout)?;
    let coordinator = Coordinator::new(expected_server, &input.coordinator_token)?;
    let drive = DriveClient::new(DriveAuth::AccessToken(input.access_token))?
        .with_request_gate(|| UPLOAD_ALLOWED.load(Ordering::Acquire));
    let engine = Engine::new(drive, coordinator, layout);
    set_stage("deleting", "P1 本体の削除対象を確認中", true);
    let mut device = open_device(input.fd)?;
    let removed = tauri::async_runtime::block_on(delete_synced_recordings(
        &mut device,
        &mut queue,
        &root.join("captures"),
        &engine,
        enabled,
    ))?;
    if removed == 0 {
        return Ok(update(|current| *current = previous));
    }
    Ok(set_stage(
        "complete",
        format!("Drive の照合後、P1 本体から {removed} 件の録音を削除しました"),
        false,
    ))
}

fn probe(fd: jint) -> Result<Value> {
    let _guard = try_worker().context("別の同期処理を実行中です。")?;
    let snapshot = open_device(fd)?.snapshot()?;
    Ok(serde_json::to_value(snapshot)?)
}

fn java_string(env: &mut JNIEnv<'_>, value: &JString<'_>) -> Result<String> {
    Ok(env.get_string(value)?.into())
}

fn json_to_java(env: &mut JNIEnv<'_>, value: &impl Serialize) -> jstring {
    serde_json::to_string(value)
        .ok()
        .and_then(|json| env.new_string(json).ok())
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

#[no_mangle]
pub extern "system" fn Java_dev_hidock_sync_usb_NativeBridge_run(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    fd: jint,
    data_dir: JString<'_>,
    config: JString<'_>,
    access_token: JString<'_>,
    coordinator_token: JString<'_>,
    allow_upload: jboolean,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let data_dir = java_string(&mut env, &data_dir)?;
        let config = serde_json::from_str(&java_string(&mut env, &config)?)
            .context("同期設定を読み取れません。")?;
        run(RunInput {
            fd,
            data_dir: Path::new(&data_dir),
            config,
            access_token: java_string(&mut env, &access_token)?,
            coordinator_token: java_string(&mut env, &coordinator_token)?,
            allow_upload: allow_upload != 0,
        })
    }));
    let result = match result {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => set_stage("error", format!("{error:#}"), false),
        Err(_) => set_stage("error", "同期処理が中断されました。", false),
    };
    json_to_java(&mut env, &result)
}

#[no_mangle]
pub extern "system" fn Java_dev_hidock_sync_usb_NativeBridge_probe(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    fd: jint,
) -> jstring {
    let result = match catch_unwind(|| probe(fd)) {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => json!({"error": format!("{error:#}")}),
        Err(_) => json!({"error": "P1 の診断が中断されました。"}),
    };
    json_to_java(&mut env, &result)
}

#[no_mangle]
pub extern "system" fn Java_dev_hidock_sync_usb_NativeBridge_setSetting(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    fd: jint,
    change_json: JString<'_>,
) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        let change: hidock_core::DeviceChange =
            serde_json::from_str(&java_string(&mut env, &change_json)?)
                .context("変更する P1 設定が不正です。")?;
        let _guard = try_worker().context("別の同期処理を実行中です。")?;
        open_device(fd)?.set_setting(change)?;
        Ok(())
    }));
    let response = match result {
        Ok(Ok(())) => json!({"ok": true}),
        Ok(Err(error)) => json!({"error": format!("{error:#}")}),
        Err(_) => json!({"error": "P1 の設定変更が中断されました。状態を読み取り直してください。"}),
    };
    json_to_java(&mut env, &response)
}

#[no_mangle]
pub extern "system" fn Java_dev_hidock_sync_usb_NativeBridge_updateStatus(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    patch: JString<'_>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Ok(payload) = java_string(&mut env, &patch) else {
            return;
        };
        let Ok(patch) = serde_json::from_str::<StatusPatch>(&payload) else {
            return;
        };
        update(|status| {
            if let Some(phase) = patch.phase {
                status.phase = phase;
            }
            if let Some(message) = patch.message {
                status.message = message;
            }
            if let Some(connected) = patch.connected {
                status.connected = connected;
            }
            if let Some(busy) = patch.busy {
                status.busy = busy;
            }
            if let Some(pending) = patch.pending {
                status.pending = pending;
            }
        });
    }));
}

/// Kotlin initializes the gate before each pass and updates it on network
/// changes, independently of the blocking JNI worker. An existing request may
/// finish, but the Drive client will not start another request when denied.
#[no_mangle]
pub extern "system" fn Java_dev_hidock_sync_usb_NativeBridge_setUploadAllowed(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    allowed: jboolean,
) {
    UPLOAD_ALLOWED.store(allowed != 0, Ordering::Release);
}
