use std::{
    collections::HashSet,
    sync::atomic::Ordering,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use hidock_import::{
    capture_mac, delete_synced_recordings, prune_local_copies, recover_captures, ImportReport,
};
use nusb::{hotplug::HotplugEvent, DeviceId};
use sync_engine::{Coordinator, DriveClient, Engine, Layout, Queue};
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::NotificationExt;
use tokio::{
    sync::mpsc,
    time::{self, Instant, MissedTickBehavior},
};

use crate::{
    desktop::{emit_status, publish, AppState},
    oauth,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    Boot,
    Attach,
    Manual,
    Settings,
    RetryUsb,
    RetryDrive,
}

#[derive(Default)]
struct Schedule {
    usb: Option<Instant>,
    drive: Option<Instant>,
    usb_attempts: usize,
}

impl Schedule {
    fn capture(&self, wake: Wake, present: bool, auto: bool) -> bool {
        present
            && (wake == Wake::Manual
                || auto
                    && matches!(
                        wake,
                        Wake::Boot | Wake::Attach | Wake::Settings | Wake::RetryUsb
                    ))
    }

    fn after_capture(&mut self, failed: bool, auto: bool, now: Instant) {
        if failed && auto {
            self.usb = [2, 5, 12]
                .get(self.usb_attempts)
                .map(|seconds| now + Duration::from_secs(*seconds));
            self.usb_attempts = self.usb_attempts.saturating_add(1);
        } else {
            self.usb = None;
            self.usb_attempts = 0;
        }
    }
}

pub async fn work(app: AppHandle, mut requests: mpsc::Receiver<Wake>) {
    let state = app.state::<AppState>();
    let mut schedule = Schedule::default();
    let mut maintenance = time::interval(Duration::from_secs(3600));
    maintenance.set_missed_tick_behavior(MissedTickBehavior::Skip);
    maintenance.tick().await;
    loop {
        let wake = tokio::select! {
            wake = requests.recv() => match wake {
                Some(wake) => wake,
                None => return,
            },
            _ = deadline(schedule.usb) => Wake::RetryUsb,
            _ = deadline(schedule.drive) => Wake::RetryDrive,
            _ = maintenance.tick() => {
                let days = state.settings.lock().expect("settings lock").retention_days;
                if days != 0 {
                    let data = state.data.clone();
                    if let Err(error) = tokio::task::spawn_blocking(move || -> Result<()> {
                        let queue = Queue::open(&data.join("queue"))?;
                        prune_local_copies(&queue, &data.join("captures"), days)?;
                        Ok(())
                    }).await.context("ローカル保持処理を実行できません。").and_then(|result| result) {
                        eprintln!("HiDock Sync retention: {error:#}");
                    }
                }
                continue;
            },
        };
        // Collapse attach, settings, and manual requests generated while an
        // import was in progress. Manual always honors an explicit capture.
        let mut wake = wake;
        while let Ok(extra) = requests.try_recv() {
            if extra == Wake::Manual || wake != Wake::Manual && priority(extra) > priority(wake) {
                wake = extra;
            }
        }
        if matches!(wake, Wake::Attach | Wake::Manual | Wake::Settings) {
            schedule.usb = None;
            schedule.usb_attempts = 0;
        }
        if wake == Wake::RetryUsb {
            schedule.usb = None;
        }
        let settings = state.settings.lock().expect("settings lock").clone();
        let present = state.connected.load(Ordering::Acquire);
        let capture = schedule.capture(wake, present, settings.auto_sync);
        if capture && matches!(wake, Wake::Boot | Wake::Attach | Wake::Settings) {
            time::sleep(Duration::from_millis(750)).await;
        }
        let capture = capture && state.connected.load(Ordering::Acquire);
        match pass(&app, &state, wake, capture).await {
            Ok(outcome) => {
                if capture {
                    schedule.after_capture(
                        outcome.usb_failed && state.connected.load(Ordering::Acquire),
                        settings.auto_sync,
                        Instant::now(),
                    );
                }
                schedule.drive = outcome.retry_at.map(retry_deadline);
            }
            Err(error) => {
                schedule.drive = Some(Instant::now() + Duration::from_secs(15));
                publish(&app, "error", format!("{error:#}"), false, None);
                if matches!(wake, Wake::Manual | Wake::Attach | Wake::Boot) {
                    notify(&app, "同期エラー", &error.to_string());
                }
            }
        }
    }
}

fn priority(wake: Wake) -> u8 {
    match wake {
        Wake::Manual => 5,
        Wake::Settings => 4,
        Wake::Attach => 3,
        Wake::Boot => 2,
        Wake::RetryUsb => 1,
        Wake::RetryDrive => 0,
    }
}

struct Outcome {
    usb_failed: bool,
    retry_at: Option<i64>,
}

async fn pass(app: &AppHandle, state: &AppState, wake: Wake, capture: bool) -> Result<Outcome> {
    let data = state.data.clone();
    let settings_snapshot = state.settings.lock().expect("settings lock").clone();
    let retention_days = settings_snapshot.retention_days;
    let should_delete = settings_snapshot.delete_after_upload
        && state.connected.load(Ordering::Acquire)
        && (capture || matches!(wake, Wake::RetryDrive) && settings_snapshot.auto_sync);
    let handle = app.clone();
    if capture {
        publish(app, "connecting", "P1 に接続中", true, None);
    }
    let usb_guard = if capture {
        Some(state.usb_session.clone().lock_owned().await)
    } else {
        None
    };
    let (mut queue, import, device_error) = tokio::task::spawn_blocking(move || {
        let _usb_guard = usb_guard;
        let mut queue = Queue::open(&data.join("queue"))?;
        let captures = data.join("captures");
        let mut report = ImportReport::default();
        if !matches!(wake, Wake::RetryDrive | Wake::RetryUsb) {
            recover_captures(&mut queue, &captures, "macOS", &mut report);
        }
        let error = if capture {
            capture_mac(
                &mut queue,
                &captures,
                None,
                "macOS",
                &mut report,
                |processed, total| {
                    publish(
                        &handle,
                        "downloading",
                        format!("ダウンロード中 {processed}/{total}"),
                        true,
                        None,
                    );
                },
            )
            .err()
        } else {
            None
        };
        if let Err(error) = prune_local_copies(&queue, &captures, retention_days) {
            report.errors.push(format!("ローカル保持処理: {error:#}"));
        }
        Ok::<_, anyhow::Error>((queue, report, error))
    })
    .await??;

    let pending = queue.pending_count()?;
    let usb_failed = device_error.is_some();
    let capture_error = device_error.as_ref().map(ToString::to_string).or_else(|| {
        (!import.errors.is_empty()).then(|| {
            format!(
                "ローカルに保存できない録音が {} 件あります。",
                import.errors.len()
            )
        })
    });

    let mut outcome = Outcome {
        usb_failed,
        retry_at: None,
    };
    if pending == 0 && !should_delete {
        if let Some(error) = &capture_error {
            report_error(app, wake, error, 0);
        } else {
            let text = if matches!(wake, Wake::Manual) && !state.connected.load(Ordering::Acquire) {
                "P1 が接続されていません"
            } else if capture {
                "取り込み済みです"
            } else {
                "待機中"
            };
            publish(app, "waiting", text, false, Some(0));
        }
        return Ok(outcome);
    }

    // Account operations and upload passes are serialized. A settings change
    // after authorization enqueues a new pass, including when USB is absent.
    let Ok(_authorization) = state.auth.try_lock() else {
        publish(
            app,
            "waiting",
            "Google の接続操作を待っています",
            false,
            Some(pending),
        );
        outcome.retry_at = Some(unix_now() + 15);
        return Ok(outcome);
    };
    let Some(auth) = oauth::drive_auth()? else {
        publish(
            app,
            "waiting",
            "ローカル保存済み · Google Drive を接続してください",
            false,
            Some(pending),
        );
        return Ok(outcome);
    };
    let (settings, token) = {
        let _write = state.settings_write.lock().expect("settings writer lock");
        (
            state.settings.lock().expect("settings lock").clone(),
            crate::desktop::coordinator_token()?,
        )
    };
    if settings.coordinator_url.is_empty() || token.is_none() {
        publish(
            app,
            "waiting",
            "ローカル保存済み · 共有 ID サーバーを設定してください",
            false,
            Some(pending),
        );
        return Ok(outcome);
    }
    let coordinator = Coordinator::new(
        &settings.coordinator_url,
        token
            .as_deref()
            .context("共有 ID サーバーのトークンがありません。")?,
    )?;
    let layout = Layout::new(&settings.root, &settings.layout)?;
    publish(
        app,
        "uploading",
        format!("Google Drive と同期中 · {pending} 件"),
        true,
        Some(pending),
    );
    let engine = Engine::new(DriveClient::new(auth)?, coordinator, layout);
    let report = engine
        .drain(&mut queue, matches!(wake, Wake::Manual | Wake::Settings))
        .await?;
    outcome.retry_at = report.next_retry_at;
    let cleanup = if should_delete
        && settings.delete_after_upload
        && capture_error.is_none()
        && report.issues.is_empty()
        && report.pending == 0
        && state.connected.load(Ordering::Acquire)
    {
        publish(app, "deleting", "P1 本体の削除対象を確認中", true, Some(0));
        let guard = state.usb_session.clone().lock_owned().await;
        let data = state.data.clone();
        let expected_server = settings.coordinator_url;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let enabled = || {
                crate::settings::Settings::load(&data.join("settings.json")).is_ok_and(|current| {
                    current.delete_after_upload && current.coordinator_url == expected_server
                })
            };
            if !enabled() {
                return Ok(0);
            }
            let transport = hidock_core::usb::UsbTransport::open(None)?;
            let mut device = hidock_core::Device::new(transport);
            tauri::async_runtime::block_on(delete_synced_recordings(
                &mut device,
                &mut queue,
                &data.join("captures"),
                &engine,
                enabled,
            ))
        })
        .await?
    } else {
        Ok(0)
    };
    let deleted = match cleanup {
        Ok(count) => count,
        Err(error) => {
            report_error(app, wake, &format!("{error:#}"), report.pending);
            return Ok(outcome);
        }
    };
    if let Some(error) = &capture_error {
        report_error(app, wake, error, report.pending);
    } else if let Some(issue) = report.issues.first() {
        report_error(
            app,
            wake,
            &format!("再試行を待っています · {}", issue.message),
            report.pending,
        );
    } else if report.pending > 0 {
        publish(
            app,
            "waiting",
            format!("再試行待ち · {} 件", report.pending),
            false,
            Some(report.pending),
        );
    } else if report.audio_completed > 0 || report.metadata_completed > 0 || deleted > 0 {
        let text = if deleted > 0 {
            format!("Drive の照合後、P1 本体から {deleted} 件の録音を削除しました")
        } else {
            format!("{pending} 件の録音を Google Drive に保存しました")
        };
        publish(app, "waiting", &text, false, Some(0));
        notify(app, "同期完了", &text);
    } else {
        publish(app, "waiting", "同期済みです", false, Some(0));
    }
    Ok(outcome)
}

