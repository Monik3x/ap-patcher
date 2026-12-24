//! Persisted user preferences shared by the GUI (game folder, pack paths, source selection,
//! patch options, launcher companion and updater toggles).

use crate::engine::PatchOptions;
use crate::error::Result;
use crate::sources::TranslationSourceId;
use crate::tx::write_atomic;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const PREFS_SCHEMA: u32 = 1;
pub const PREFS_FILENAME: &str = "prefs.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserPrefs {
    pub schema: u32,
    pub game_dir: Option<String>,
    pub launcher_exe: Option<String>,
    pub data_zip: Option<String>,
    pub selected_source: TranslationSourceId,
    pub selected_language: String,
    pub custom_overlay_path: Option<String>,
    pub patch_options: PatchOptions,
    pub auto_check_updates: bool,
    pub auto_sync_and_patch_on_attach: bool,
}

impl Default for UserPrefs {
    fn default() -> Self {
        Self {
            schema: PREFS_SCHEMA,
            game_dir: None,
            launcher_exe: None,
            data_zip: None,
            selected_source: TranslationSourceId::Lani27,
            selected_language: "en".into(),
            custom_overlay_path: None,
            patch_options: PatchOptions::default(),
            auto_check_updates: true,
            auto_sync_and_patch_on_attach: false,
        }
    }
}

/// `%LOCALAPPDATA%\ap-patcher\prefs.json` on Windows, `$XDG_CONFIG_HOME` or `~/.config` elsewhere,
/// falling back to the executable's directory.
pub fn default_prefs_path() -> Option<PathBuf> {
    let env_dir = |var: &str| {
        std::env::var_os(var)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        env_dir("LOCALAPPDATA")
    } else {
        env_dir("XDG_CONFIG_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".config")))
    };
    let dir = match base {
        Some(b) => b.join("ap-patcher"),
        None => std::env::current_exe().ok()?.parent()?.to_path_buf(),
    };
    Some(dir.join(PREFS_FILENAME))
}

/// Load preferences, returning defaults when the file does not exist yet.
pub fn load_prefs(path: &Path) -> Result<UserPrefs> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(UserPrefs::default()),
        Err(e) => Err(e.into()),
    }
}

pub fn save_prefs(path: &Path, prefs: &UserPrefs) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(prefs)?;
    write_atomic(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotfix::KiboHudOptions;

    #[test]
    fn prefs_roundtrip_and_missing_file_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(PREFS_FILENAME);
        assert_eq!(load_prefs(&path).unwrap(), UserPrefs::default());

        let prefs = UserPrefs {
            game_dir: Some(r"D:\Games\YostarGames\AZUPRO_JP".into()),
            launcher_exe: Some(
                r"D:\Games\YostarGames\AZUPRO_JP_Gamelauncher\AZUPRO_JP_Gamelauncher.exe".into(),
            ),
            data_zip: Some("english-data.zip".into()),
            selected_source: TranslationSourceId::KiboTl,
            selected_language: "ru".into(),
            custom_overlay_path: Some("custom.gz".into()),
            patch_options: PatchOptions {
                disable_taa: true,
                mob_distance_increase: Some(40),
                optional_features: vec!["hide_hud_uid".into()],
                kibo_hud: KiboHudOptions {
                    hud_range: true,
                    hud_range_m: 9_000,
                    debug_log: true,
                    ..KiboHudOptions::default()
                },
                ..PatchOptions::default()
            },
            auto_check_updates: false,
            auto_sync_and_patch_on_attach: true,
            ..UserPrefs::default()
        };
        save_prefs(&path, &prefs).unwrap();
        assert_eq!(load_prefs(&path).unwrap(), prefs);
    }

    #[test]
    fn prefs_missing_fields_use_defaults() {
        let parsed: UserPrefs = serde_json::from_str(
            r#"{"game_dir":"C:/AZUPRO_JP","patch_options":{"disable_taa":true},"future_field":1}"#,
        )
        .unwrap();
        assert_eq!(parsed.schema, PREFS_SCHEMA);
        assert_eq!(parsed.game_dir.as_deref(), Some("C:/AZUPRO_JP"));
        assert_eq!(parsed.selected_source, TranslationSourceId::Lani27);
        assert_eq!(parsed.selected_language, "en");
        assert!(parsed.auto_check_updates);
        assert!(!parsed.auto_sync_and_patch_on_attach);
        assert!(parsed.patch_options.disable_taa);
        assert!(parsed.patch_options.enable_ui_layouts);
        assert!(parsed.patch_options.enable_graphics);
        assert_eq!(parsed.patch_options.kibo_hud, KiboHudOptions::default());

        let empty: UserPrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, UserPrefs::default());
    }

    #[test]
    fn corrupt_prefs_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PREFS_FILENAME);
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_prefs(&path).is_err());
    }
}
