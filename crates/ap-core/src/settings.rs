use crate::codec::{playerprefs_decode, playerprefs_encode};
use crate::error::{PatchError, Result};
use crate::hash::{playerprefs_reg_key, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const BOOT_ASYNC_SHADER_KEY: &str = "d3d11-runtime-async-shader";
pub const YOSTAR_REGISTRY_SUBKEY: &str = r"Software\YostarJP\AzurPromiliaJP";
pub const JP_LAUNCHER_API_BASE: &str = "https://api-launcher-jp.yo-star.com";

// ---------------------------------------------------------------------------
// 1. DX11 Async Shaders (`AzurPromiliaJP_Data/boot.config`)
// ---------------------------------------------------------------------------

/// Read whether `d3d11-runtime-async-shader=1` is set in `boot.config`.
pub fn read_async_shaders(boot_config_path: &Path) -> Result<bool> {
    if !boot_config_path.is_file() {
        return Ok(false);
    }
    let text = fs::read_to_string(boot_config_path)?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("d3d11-runtime-async-shader=") {
            return Ok(val.trim() == "1");
        }
    }
    Ok(false)
}

/// Compute updated `boot.config` text toggling `d3d11-runtime-async-shader=0|1`, preserving
/// original line endings, surrounding whitespace, and unrelated settings. An absent key is already
/// disabled, so disabling leaves `existing` unchanged.
pub fn format_async_shaders_config(existing: &str, enabled: bool) -> String {
    let target_val = if enabled { "1" } else { "0" };
    let key_prefix = format!("{BOOT_ASYNC_SHADER_KEY}=");

    let mut out = String::with_capacity(existing.len() + 32);
    let mut found = false;
    for segment in existing.split_inclusive('\n') {
        let (line_body, line_end) = if let Some(s) = segment.strip_suffix("\r\n") {
            (s, "\r\n")
        } else if let Some(s) = segment.strip_suffix('\n') {
            (s, "\n")
        } else {
            (segment, "")
        };
        let leading_len = line_body.len() - line_body.trim_start().len();
        if let Some(after_eq) = line_body[leading_len..].strip_prefix(&key_prefix) {
            found = true;
            let val_lead = after_eq.len() - after_eq.trim_start().len();
            let val_trimmed = after_eq[val_lead..].trim_end();
            let val_trail = &after_eq[val_lead + val_trimmed.len()..];
            out.push_str(&line_body[..leading_len]);
            out.push_str(&key_prefix);
            out.push_str(&after_eq[..val_lead]);
            out.push_str(target_val);
            out.push_str(val_trail);
            out.push_str(line_end);
        } else {
            out.push_str(segment);
        }
    }

    if !found {
        if !enabled {
            return existing.to_string();
        }
        let line_ending = if existing.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(line_ending);
        }
        out.push_str(&key_prefix);
        out.push_str(target_val);
        if existing.is_empty() || existing.ends_with('\n') {
            out.push_str(line_ending);
        }
    }
    out
}

/// Toggle `d3d11-runtime-async-shader=0|1` atomically in `boot.config`, preserving line endings and all other lines.
pub fn write_async_shaders(boot_config_path: &Path, enabled: bool) -> Result<()> {
    let existing = if boot_config_path.is_file() {
        fs::read_to_string(boot_config_path)?
    } else {
        String::new()
    };
    let out = format_async_shaders_config(&existing, enabled);
    crate::tx::write_atomic(boot_config_path, out.as_bytes())
}

// ---------------------------------------------------------------------------
// 2. Disable TAA (`HKCU\Software\YostarJP\AzurPromiliaJP` Unity PlayerPrefs)
// ---------------------------------------------------------------------------

/// Abstraction over Unity's PlayerPrefs key-value store so Disable TAA can run
/// against live Windows Registry OR against an in-memory map in unit tests.
pub trait PrefsStore {
    fn get_binary(&self, key: &str) -> Result<Option<Vec<u8>>>;
    fn set_binary(&mut self, key: &str, value: &[u8]) -> Result<()>;
    fn delete_value(&mut self, key: &str) -> Result<()>;
}

