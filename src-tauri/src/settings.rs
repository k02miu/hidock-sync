use std::{fs, io, path::Path};

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sync_engine::{Coordinator, Layout};
use tempfile::NamedTempFile;

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub root: String,
    pub layout: String,
    pub coordinator_url: String,
    pub auto_sync: bool,
    pub mobile_data: bool,
    pub retention_days: u16,
    pub delete_after_upload: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            root: "HiDock P1".into(),
            layout: "YYYY/YYYY-MM-DD".into(),
            coordinator_url: String::new(),
            auto_sync: true,
            mobile_data: false,
            retention_days: 0,
            delete_after_upload: false,
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self, path: &Path, base: &Path) -> Result<()> {
        let mut file = NamedTempFile::new_in(base)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    pub fn validate(&self, token: Option<&str>) -> Result<()> {
        Layout::new(&self.root, &self.layout)?;
        ensure!(
            self.retention_days <= 3650,
            "保持日数は0〜3650の整数で指定してください。"
        );
        if let Some(token) = token {
            ensure!(
                token.len() >= 32,
                "共有 ID サーバーのトークンには32バイト以上を指定してください。"
            );
        }
        if !self.coordinator_url.is_empty() {
            Coordinator::new(&self.coordinator_url, &"0".repeat(32))?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct SaveSettings {
    #[serde(flatten)]
    pub values: Settings,
    pub coordinator_token: Option<String>,
    #[serde(default)]
    pub confirm_delete: bool,
    #[cfg(target_os = "macos")]
    pub autostart: bool,
}

impl SaveSettings {
    pub fn validate_delete_activation(&self, previous: &Settings) -> Result<()> {
        ensure!(
            !self.values.delete_after_upload || previous.delete_after_upload || self.confirm_delete,
            "P1 本体からの削除を有効にする前に、画面で対象を確認してください。"
        );
        Ok(())
    }
}

#[derive(Serialize)]
pub struct SettingsView {
    #[serde(flatten)]
    pub values: Settings,
    pub autostart: bool,
    pub platform: &'static str,
    pub has_coordinator_token: bool,
    pub drive_connected: bool,
    pub oauth_configured: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_settings_keep_retentions_unlimited_and_device_delete_off() -> Result<()> {
        let old: Settings = serde_json::from_str(r#"{"root":"recordings","auto_sync":true}"#)?;
        assert_eq!(old.retention_days, 0);
        assert!(!old.delete_after_upload);
        Ok(())
    }

    #[test]
    fn enabling_device_delete_requires_an_explicit_confirmation() -> Result<()> {
        let mut change: SaveSettings =
            serde_json::from_str(r#"{"delete_after_upload":true,"autostart":false}"#)?;
        let previous = Settings::default();
        assert!(change.validate_delete_activation(&previous).is_err());
        change.confirm_delete = true;
        change.validate_delete_activation(&previous)?;
        change.confirm_delete = false;
        change.validate_delete_activation(&change.values)?;
        Ok(())
    }
}
