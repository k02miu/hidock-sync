use std::{
    env,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context, Result};
use clap::Args;
use hidock_import::{adopt_file, capture_mac, recover_captures, ImportReport};
use sync_engine::{Coordinator, DriveAuth, DriveClient, Engine, Layout, Queue};

#[derive(Args)]
pub struct Options {
    /// Local persistent queue and recording directory.
    #[arg(long, env = "HIDOCK_STATE_DIR")]
    state_dir: Option<PathBuf>,

    /// Root Drive folder name.
    #[arg(long, env = "HIDOCK_DRIVE_ROOT", default_value = "HiDock P1")]
    root: String,

    /// Subfolder pattern. Supported tokens are YYYY, MM and DD.
    #[arg(long, env = "HIDOCK_DRIVE_LAYOUT", default_value = "YYYY/YYYY-MM-DD")]
    layout: String,

    /// Save to the local queue without making network requests.
    #[arg(long, conflicts_with_all = ["watch", "retry_now"])]
    queue_only: bool,

    /// Keep retrying queued parts at their scheduled times until the queue drains.
    #[arg(long)]
    watch: bool,

    /// Process queued parts on the first pass even if their backoff is ongoing.
    #[arg(long)]
    retry_now: bool,
}

pub async fn upload(files: &[PathBuf], options: Options) -> Result<()> {
    let mut queue = open_queue(&options)?;
    let synced_by = device_label();
    let mut import = ImportReport::default();
    for file in files {
        adopt_file(&mut queue, file, &synced_by, &mut import);
    }

    finish(&mut queue, options, &import).await
}

pub async fn run(usb_serial: Option<&str>, skip_usb: bool, options: Options) -> Result<()> {
    let mut queue = open_queue(&options)?;
    let synced_by = device_label();
    let captures = queue.root().join("captures");
    let mut import = ImportReport::default();
    recover_captures(&mut queue, &captures, &synced_by, &mut import);
    if !skip_usb {
        if let Err(error) = capture_mac(
            &mut queue,
            &captures,
            usb_serial,
            &synced_by,
            &mut import,
            |_, _| {},
        ) {
            import.errors.push(format!("P1: {error:#}"));
        }
    }

    finish(&mut queue, options, &import).await
}

fn open_queue(options: &Options) -> Result<Queue> {
    let path = match &options.state_dir {
        Some(path) => path.to_owned(),
        None => default_state_dir()
            .context("HIDOCK_STATE_DIR または --state-dir を指定してください。")?,
    };
    Queue::open(&path)
}

fn default_state_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        if let Some(state) = env::var_os("XDG_STATE_HOME").filter(|state| !state.is_empty()) {
            return Some(PathBuf::from(state).join("hidock-sync"));
        }
    }
    let home = PathBuf::from(env::var_os("HOME").filter(|home| !home.is_empty())?);
    let parent = if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        home.join(".local").join("state")
    };
    Some(parent.join("hidock-sync"))
}

fn device_label() -> String {
    env::var("HIDOCK_SYNC_DEVICE")
        .ok()
        .filter(|label| !label.trim().is_empty())
        .unwrap_or_else(|| format!("{} CLI", env::consts::OS))
}

async fn finish(queue: &mut Queue, options: Options, import: &ImportReport) -> Result<()> {
    let mut pending = 0;
    if options.queue_only {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "import": import }))?
        );
    } else {
        let engine = engine(&options)?;
        let mut force = options.retry_now;
        loop {
            let report = engine.drain(queue, force).await?;
            pending = report.pending;
            let next_retry_at = report.next_retry_at;
            let result = serde_json::json!({ "import": import, "upload": report });
            if options.watch {
                println!("{result}");
            } else {
                println!("{}", serde_json::to_string_pretty(&result)?);
            }

            if !options.watch || pending == 0 {
                break;
            }
            let Some(next_retry_at) = next_retry_at else {
                break;
            };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let delay = (next_retry_at.max(0) as u64).saturating_sub(now).max(1);
            tokio::time::sleep(Duration::from_secs(delay)).await;
            force = false;
        }
    }
    if !import.errors.is_empty() {
        bail!("取り込み中にエラーが発生しました。結果の import.errors を確認してください。");
    }
    if pending != 0 {
        bail!("{pending} 件の録音がローカルキューで再試行待ちです。");
    }
    Ok(())
}

fn engine(options: &Options) -> Result<Engine> {
    let auth = match read_env("HIDOCK_GOOGLE_ACCESS_TOKEN")? {
        Some(token) => DriveAuth::AccessToken(token),
        None => DriveAuth::RefreshToken {
            client_id: require_env("HIDOCK_GOOGLE_CLIENT_ID")?,
            client_secret: read_env("HIDOCK_GOOGLE_CLIENT_SECRET")?,
            refresh_token: require_env("HIDOCK_GOOGLE_REFRESH_TOKEN")?,
        },
    };
    let drive = DriveClient::new(auth)?;
    let coordinator = Coordinator::new(
        &require_env("HIDOCK_COORDINATOR_URL")?,
        &require_env("HIDOCK_COORDINATOR_TOKEN")?,
    )?;
    let layout = Layout::new(&options.root, &options.layout)?;
    Ok(Engine::new(drive, coordinator, layout))
}

fn read_env(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => bail!("環境変数 {name} が UTF-8 ではありません。"),
    }
}

fn require_env(name: &str) -> Result<String> {
    read_env(name)?.with_context(|| {
        format!(
            "環境変数 {name} を指定してください。ローカル保存のみなら --queue-only を使えます。"
        )
    })
}