/// Portable in-memory `PrefsStore` for unit tests and non-Windows platforms.
#[derive(Debug, Default, Clone)]
pub struct MemoryPrefsStore {
    pub values: BTreeMap<String, Vec<u8>>,
}

impl PrefsStore for MemoryPrefsStore {
    fn get_binary(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.values.get(key).cloned())
    }
    fn set_binary(&mut self, key: &str, value: &[u8]) -> Result<()> {
        self.values.insert(key.to_string(), value.to_vec());
        Ok(())
    }
    fn delete_value(&mut self, key: &str) -> Result<()> {
        self.values.remove(key);
        Ok(())
    }
}

#[cfg(windows)]
pub struct WindowsRegistryPrefsStore {
    subkey: String,
}

#[cfg(windows)]
impl WindowsRegistryPrefsStore {
    pub fn yostar_jp() -> Self {
        Self {
            subkey: YOSTAR_REGISTRY_SUBKEY.to_string(),
        }
    }
}

#[cfg(windows)]
impl PrefsStore for WindowsRegistryPrefsStore {
    fn get_binary(&self, key: &str) -> Result<Option<Vec<u8>>> {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let sub = match hkcu.open_subkey(&self.subkey) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(PatchError::Settings(format!(
                    "registry open '{}' for read: {e}",
                    self.subkey
                )))
            }
        };
        match sub.get_raw_value(key) {
            Ok(v) => Ok(Some(v.bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PatchError::Settings(format!("registry read '{key}': {e}"))),
        }
    }

    fn set_binary(&mut self, key: &str, value: &[u8]) -> Result<()> {
        use winreg::enums::{HKEY_CURRENT_USER, REG_BINARY};
        use winreg::{RegKey, RegValue};
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (sub, _) = hkcu
            .create_subkey(&self.subkey)
            .map_err(|e| PatchError::Settings(format!("registry open '{}': {e}", self.subkey)))?;
        sub.set_raw_value(
            key,
            &RegValue {
                bytes: value.to_vec(),
                vtype: REG_BINARY,
            },
        )
        .map_err(|e| PatchError::Settings(format!("registry write '{key}': {e}")))?;
        Ok(())
    }

    fn delete_value(&mut self, key: &str) -> Result<()> {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let sub = match hkcu.open_subkey_with_flags(&self.subkey, winreg::enums::KEY_SET_VALUE) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(PatchError::Settings(format!(
                    "registry open '{}' for delete: {e}",
                    self.subkey
                )))
            }
        };
        match sub.delete_value(key) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(PatchError::Settings(format!(
                "registry delete '{key}': {e}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaaBackup {
    pub uid: String,
    pub key_36: String,
    pub prev_36: Option<Vec<u8>>,
    pub key_42: String,
    pub prev_42: Option<Vec<u8>>,
}

/// Read the active player's UID from `lastUid_h{djb2}` using the 16-byte PlayerPrefs XOR key.
pub fn read_last_uid<S: PrefsStore>(store: &S, prefs_xor_key: &[u8; 16]) -> Result<String> {
    let reg_key = playerprefs_reg_key("lastUid");
    let raw = store
        .get_binary(&reg_key)?
        .ok_or_else(|| PatchError::Settings(format!("PlayerPrefs '{reg_key}' not found")))?;
    let b64 = String::from_utf8(raw)
        .map_err(|e| PatchError::Settings(format!("invalid UTF-8 in lastUid: {e}")))?;
    let uid = playerprefs_decode(&b64, prefs_xor_key)?;
    if uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
        return Err(PatchError::Settings(format!(
            "unexpected decoded UID '{uid}'"
        )));
    }
    Ok(uid)
}

/// Read the current TAA PlayerPrefs values without mutating the store so the backup can be
/// persisted in the WAL transaction journal BEFORE any registry write occurs.
pub fn capture_taa_backup<S: PrefsStore>(store: &S, prefs_xor_key: &[u8; 16]) -> Result<TaaBackup> {
    let uid = read_last_uid(store, prefs_xor_key)?;
    let key_36 = playerprefs_reg_key(&format!("setting_{uid}_36"));
    let key_42 = playerprefs_reg_key(&format!("setting_{uid}_42"));
    let prev_36 = store.get_binary(&key_36)?;
    let prev_42 = store.get_binary(&key_42)?;
    Ok(TaaBackup {
        uid,
        key_36,
        prev_36,
        key_42,
        prev_42,
    })
}

/// Write the Disable TAA values (`"1\0"` XOR+Base64 `REG_BINARY`) using an already-captured backup.
pub fn write_disable_taa<S: PrefsStore>(
    store: &mut S,
    backup: &TaaBackup,
    prefs_xor_key: &[u8; 16],
) -> Result<()> {
    let mut encoded = playerprefs_encode("1", prefs_xor_key).into_bytes();
    encoded.push(0); // Unity REG_BINARY null terminator
    store.set_binary(&backup.key_36, &encoded)?;
    store.set_binary(&backup.key_42, &encoded)?;
    Ok(())
}

/// Apply the Disable TAA mod by capturing current values and setting `setting_{uid}_36_h...` and
/// `setting_{uid}_42_h...` to the XOR+Base64 encoding of `"1"` (null-terminated `REG_BINARY`).
pub fn apply_disable_taa<S: PrefsStore>(
    store: &mut S,
    prefs_xor_key: &[u8; 16],
) -> Result<TaaBackup> {
    let backup = capture_taa_backup(store, prefs_xor_key)?;
    write_disable_taa(store, &backup, prefs_xor_key)?;
    Ok(backup)
}

/// Restore previous TAA PlayerPrefs values from a `TaaBackup`.
pub fn restore_taa<S: PrefsStore>(store: &mut S, backup: &TaaBackup) -> Result<()> {
    match &backup.prev_36 {
        Some(v) => store.set_binary(&backup.key_36, v)?,
        None => store.delete_value(&backup.key_36)?,
    }
    match &backup.prev_42 {
        Some(v) => store.set_binary(&backup.key_42, v)?,
        None => store.delete_value(&backup.key_42)?,
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. Official JP CDN Signing (`client_sign` + `app.asar` salt extraction)
// ---------------------------------------------------------------------------

/// Compute Yostar JP launcher `client_sign` header: `lowercase_hex(SHA256(body_json + salt))`.
pub fn compute_cdn_client_sign(body_json: &str, salt: &str) -> String {
    let mut data = Vec::with_capacity(body_json.len() + salt.len());
    data.extend_from_slice(body_json.as_bytes());
    data.extend_from_slice(salt.as_bytes());
    sha256_hex(&data)
}

/// Extract the 32-char uppercase hex signing salt from the official launcher's `app.asar` (`salt: "..."`).
pub fn extract_launcher_salt_from_asar(asar_bytes: &[u8]) -> Result<String> {
    let needle = b"salt: \"";
    for window_start in 0..asar_bytes.len().saturating_sub(needle.len() + 33) {
        if &asar_bytes[window_start..window_start + needle.len()] == needle {
            let s_start = window_start + needle.len();
            let candidate = &asar_bytes[s_start..s_start + 32];
            if asar_bytes.get(s_start + 32) == Some(&b'"')
                && candidate
                    .iter()
                    .all(|&b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
            {
                return Ok(String::from_utf8(candidate.to_vec()).unwrap());
            }
        }
    }
    Err(PatchError::MissingContent(
        "launcher signing salt not found in app.asar".into(),
    ))
}

// ---------------------------------------------------------------------------
// 4. Game Installation Auto-Detection
// ---------------------------------------------------------------------------

/// Return true if `dir` looks like a valid Azur Promilia JP game root.
pub fn is_valid_game_dir(dir: &Path) -> bool {
    dir.join("GameAssembly.dll").is_file() && dir.join("AzurPromiliaJP_Data").is_dir()
}

/// Extract the Azur Promilia JP root path from a Unity `Player.log` / `Player-prev.log`
/// (`.../AzurPromiliaJP_Data/...`).
pub fn detect_game_dir_from_player_log(log_text: &str) -> Option<PathBuf> {
    const MARKER: &str = "AzurPromiliaJP_Data";
    for line in log_text.lines().take(64) {
        let Some(marker_pos) = line.find(MARKER) else {
            continue;
        };
        let prefix = line[..marker_pos].trim_end_matches(['/', '\\']);
        if prefix.is_empty() {
            continue;
        }
        // Look for a Windows drive prefix (`X:/` or `X:\`) or a POSIX root `/` inside the line.
        let path_start = prefix
            .as_bytes()
            .windows(3)
            .rposition(|w| {
                w[0].is_ascii_alphabetic() && w[1] == b':' && (w[2] == b'/' || w[2] == b'\\')
            })
            .or_else(|| prefix.rfind(" /").map(|i| i + 1))
            .or_else(|| prefix.starts_with('/').then_some(0));
        if let Some(start) = path_start {
            let candidate = prefix[start..].trim().trim_matches('"');
            if !candidate.is_empty() {
                return Some(PathBuf::from(candidate));
            }
        }
    }
    None
}

/// Best-effort read-only auto-detection of the Azur Promilia JP installation directory.
pub fn detect_game_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    // 1. Unity Player.log / Player-prev.log in LocalLow (accurate even for custom drives/folders).
    if let Ok(cache_dir) = crate::catalog::default_user_game_cache_dir() {
        for log_name in ["Player.log", "Player-prev.log"] {
            if let Ok(text) = fs::read_to_string(cache_dir.join(log_name)) {
                if let Some(p) = detect_game_dir_from_player_log(&text) {
                    candidates.push(p);
                }
            }
        }
    }

    // 2. Windows Uninstall registry entries mentioning Azur Promilia / AZUPRO_JP.
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        use winreg::RegKey;
        let roots = [
            RegKey::predef(HKEY_CURRENT_USER),
            RegKey::predef(HKEY_LOCAL_MACHINE),
        ];
        let subkeys = [
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
            r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ];
        for root in &roots {
            for sub in &subkeys {
                let Ok(uninstall) = root.open_subkey(sub) else {
                    continue;
                };
                for name in uninstall.enum_keys().flatten() {
                    let lower = name.to_ascii_lowercase();
                    if !(lower.contains("azupro")
                        || lower.contains("promilia")
                        || lower.contains("yostar"))
                    {
                        continue;
                    }
                    let Ok(entry) = uninstall.open_subkey(&name) else {
                        continue;
                    };
                    if let Ok(loc) = entry.get_value::<String, _>("InstallLocation") {
                        let trimmed = loc.trim().trim_matches('"');
                        if !trimmed.is_empty() {
                            let p = PathBuf::from(trimmed);
                            candidates.push(p.clone());
                            if let Some(parent) = p.parent() {
                                candidates.push(parent.join("AZUPRO_JP"));
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Common Yostar JP install paths across fixed drive letters.
    #[cfg(windows)]
    {
        for drive in 'C'..='Z' {
            let root = PathBuf::from(format!("{drive}:\\"));
            if !root.exists() {
                continue;
            }
            for rel in [
                r"YostarGames\AZUPRO_JP",
                r"Games\YostarGames\AZUPRO_JP",
                r"Program Files\YostarGames\AZUPRO_JP",
                r"Program Files (x86)\YostarGames\AZUPRO_JP",
                r"AZUPRO_JP",
                r"AzurPromiliaJP",
            ] {
                candidates.push(root.join(rel));
            }
        }
    }

    candidates.into_iter().find(|p| is_valid_game_dir(p))
}

pub const LAUNCHER_DIR_NAME: &str = "AZUPRO_JP_Gamelauncher";
pub const LAUNCHER_EXE_NAME: &str = "AZUPRO_JP_Gamelauncher.exe";
pub const GAME_EXE_NAME: &str = "AzurPromiliaJP.exe";

/// Best-effort read-only discovery of the official Yostar JP launcher executable. The verified
/// layout installs it beside the game: `<root>/AZUPRO_JP` and
/// `<root>/AZUPRO_JP_Gamelauncher/AZUPRO_JP_Gamelauncher.exe`.
pub fn detect_launcher_exe(game_dir: Option<&Path>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(parent) = game_dir.and_then(Path::parent) {
        candidates.push(parent.join(LAUNCHER_DIR_NAME).join(LAUNCHER_EXE_NAME));
    }

    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        use winreg::RegKey;
        let roots = [
            RegKey::predef(HKEY_CURRENT_USER),
            RegKey::predef(HKEY_LOCAL_MACHINE),
        ];
        let subkeys = [
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
            r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ];
        for root in &roots {
            for sub in &subkeys {
                let Ok(uninstall) = root.open_subkey(sub) else {
                    continue;
                };
                for name in uninstall.enum_keys().flatten() {
                    let lower = name.to_ascii_lowercase();
                    if !(lower.contains("azupro_jp_gamelauncher") || lower.contains("yostar")) {
                        continue;
                    }
                    let Ok(entry) = uninstall.open_subkey(&name) else {
                        continue;
                    };
                    if let Ok(loc) = entry.get_value::<String, _>("InstallLocation") {
                        let trimmed = loc.trim().trim_matches('"');
                        if !trimmed.is_empty() {
                            let p = PathBuf::from(trimmed);
                            candidates.push(p.join(LAUNCHER_EXE_NAME));
                            candidates.push(p.join(LAUNCHER_DIR_NAME).join(LAUNCHER_EXE_NAME));
                        }
                    }
                    if let Ok(icon) = entry.get_value::<String, _>("DisplayIcon") {
                        if let Some(p) = launcher_path_from_display_icon(&icon) {
                            candidates.push(p);
                        }
                    }
                }
            }
        }

        for drive in 'C'..='Z' {
            let root = PathBuf::from(format!("{drive}:\\"));
            if !root.exists() {
                continue;
            }
            for rel in [
                r"YostarGames",
                r"Games\YostarGames",
                r"Program Files\YostarGames",
                r"Program Files (x86)\YostarGames",
            ] {
                candidates.push(
                    root.join(rel)
                        .join(LAUNCHER_DIR_NAME)
                        .join(LAUNCHER_EXE_NAME),
                );
            }
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

/// Parse an Uninstall `DisplayIcon` value (`"C:\...\AZUPRO_JP_Gamelauncher.exe",0`) into the
/// launcher path when it names the launcher executable.
pub fn launcher_path_from_display_icon(icon: &str) -> Option<PathBuf> {
    let trimmed = icon.trim();
    let unquoted = match trimmed.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => trimmed.rsplit_once(',').map_or(trimmed, |(path, idx)| {
            if idx.trim().parse::<i32>().is_ok() {
                path
            } else {
                trimmed
            }
        }),
    };
    let path = unquoted.trim();
    let file_name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    file_name
        .eq_ignore_ascii_case(LAUNCHER_EXE_NAME)
        .then(|| PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_boot_config_async_shaders_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let boot = dir.path().join("boot.config");
        fs::write(
            &boot,
            "gfx-enable-gfx-jobs=1\r\nd3d11-runtime-async-shader=0\r\n",
        )
        .unwrap();
        assert!(!read_async_shaders(&boot).unwrap());

        write_async_shaders(&boot, true).unwrap();
        assert!(read_async_shaders(&boot).unwrap());
        let text = fs::read_to_string(&boot).unwrap();
        assert!(text.contains("gfx-enable-gfx-jobs=1\r\n"));
        assert!(text.contains("d3d11-runtime-async-shader=1\r\n"));

        write_async_shaders(&boot, false).unwrap();
        assert!(!read_async_shaders(&boot).unwrap());

        // Real boot.config omits a trailing newline; toggling 0 <-> 1 must keep the exact byte length.
        let no_nl = "gfx-enable-gfx-jobs=1\r\nd3d11-runtime-async-shader=0";
        let toggled = format_async_shaders_config(no_nl, true);
        assert_eq!(
            toggled,
            "gfx-enable-gfx-jobs=1\r\nd3d11-runtime-async-shader=1"
        );
        assert_eq!(toggled.len(), no_nl.len());

        // Absent key is already disabled and must not grow boot.config on default apply.
        let without_key = "gfx-enable-gfx-jobs=1\nother=2";
        assert_eq!(format_async_shaders_config(without_key, false), without_key);

        // Mixed line endings and whitespace around the value preserve exact byte length.
        let mixed = "gfx-enable-gfx-jobs=1\r\n  d3d11-runtime-async-shader= 0 \nlast=1";
        let mixed_on = format_async_shaders_config(mixed, true);
        assert_eq!(
            mixed_on,
            "gfx-enable-gfx-jobs=1\r\n  d3d11-runtime-async-shader= 1 \nlast=1"
        );
        assert_eq!(mixed_on.len(), mixed.len());
    }

    #[test]
    fn test_disable_taa_prefs_roundtrip() {
        let mut store = MemoryPrefsStore::default();
        let xor_key = *b"0123456789abcdef";
        let mut last_uid_val = playerprefs_encode("987654321", &xor_key).into_bytes();
        last_uid_val.push(0);
        store
            .set_binary(&playerprefs_reg_key("lastUid"), &last_uid_val)
            .unwrap();

        let backup = apply_disable_taa(&mut store, &xor_key).unwrap();
        assert_eq!(backup.uid, "987654321");
        let v36 = store.get_binary(&backup.key_36).unwrap().unwrap();
        assert_eq!(
            playerprefs_decode(&String::from_utf8(v36).unwrap(), &xor_key).unwrap(),
            "1"
        );

        restore_taa(&mut store, &backup).unwrap();
        assert_eq!(store.get_binary(&backup.key_36).unwrap(), None);
        assert_eq!(store.get_binary(&backup.key_42).unwrap(), None);
    }

    #[test]
    fn test_cdn_sign_and_asar_salt() {
        let fake_asar =
            b"header... const cfg = { salt: \"ABCDEF0123456789FEDCBA9876543210\" }; ...";
        let salt = extract_launcher_salt_from_asar(fake_asar).unwrap();
        assert_eq!(salt, "ABCDEF0123456789FEDCBA9876543210");
        let sig = compute_cdn_client_sign("{\"version\":\"1.0.1\"}", &salt);
        assert_eq!(sig.len(), 64);
    }

    #[test]
    fn test_detect_game_dir_from_player_log_and_validation() {
        let sample = "\
Initialize engine version: 2022.3.62f3 (d753e4a22e15)\n\
[Subsystems] Discovering subsystems at path D:/games/YostarGames/AZUPRO_JP/AzurPromiliaJP_Data/UnitySubsystems\n";
        assert_eq!(
            detect_game_dir_from_player_log(sample),
            Some(PathBuf::from("D:/games/YostarGames/AZUPRO_JP"))
        );
        assert_eq!(detect_game_dir_from_player_log("no path here"), None);

        let tmp = tempfile::tempdir().unwrap();
        assert!(!is_valid_game_dir(tmp.path()));
        fs::write(tmp.path().join("GameAssembly.dll"), b"MZ").unwrap();
        fs::create_dir_all(tmp.path().join("AzurPromiliaJP_Data")).unwrap();
        assert!(is_valid_game_dir(tmp.path()));
    }

    #[test]
    fn detect_launcher_exe_finds_sibling_of_game_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let game = tmp.path().join("AZUPRO_JP");
        fs::create_dir_all(&game).unwrap();
        let launcher_dir = tmp.path().join(LAUNCHER_DIR_NAME);
        fs::create_dir_all(&launcher_dir).unwrap();
        let exe = launcher_dir.join(LAUNCHER_EXE_NAME);
        fs::write(&exe, b"MZ").unwrap();
        assert_eq!(detect_launcher_exe(Some(&game)), Some(exe));
    }

    #[test]
    fn display_icon_parsing_accepts_only_the_launcher_exe() {
        assert_eq!(
            launcher_path_from_display_icon(
                r#""D:\YostarGames\AZUPRO_JP_Gamelauncher\AZUPRO_JP_Gamelauncher.exe",0"#
            ),
            Some(PathBuf::from(
                r"D:\YostarGames\AZUPRO_JP_Gamelauncher\AZUPRO_JP_Gamelauncher.exe"
            ))
        );
        assert_eq!(
            launcher_path_from_display_icon(r"D:\L\azupro_jp_gamelauncher.exe,0"),
            Some(PathBuf::from(r"D:\L\azupro_jp_gamelauncher.exe"))
        );
        assert_eq!(launcher_path_from_display_icon(r"D:\L\uninstall.exe"), None);
    }
}