fn report_error(app: &AppHandle, wake: Wake, error: &str, pending: usize) {
    publish(app, "error", error, false, Some(pending));
    if matches!(
        wake,
        Wake::Attach | Wake::Manual | Wake::Boot | Wake::Settings
    ) {
        notify(app, "同期エラー", error);
    }
}

fn notify(app: &AppHandle, title: &str, body: &str) {
    match app.notification().builder().title(title).body(body).show() {
        Err(error) => eprintln!("HiDock Sync notification: {error}"),
        Ok(()) if std::env::var_os("HIDOCK_DEBUG_STATUS").is_some() => {
            eprintln!("HiDock Sync notification submitted: {title}");
        }
        Ok(()) => {}
    }
}

async fn deadline(at: Option<Instant>) {
    if let Some(at) = at {
        time::sleep_until(at).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn retry_deadline(at: i64) -> Instant {
    Instant::now() + Duration::from_secs(at.saturating_sub(unix_now()).clamp(0, 3600) as u64)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub async fn watch_usb(app: AppHandle) {
    let mut watcher = nusb::watch_devices().ok();
    let mut devices = HashSet::new();
    if let Some(found) = enumerate().await {
        devices = found;
    }
    publish_presence(&app, !devices.is_empty(), Some(Wake::Boot));
    let mut reconcile = time::interval(Duration::from_secs(5));
    reconcile.set_missed_tick_behavior(MissedTickBehavior::Skip);
    reconcile.tick().await;
    loop {
        let previous = devices.clone();
        tokio::select! {
            event = async {
                match watcher.as_mut() {
                    Some(watch) => watch.next().await,
                    None => std::future::pending().await,
                }
            } => match event {
                Some(HotplugEvent::Connected(device)) if is_p1(&device) => { devices.insert(device.id()); }
                Some(HotplugEvent::Disconnected(id)) => { devices.remove(&id); }
                Some(_) => {}
                None => { watcher = nusb::watch_devices().ok(); }
            },
            _ = reconcile.tick() => {
                if let Some(found) = enumerate().await {
                    devices = found;
                }
            }
        }
        if devices != previous {
            let attached = devices.difference(&previous).next().is_some();
            publish_presence(&app, !devices.is_empty(), attached.then_some(Wake::Attach));
        }
    }
}

async fn enumerate() -> Option<HashSet<DeviceId>> {
    nusb::list_devices()
        .await
        .ok()
        .map(|devices| devices.filter(is_p1).map(|device| device.id()).collect())
}

fn is_p1(device: &nusb::DeviceInfo) -> bool {
    device.vendor_id() == 0x10d6 && device.product_id() == 0xb00e
}

fn publish_presence(app: &AppHandle, connected: bool, wake: Option<Wake>) {
    let state = app.state::<AppState>();
    state.connected.store(connected, Ordering::Release);
    let updated = {
        let mut status = state.status.lock().expect("status lock");
        status.connected = connected;
        status.clone()
    };
    emit_status(app, &updated);
    if let Some(wake) = wake {
        state.notify_worker(wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_sync_still_reads_usb_when_automatic_sync_is_off() {
        let schedule = Schedule::default();
        assert!(!schedule.capture(Wake::Attach, true, false));
        assert!(schedule.capture(Wake::Manual, true, false));
        assert!(!schedule.capture(Wake::RetryDrive, true, true));
        assert!(!schedule.capture(Wake::Manual, false, true));
    }

    #[test]
    fn usb_retries_are_bounded_and_recovery_resets_attempts() {
        let now = Instant::now();
        let mut schedule = Schedule::default();
        for seconds in [2, 5, 12] {
            schedule.after_capture(true, true, now);
            assert_eq!(schedule.usb, Some(now + Duration::from_secs(seconds)));
        }
        schedule.after_capture(true, true, now);
        assert_eq!(schedule.usb, None);
        schedule.after_capture(false, true, now);
        assert_eq!(schedule.usb_attempts, 0);
    }
}
