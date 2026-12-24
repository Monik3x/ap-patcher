use crate::error::{PatchError, Result};
use crate::hash::{crc32, file_size_and_crc32, md5_hex};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const YOOASSET_MAGIC: u32 = 0x0059_4F4F; // "OOY\0"
pub const YOOASSET_VERSION: &str = "2.3.1";
pub const PIPELINE_RAW: &str = "RawFileBuildPipeline";
pub const PIPELINE_SCRIPTABLE: &str = "ScriptableBuildPipeline";

/// Standard YooAsset package names shipped by Azur Promilia (JP PC).
pub const KNOWN_YOO_PACKAGES: &[&str] = &[
    "raw_base_package",
    "default_package",
    "static_package",
    "raw_streaming_package",
    "raw_nostreaming_package",
];

const BASE38_RADIX: u128 = 38;
const BASE38_LOW_MOD: u128 = 9_065_737_908_494_995_456; // 38^12
const BASE38_ALPHABET: &[u8; 38] = b"\x000123456789abcdefghijklmnopqrstuvwxyz.";

/// Decode a YooAsset base-38 packed `(u_hi, u_lo)` filename/stem pair (`n = u_hi * 38^12 + u_lo`).
/// Returns `None` for zeroed/synthetic records or invalid digits.
pub fn decode_yoo_base38(u_hi: u64, u_lo: u64) -> Option<String> {
    if (u_lo as u128) >= BASE38_LOW_MOD {
        return None;
    }
    let mut n = (u_hi as u128)
        .checked_mul(BASE38_LOW_MOD)?
        .checked_add(u_lo as u128)?;
    if n == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(24);
    while n > 0 {
        let r = (n % BASE38_RADIX) as usize;
        n /= BASE38_RADIX;
        if r == 0 {
            return None;
        }
        out.push(BASE38_ALPHABET[r]);
    }
    out.reverse();
    String::from_utf8(out).ok()
}

/// Encode an ASCII YooAsset filename or stem (`[0-9a-z.]`) into `(u_hi, u_lo)` base-38 words.
pub fn encode_yoo_base38(text: &str) -> Option<(u64, u64)> {
    if text.is_empty() {
        return None;
    }
    let mut n = 0u128;
    for b in text.bytes() {
        let digit = match b {
            b'0'..=b'9' => (b - b'0' + 1) as u128,
            b'a'..=b'z' => (b - b'a' + 11) as u128,
            b'.' => 37u128,
            _ => return None,
        };
        n = n.checked_mul(BASE38_RADIX)?.checked_add(digit)?;
    }
    let u_hi = u64::try_from(n / BASE38_LOW_MOD).ok()?;
    let u_lo = (n % BASE38_LOW_MOD) as u64;
    Some((u_hi, u_lo))
}

#[derive(Debug, Clone)]
pub struct YooAssetEntry {
    pub bundle_id: u32,
    pub path_vstring_id: u32,
    pub extra: [u32; 4],
}

#[derive(Debug, Clone)]
pub struct YooBundleRecord {
    pub file_size: u64,
    pub crc32: u32,
    pub raw_fields: [u8; 56],
    pub pack_file_index: u32,
    pub pack_offset: u32,
}

#[derive(Debug, Clone)]
pub struct YooPackFileRecord {
    pub raw_fields: [u8; 48],
    pub size: u64,
    pub crc32: u32,
}

impl YooPackFileRecord {
    /// Construct a `YooPackFileRecord` whose base-38 filename fields encode `filename` (e.g. `"abc.r"`).
    pub fn with_filename(filename: &str, size: u64, crc: u32) -> Option<Self> {
        let stem = filename.strip_suffix(".r")?;
        let (f_hi, f_lo) = encode_yoo_base38(filename)?;
        let (s_hi, s_lo) = encode_yoo_base38(stem)?;
        let mut raw_fields = [0u8; 48];
        raw_fields[0x00..0x08].copy_from_slice(&f_hi.to_le_bytes());
        raw_fields[0x08..0x10].copy_from_slice(&f_lo.to_le_bytes());
        raw_fields[0x10..0x18].copy_from_slice(&s_hi.to_le_bytes());
        raw_fields[0x18..0x20].copy_from_slice(&s_lo.to_le_bytes());
        raw_fields[0x20..0x28].copy_from_slice(&size.to_le_bytes());
        raw_fields[0x2c..0x30].copy_from_slice(&crc.to_le_bytes());
        Some(Self {
            raw_fields,
            size,
            crc32: crc,
        })
    }

    /// Decode the exact physical `.r` filename stored in `raw_fields[0x00..0x20]`, verified
    /// against both the full-name and stem base-38 fields. Returns `None` for synthetic zeroed
    /// test records or malformed fields.
    pub fn filename(&self) -> Option<String> {
        let f_hi = u64::from_le_bytes(self.raw_fields[0x00..0x08].try_into().ok()?);
        let f_lo = u64::from_le_bytes(self.raw_fields[0x08..0x10].try_into().ok()?);
        let s_hi = u64::from_le_bytes(self.raw_fields[0x10..0x18].try_into().ok()?);
        let s_lo = u64::from_le_bytes(self.raw_fields[0x18..0x20].try_into().ok()?);
        let full = decode_yoo_base38(f_hi, f_lo)?;
        let stem = decode_yoo_base38(s_hi, s_lo)?;
        if full.strip_suffix(".r") == Some(stem.as_str()) && !stem.is_empty() && !stem.contains('.')
        {
            Some(full)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct YooManifest {
    pub version: String,
    pub header_flags: [u8; 11],
    pub pipeline: String,
    pub package_name: String,
    pub package_version: String,
    pub package_note: String,
    pub assets: Vec<YooAssetEntry>,
    pub asset_deps: Vec<u32>,
    pub bundles: Vec<YooBundleRecord>,
    pub bundle_deps: Vec<u32>,
    pub extra_records: Vec<[u8; 16]>,
    pub pack_files: Vec<YooPackFileRecord>,
    pub trailing_bytes: Vec<u8>,
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    fn check_count(&self, count: usize, elem_size: usize, label: &str) -> Result<()> {
        let needed = count
            .checked_mul(elem_size)
            .ok_or_else(|| PatchError::Format(format!("YooAsset {label} count overflow")))?;
        if needed > self.remaining() {
            return Err(PatchError::Format(format!(
                "YooAsset {label} count {count} ({needed} B) exceeds remaining {} B",
                self.remaining()
            )));
        }
        Ok(())
    }
    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.remaining() {
            return Err(PatchError::Format(format!(
                "YooAsset manifest truncated at 0x{:x} (need {n} bytes)",
                self.pos
            )));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn read_u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.read_bytes(2)?.try_into().unwrap()))
    }
    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }
    /// YooAsset 2.3.1 manifest strings use `u16 LE` length prefixes.
    fn read_u16_str(&mut self) -> Result<String> {
        let len = self.read_u16()? as usize;
        let bytes = self.read_bytes(len)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|e| PatchError::Format(format!("invalid UTF-8 in YooAsset manifest: {e}")))
    }
}

fn write_u16_str(out: &mut Vec<u8>, s: &str) -> Result<()> {
    let len = u16::try_from(s.len()).map_err(|_| {
        PatchError::Format(format!("YooAsset string exceeds u16 length: {}", s.len()))
    })?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

impl YooManifest {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let mut c = Cursor::new(bytes);
        let magic = c.read_u32()?;
        if magic != YOOASSET_MAGIC {
            return Err(PatchError::Format(format!(
                "invalid YooAsset manifest magic 0x{magic:08x}"
            )));
        }
        let version = c.read_u16_str()?;
        if version != YOOASSET_VERSION {
            return Err(PatchError::Unsupported(format!(
                "unsupported YooAsset manifest version '{version}'"
            )));
        }
        let mut header_flags = [0u8; 11];
        header_flags.copy_from_slice(c.read_bytes(11)?);
        let pipeline = c.read_u16_str()?;
        let package_name = c.read_u16_str()?;
        let package_version = c.read_u16_str()?;
        let package_note = c.read_u16_str()?;

        let asset_count = c.read_u32()? as usize;
        c.check_count(asset_count, 24, "assets")?;
        let mut assets = Vec::with_capacity(asset_count);
        for _ in 0..asset_count {
            let bundle_id = c.read_u32()?;
            let path_vstring_id = c.read_u32()?;
            let extra = [c.read_u32()?, c.read_u32()?, c.read_u32()?, c.read_u32()?];
            assets.push(YooAssetEntry {
                bundle_id,
                path_vstring_id,
                extra,
            });
        }

        let dep_count = c.read_u32()? as usize;
        c.check_count(dep_count, 4, "asset_deps")?;
        let mut asset_deps = Vec::with_capacity(dep_count);
        for _ in 0..dep_count {
            asset_deps.push(c.read_u32()?);
        }

        let bundle_count = c.read_u32()? as usize;
        c.check_count(bundle_count, 56, "bundles")?;
        let mut bundles = Vec::with_capacity(bundle_count);
        for _ in 0..bundle_count {
            let mut raw = [0u8; 56];
            raw.copy_from_slice(c.read_bytes(56)?);
            let file_size = u64::from_le_bytes(raw[0..8].try_into().unwrap());
            let crc = u32::from_le_bytes(raw[8..12].try_into().unwrap());
            let pack_file_index = u32::from_le_bytes(raw[0x20..0x24].try_into().unwrap());
            let pack_offset = u32::from_le_bytes(raw[0x24..0x28].try_into().unwrap());
            bundles.push(YooBundleRecord {
                file_size,
                crc32: crc,
                raw_fields: raw,
                pack_file_index,
                pack_offset,
            });
        }

        let mut bundle_deps = Vec::new();
        let mut extra_records = Vec::new();
        let mut pack_files = Vec::new();

        if pipeline == PIPELINE_SCRIPTABLE {
            let (bd, ex, pf) = parse_pack_sections(&mut c)?;
            bundle_deps = bd;
            extra_records = ex;
            pack_files = pf;
        } else if pipeline == PIPELINE_RAW {
            // Real JP `RawFileBuildPipeline` manifests store the exact same `bundle_deps`,
            // `extra_records`, and `pack_files` sections at the tail (mapping each bundle's
            // `pack_file_index` to its exact `.r` filename). Keep synthetic raw manifests without
            // pack sections working by keeping unparsed bytes in `trailing_bytes`.
            if c.remaining() >= 12 {
                let mut probe = Cursor {
                    buf: c.buf,
                    pos: c.pos,
                };
                if let Ok((bd, ex, pf)) = parse_pack_sections(&mut probe) {
                    if !pf.is_empty()
                        && bundles
                            .iter()
                            .all(|b| (b.pack_file_index as usize) < pf.len())
                    {
                        bundle_deps = bd;
                        extra_records = ex;
                        pack_files = pf;
                        c.pos = probe.pos;
                    }
                }
            }
        } else {
            return Err(PatchError::Unsupported(format!(
                "unsupported YooAsset pipeline '{pipeline}'"
            )));
        }

        // Parse-time referential integrity invariants: fail fast instead of panicking on direct index.
        for (i, a) in assets.iter().enumerate() {
            if (a.bundle_id as usize) >= bundles.len() {
                return Err(PatchError::Format(format!(
                    "YooAsset asset[{i}] references invalid bundle_id {} (bundles={})",
                    a.bundle_id,
                    bundles.len()
                )));
            }
        }
        if !pack_files.is_empty() {
            for (i, b) in bundles.iter().enumerate() {
                if (b.pack_file_index as usize) >= pack_files.len() {
                    return Err(PatchError::Format(format!(
                        "YooAsset bundle[{i}] references invalid pack_file_index {} (pack_files={})",
                        b.pack_file_index,
                        pack_files.len()
                    )));
                }
            }
        }

        Ok(Self {
            version,
            header_flags,
            pipeline,
            package_name,
            package_version,
            package_note,
            assets,
            asset_deps,
            bundles,
            bundle_deps,
            extra_records,
            pack_files,
            trailing_bytes: bytes[c.pos..].to_vec(),
        })
    }

    pub fn serialize(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        out.extend_from_slice(&YOOASSET_MAGIC.to_le_bytes());
        write_u16_str(&mut out, &self.version)?;
        out.extend_from_slice(&self.header_flags);
        write_u16_str(&mut out, &self.pipeline)?;
        write_u16_str(&mut out, &self.package_name)?;
        write_u16_str(&mut out, &self.package_version)?;
        write_u16_str(&mut out, &self.package_note)?;

        out.extend_from_slice(&(self.assets.len() as u32).to_le_bytes());
        for a in &self.assets {
            out.extend_from_slice(&a.bundle_id.to_le_bytes());
            out.extend_from_slice(&a.path_vstring_id.to_le_bytes());
            for e in &a.extra {
                out.extend_from_slice(&e.to_le_bytes());
            }
        }

        out.extend_from_slice(&(self.asset_deps.len() as u32).to_le_bytes());
        for d in &self.asset_deps {
            out.extend_from_slice(&d.to_le_bytes());
        }

        let emit_pack_sections = self.pipeline == PIPELINE_SCRIPTABLE
            || !self.pack_files.is_empty()
            || !self.bundle_deps.is_empty()
            || !self.extra_records.is_empty();

        out.extend_from_slice(&(self.bundles.len() as u32).to_le_bytes());
        for b in &self.bundles {
            let mut raw = b.raw_fields;
            raw[0..8].copy_from_slice(&b.file_size.to_le_bytes());
            raw[8..12].copy_from_slice(&b.crc32.to_le_bytes());
            if emit_pack_sections {
                raw[0x20..0x24].copy_from_slice(&b.pack_file_index.to_le_bytes());
                raw[0x24..0x28].copy_from_slice(&b.pack_offset.to_le_bytes());
            }
            out.extend_from_slice(&raw);
        }

        if emit_pack_sections {
            out.extend_from_slice(&(self.bundle_deps.len() as u32).to_le_bytes());
            for d in &self.bundle_deps {
                out.extend_from_slice(&d.to_le_bytes());
            }
            out.extend_from_slice(&(self.extra_records.len() as u32).to_le_bytes());
            for ex in &self.extra_records {
                out.extend_from_slice(ex);
            }
            out.extend_from_slice(&(self.pack_files.len() as u32).to_le_bytes());
            for pf in &self.pack_files {
                let mut raw = pf.raw_fields;
                raw[0x20..0x28].copy_from_slice(&pf.size.to_le_bytes());
                raw[0x2c..0x30].copy_from_slice(&pf.crc32.to_le_bytes());
                out.extend_from_slice(&raw);
            }
        }

        out.extend_from_slice(&self.trailing_bytes);
        Ok(out)
    }

    pub fn find_asset_by_vstring_id(&self, vstring_id: u32) -> Option<&YooAssetEntry> {
        self.assets.iter().find(|a| a.path_vstring_id == vstring_id)
    }

    /// Resolve the expected `.r` archive filename for `bundle_id` when `pack_files` is present.
    pub fn expected_archive_filename_for_bundle(&self, bundle_id: usize) -> Option<String> {
        let b = self.bundles.get(bundle_id)?;
        let pf = self.pack_files.get(b.pack_file_index as usize)?;
        pf.filename()
    }

    pub fn update_raw_bundle(&mut self, bundle_id: usize, new_bytes: &[u8]) -> Result<()> {
        let b = self
            .bundles
            .get_mut(bundle_id)
            .ok_or_else(|| PatchError::Format(format!("bundle_id {bundle_id} out of range")))?;
        b.file_size = new_bytes.len() as u64;
        b.crc32 = crc32(new_bytes);
        let p_idx = b.pack_file_index as usize;
        if let Some(pf) = self.pack_files.get_mut(p_idx) {
            if self.pipeline == PIPELINE_RAW {
                pf.size = new_bytes.len() as u64;
                pf.crc32 = b.crc32;
            }
        }
        Ok(())
    }

    pub fn update_pack_file(&mut self, pack_idx: usize, new_bytes: &[u8]) -> Result<()> {
        let pf = self
            .pack_files
            .get_mut(pack_idx)
            .ok_or_else(|| PatchError::Format(format!("pack_file {pack_idx} out of range")))?;
        pf.size = new_bytes.len() as u64;
        pf.crc32 = crc32(new_bytes);
        Ok(())
    }
}

/// Discovered manifest pair on disk (`.bytes` + `.hash`).
#[derive(Debug, Clone)]
pub struct ManifestOnDisk {
    pub package_name: String,
    pub bytes_path: PathBuf,
    pub hash_path: PathBuf,
    pub manifest: YooManifest,
}

/// Non-fatal manifest load error recorded during tolerant package discovery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestLoadError {
    pub bytes_path: PathBuf,
    pub error: String,
}

/// Result of tolerant manifest discovery for a single package.
#[derive(Debug, Clone)]
pub struct PackageManifestDiscovery {
    pub manifests: Vec<ManifestOnDisk>,
    pub errors: Vec<ManifestLoadError>,
}

type PackSections = (Vec<u32>, Vec<[u8; 16]>, Vec<YooPackFileRecord>);

fn parse_pack_sections(c: &mut Cursor<'_>) -> Result<PackSections> {
    let bd_count = c.read_u32()? as usize;
    c.check_count(bd_count, 4, "bundle_deps")?;
    let mut bundle_deps = Vec::with_capacity(bd_count);
    for _ in 0..bd_count {
        bundle_deps.push(c.read_u32()?);
    }
    let ex_count = c.read_u32()? as usize;
    c.check_count(ex_count, 16, "extra_records")?;
    let mut extra_records = Vec::with_capacity(ex_count);
    for _ in 0..ex_count {
        let mut rec = [0u8; 16];
        rec.copy_from_slice(c.read_bytes(16)?);
        extra_records.push(rec);
    }
    let pf_count = c.read_u32()? as usize;
    c.check_count(pf_count, 48, "pack_files")?;
    let mut pack_files = Vec::with_capacity(pf_count);
    for _ in 0..pf_count {
        let mut raw = [0u8; 48];
        raw.copy_from_slice(c.read_bytes(48)?);
        let size = u64::from_le_bytes(raw[0x20..0x28].try_into().unwrap());
        let crc = u32::from_le_bytes(raw[0x2c..0x30].try_into().unwrap());
        pack_files.push(YooPackFileRecord {
            raw_fields: raw,
            size,
            crc32: crc,
        });
    }
    Ok((bundle_deps, extra_records, pack_files))
}

/// Discover and verify manifests for `package_name` without letting one corrupt historical
/// `.bytes`/`.hash` pair hide valid manifests in the same package.
pub fn discover_package_manifests(
    data_dir: &Path,
    package_name: &str,
) -> Result<PackageManifestDiscovery> {
    let search_dirs = [
        data_dir
            .join(".res")
            .join(package_name)
            .join("ManifestFiles"),
        data_dir.join(".res").join(package_name),
        data_dir
            .join("StreamingAssets")
            .join(".res")
            .join(package_name)
            .join("ManifestFiles"),
        data_dir
            .join("StreamingAssets")
            .join(".res")
            .join(package_name),
    ];

    let mut candidates: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in &search_dirs {
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("bytes") {
                let hash_path = path.with_extension("hash");
                if hash_path.is_file() {
                    candidates.push((path, hash_path));
                }
            }
        }
    }

    let mut parsed: Vec<(u64, usize, ManifestOnDisk)> = Vec::with_capacity(candidates.len());
    let mut errors: Vec<ManifestLoadError> = Vec::new();
    for (order, (bytes_path, hash_path)) in candidates.into_iter().enumerate() {
        let load_res = (|| -> Result<YooManifest> {
            let raw = fs::read(&bytes_path)?;
            let expected_md5 = fs::read_to_string(&hash_path)?.trim().to_ascii_lowercase();
            let actual_md5 = md5_hex(&raw);
            if actual_md5 != expected_md5 {
                return Err(PatchError::ChecksumMismatch {
                    target: bytes_path.display().to_string(),
                    expected: expected_md5,
                    actual: actual_md5,
                });
            }
            YooManifest::parse(&raw)
        })();

        match load_res {
            Ok(manifest) => {
                let ver_num = manifest.package_version.parse::<u64>().unwrap_or(0);
                parsed.push((
                    ver_num,
                    order,
                    ManifestOnDisk {
                        package_name: package_name.to_string(),
                        bytes_path,
                        hash_path,
                        manifest,
                    },
                ));
            }
            Err(e) => {
                errors.push(ManifestLoadError {
                    bytes_path,
                    error: e.to_string(),
                });
            }
        }
    }
    parsed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(PackageManifestDiscovery {
        manifests: parsed.into_iter().map(|(_, _, m)| m).collect(),
        errors,
    })
}

/// Locate and verify all manifests for `package_name`, ordered by highest `package_version`
/// first and preferring `.res/<pkg>` over `StreamingAssets` on equal versions.
pub fn list_package_manifests(data_dir: &Path, package_name: &str) -> Result<Vec<ManifestOnDisk>> {
    let discovery = discover_package_manifests(data_dir, package_name)?;
    if !discovery.manifests.is_empty() {
        return Ok(discovery.manifests);
    }
    if let Some(first_err) = discovery.errors.into_iter().next() {
        return Err(PatchError::Format(format!(
            "failed to load manifest '{}': {}",
            first_err.bytes_path.display(),
            first_err.error
        )));
    }
    Err(PatchError::MissingContent(format!(
        "no YooAsset manifest (.bytes + .hash) found for package '{package_name}'"
    )))
}

/// List `.part` temporary download filenames under `.res/<package_name>/TempFiles/` (metadata-only).
pub fn list_temp_part_files(data_dir: &Path, package_name: &str) -> Vec<String> {
    let temp_dir = data_dir.join(".res").join(package_name).join("TempFiles");
    let Ok(entries) = fs::read_dir(&temp_dir) else {
        return Vec::new();
    };
    let mut parts: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("part") {
                p.file_name().map(|n| n.to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    parts.sort();
    parts
}

/// Format `path` relative to `root` with forward slashes (unchanged prefix if outside `root`).
pub(crate) fn rel_posix(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Active package versions, manifest failures, and pending downloads across `KNOWN_YOO_PACKAGES`.
/// Packages without an entry in a map have nothing to report there.
#[derive(Debug, Default)]
pub(crate) struct ObservedPackages {
    pub packages: BTreeMap<String, String>,
    pub manifest_errors: BTreeMap<String, Vec<String>>,
    pub temp_part_files: BTreeMap<String, Vec<String>>,
}

/// Observe every known package. Discovery failures and corrupt candidates are both recorded in
/// `manifest_errors`, and such a package never reports an active version: the unreadable file
/// could be the true current manifest, so an older one must not be promoted.
pub(crate) fn observe_active_packages(game_root: &Path, data_dir: &Path) -> ObservedPackages {
    let mut observed = ObservedPackages::default();
    for &pkg in KNOWN_YOO_PACKAGES {
        let errors = match discover_package_manifests(data_dir, pkg) {
            Ok(disc) => {
                if let (true, Some(active)) = (disc.errors.is_empty(), disc.manifests.first()) {
                    observed
                        .packages
                        .insert(pkg.to_string(), active.manifest.package_version.clone());
                }
                disc.errors
                    .iter()
                    .map(|e| format!("{}: {}", rel_posix(game_root, &e.bytes_path), e.error))
                    .collect()
            }
            Err(e) => vec![e.to_string()],
        };
        if !errors.is_empty() {
            observed.manifest_errors.insert(pkg.to_string(), errors);
        }
        let parts = list_temp_part_files(data_dir, pkg);
        if !parts.is_empty() {
            observed.temp_part_files.insert(pkg.to_string(), parts);
        }
    }
    observed
}

/// Locate the active manifest for `package_name` under `.res/<pkg>/ManifestFiles`, `.res/<pkg>`,
/// or `StreamingAssets/.res/<pkg>`, verifying its `.hash` MD5 checksum.
pub fn load_package_manifest(data_dir: &Path, package_name: &str) -> Result<ManifestOnDisk> {
    list_package_manifests(data_dir, package_name)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            PatchError::MissingContent(format!(
                "no YooAsset manifest (.bytes + .hash) found for package '{package_name}'"
            ))
        })
}

fn find_matching_temp_files(
    data_dir: &Path,
    package_name: &str,
    expected_filename: Option<&str>,
    expected_size: u64,
    expected_crc: u32,
) -> Vec<String> {
    let temp_dir = data_dir.join(".res").join(package_name).join("TempFiles");
    if !temp_dir.is_dir() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    if let Some(name) = expected_filename {
        let direct = temp_dir.join(format!("{name}.part"));
        if direct.is_file() {
            if let Ok((sz, crc)) = file_size_and_crc32(&direct) {
                if sz == expected_size && crc == expected_crc {
                    let label = direct
                        .strip_prefix(data_dir)
                        .unwrap_or(&direct)
                        .to_string_lossy()
                        .replace('\\', "/");
                    matches.push(label);
                    return matches;
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(&temp_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                if meta.len() == expected_size {
                    if let Ok((_, crc)) = file_size_and_crc32(&path) {
                        if crc == expected_crc {
                            let label = path
                                .strip_prefix(data_dir)
                                .unwrap_or(&path)
                                .to_string_lossy()
                                .replace('\\', "/");
                            matches.push(label);
                        }
                    }
                }
            }
        }
    }
    matches
}

/// Locate a `.r` archive file matching `(expected_size, expected_crc32)` inside a package's
/// `BundleFiles` or `StreamingAssets`. When `expected_filename` is known (from the manifest's
/// base-38 pack record), resolves in O(1) and honors YooAsset cache precedence: a corrupt file in
/// `.res/<pkg>/BundleFiles/<name>` fails loudly instead of silently falling through to a clean
/// shipped copy under `StreamingAssets/`.
pub fn locate_archive_file_named(
    data_dir: &Path,
    package_name: &str,
    expected_filename: Option<&str>,
    expected_size: u64,
    expected_crc: u32,
) -> Result<PathBuf> {
    locate_archive_file_impl(
        data_dir,
        package_name,
        expected_filename,
        expected_size,
        expected_crc,
        false,
    )
}

/// Locate the clean shipped `.r` archive under `StreamingAssets/.res/<pkg>/` after the caller
/// has already verified a receipt-owned `originally_absent` cache override under `.res/<pkg>/BundleFiles/`.
pub fn locate_shipped_archive_named(
    data_dir: &Path,
    package_name: &str,
    expected_filename: &str,
    expected_size: u64,
    expected_crc: u32,
) -> Result<PathBuf> {
    locate_archive_file_impl(
        data_dir,
        package_name,
        Some(expected_filename),
        expected_size,
        expected_crc,
        true,
    )
}

fn locate_archive_file_impl(
    data_dir: &Path,
    package_name: &str,
    expected_filename: Option<&str>,
    expected_size: u64,
    expected_crc: u32,
    skip_verified_cache_override: bool,
) -> Result<PathBuf> {
    let cache_dir = data_dir.join(".res").join(package_name).join("BundleFiles");
    let shipped_dirs = [
        data_dir
            .join("StreamingAssets")
            .join(".res")
            .join(package_name),
        data_dir
            .join("StreamingAssets")
            .join(".res")
            .join(package_name)
            .join("BundleFiles"),
    ];

    if let Some(name) = expected_filename {
        if !skip_verified_cache_override {
            let cache_candidate = cache_dir.join(name);
            if cache_candidate.is_file() {
                let (actual_size, actual_crc) = file_size_and_crc32(&cache_candidate)?;
                if actual_size == expected_size && actual_crc == expected_crc {
                    return Ok(cache_candidate);
                }
                let label = cache_candidate
                    .strip_prefix(data_dir)
                    .unwrap_or(&cache_candidate)
                    .to_string_lossy()
                    .replace('\\', "/");
                return Err(PatchError::MissingContent(format!(
                    "cache archive '{label}' does not match active '{package_name}' manifest (expected size={expected_size} crc32=0x{expected_crc:08x}, actual size={actual_size} crc32=0x{actual_crc:08x}). The cache override appears modified or contaminated by an update while patched; run 'ap-patch inspect health' / 'ap-patch repair-cache' or launcher/in-game repair"
                )));
            }
        }

        let mut shipped_mismatch: Option<(String, u64, u32)> = None;
        for dir in &shipped_dirs {
            let cand = dir.join(name);
            if cand.is_file() {
                let (actual_size, actual_crc) = file_size_and_crc32(&cand)?;
                if actual_size == expected_size && actual_crc == expected_crc {
                    return Ok(cand);
                }
                let label = cand
                    .strip_prefix(data_dir)
                    .unwrap_or(&cand)
                    .to_string_lossy()
                    .replace('\\', "/");
                shipped_mismatch = Some((label, actual_size, actual_crc));
            }
        }

        let temp_matches = find_matching_temp_files(
            data_dir,
            package_name,
            Some(name),
            expected_size,
            expected_crc,
        );
        let mut detail = format!(
            "archive '{name}' matching size={expected_size} crc32=0x{expected_crc:08x} not found in package '{package_name}'"
        );
        if !temp_matches.is_empty() {
            detail.push_str(&format!(
                "; found matching incomplete download in TempFiles ({}). Launch the game once or run launcher/in-game repair so YooAsset finishes committing downloads, then retry",
                temp_matches.join(", ")
            ));
        } else if let Some((label, actual_size, actual_crc)) = shipped_mismatch {
            detail.push_str(&format!(
                "; shipped file '{label}' has mismatched content (actual size={actual_size} crc32=0x{actual_crc:08x}). Restore clean JP files or run launcher/in-game repair"
            ));
        }
        return Err(PatchError::MissingContent(detail));
    }

    let search_dirs = [cache_dir, shipped_dirs[0].clone(), shipped_dirs[1].clone()];
    let mut size_mismatches: Vec<(String, u32)> = Vec::new();
    for dir in &search_dirs {
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("r") {
                continue;
            }
            let meta = entry.metadata()?;
            if meta.len() == expected_size {
                let (_, actual) = file_size_and_crc32(&path)?;
                if actual == expected_crc {
                    return Ok(path);
                }
                let label = path
                    .strip_prefix(data_dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                size_mismatches.push((label, actual));
            }
        }
    }

    let temp_matches =
        find_matching_temp_files(data_dir, package_name, None, expected_size, expected_crc);

    let mut detail = format!(
        "archive matching size={expected_size} crc32=0x{expected_crc:08x} not found in package '{package_name}'"
    );
    if !temp_matches.is_empty() {
        detail.push_str(&format!(
            "; found matching incomplete download in TempFiles ({}). Launch the game once or run launcher/in-game repair so YooAsset finishes committing downloads, then retry",
            temp_matches.join(", ")
        ));
    } else if !size_mismatches.is_empty() {
        let preview: Vec<String> = size_mismatches
            .iter()
            .take(3)
            .map(|(p, c)| format!("{p} (actual crc32=0x{c:08x})"))
            .collect();
        detail.push_str(&format!(
            "; found same-size file(s) with different CRC32: {}. The game install appears already modified (e.g. updated while patched or modified by another patcher). Restore clean JP files or run launcher/in-game repair",
            preview.join(", ")
        ));
    }
    Err(PatchError::MissingContent(detail))
}

/// Locate a `.r` archive file matching `(expected_size, expected_crc32)` inside a package's `BundleFiles` or `StreamingAssets`.
#[cfg(test)]
pub fn locate_archive_file(
    data_dir: &Path,
    package_name: &str,
    expected_size: u64,
    expected_crc: u32,
) -> Result<PathBuf> {
    locate_archive_file_named(data_dir, package_name, None, expected_size, expected_crc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_u16_strings_and_invalid_ref_rejection() {
        let raw_m = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            pipeline: PIPELINE_RAW.into(),
            package_name: "raw_base_package".into(),
            package_version: "3273853".into(),
            package_note: String::new(),
            assets: vec![YooAssetEntry {
                bundle_id: 0,
                path_vstring_id: 1,
                extra: [0; 4],
            }],
            asset_deps: vec![],
            bundles: vec![YooBundleRecord {
                file_size: 4096,
                crc32: 0xdead_beef,
                raw_fields: [0u8; 56],
                pack_file_index: 0,
                pack_offset: 0,
            }],
            bundle_deps: vec![],
            extra_records: vec![],
            pack_files: vec![],
            trailing_bytes: vec![],
        };
        let mut bytes = raw_m.serialize().unwrap();
        let tail = [0x04, 0x00, 0x00, 0x00, 0x4a, 0x50, 0x50, 0x43];
        bytes.extend_from_slice(&tail);
        // Verify u16 LE prefix right after 4-byte magic: 0x0005 + "2.3.1"
        assert_eq!(&bytes[4..11], b"\x05\x002.3.1");

        let parsed = YooManifest::parse(&bytes).unwrap();
        assert_eq!(parsed.package_name, "raw_base_package");
        assert_eq!(parsed.bundles[0].crc32, 0xdead_beef);
        assert_eq!(parsed.serialize().unwrap(), bytes);

        // Out-of-range bundle_id must fail at parse time
        let mut bad = raw_m.clone();
        bad.assets[0].bundle_id = 99;
        let bad_bytes = bad.serialize().unwrap();
        assert!(YooManifest::parse(&bad_bytes).is_err());
    }

    #[test]
    fn test_locate_archive_file_reports_tempfiles_part_and_crc_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        let bf_dir = data_dir.join(".res/default_package/BundleFiles");
        let temp_dir = data_dir.join(".res/default_package/TempFiles");
        fs::create_dir_all(&bf_dir).unwrap();
        fs::create_dir_all(&temp_dir).unwrap();

        let expected = b"EXPECTED_CLEAN_PACK_BYTES";
        let expected_crc = crc32(expected);

        // Case 1: Incomplete download sitting in TempFiles/*.part
        let part_path = temp_dir.join("qdfevq5hs3qgubrgdwoyua.r.part");
        fs::write(&part_path, expected).unwrap();
        let err = locate_archive_file(
            data_dir,
            "default_package",
            expected.len() as u64,
            expected_crc,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not found in package 'default_package'"));
        assert!(err.contains("TempFiles"));
        assert!(err.contains("qdfevq5hs3qgubrgdwoyua.r.part"));
        fs::remove_file(&part_path).unwrap();

        // Case 2: Same-size file in BundleFiles with mismatched CRC32 (dirty/updated over patch)
        let dirty = b"MODIFIED_DIRTY_PACK_BYTES";
        assert_eq!(dirty.len(), expected.len());
        let dirty_crc = crc32(dirty);
        assert_ne!(dirty_crc, expected_crc);
        fs::write(bf_dir.join("59ptcpl3vpfm9gglplifq.r"), dirty).unwrap();
        let err = locate_archive_file(
            data_dir,
            "default_package",
            expected.len() as u64,
            expected_crc,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("59ptcpl3vpfm9gglplifq.r"));
        assert!(err.contains(&format!("0x{dirty_crc:08x}")));
        assert!(err.contains("different CRC32"));

        // Case 3: Clean file in BundleFiles succeeds
        let clean_path = bf_dir.join("clean_pack.r");
        fs::write(&clean_path, expected).unwrap();
        let found = locate_archive_file(
            data_dir,
            "default_package",
            expected.len() as u64,
            expected_crc,
        )
        .unwrap();
        assert_eq!(found, clean_path);
    }

    #[test]
    fn test_base38_filename_roundtrip_and_cache_override_precedence() {
        for name in [
            "006iwep27zienxygbz9ziw.r",
            "0hgdzxjlellgtst3q0rva.r",
            "qdfevq5hs3qgubrgdwoyua.r",
        ] {
            let rec = YooPackFileRecord::with_filename(name, 1234, 0x1234_5678).unwrap();
            assert_eq!(rec.filename().as_deref(), Some(name));
        }
        let zeroed = YooPackFileRecord {
            raw_fields: [0u8; 48],
            size: 100,
            crc32: 0,
        };
        assert_eq!(zeroed.filename(), None);

        // PIPELINE_RAW manifest with pack_files parses and round-trips byte-identically.
        let pf =
            YooPackFileRecord::with_filename("er7xoolkavfru9mijeg.r", 16, 0x1122_3344).unwrap();
        let raw_m = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [0; 11],
            pipeline: PIPELINE_RAW.into(),
            package_name: "raw_base_package".into(),
            package_version: "3330236".into(),
            package_note: String::new(),
            assets: vec![YooAssetEntry {
                bundle_id: 0,
                path_vstring_id: 1,
                extra: [0; 4],
            }],
            asset_deps: vec![],
            bundles: vec![YooBundleRecord {
                file_size: 16,
                crc32: 0x1122_3344,
                raw_fields: [0u8; 56],
                pack_file_index: 0,
                pack_offset: 0,
            }],
            bundle_deps: vec![],
            extra_records: vec![[0u8; 16]],
            pack_files: vec![pf],
            trailing_bytes: vec![],
        };
        let ser = raw_m.serialize().unwrap();
        let parsed = YooManifest::parse(&ser).unwrap();
        assert_eq!(parsed.pack_files.len(), 1);
        assert_eq!(
            parsed.expected_archive_filename_for_bundle(0).as_deref(),
            Some("er7xoolkavfru9mijeg.r")
        );
        assert_eq!(parsed.serialize().unwrap(), ser);

        // Cache override precedence: corrupt cache file MUST fail loudly even if a clean copy
        // exists in StreamingAssets under the same name.
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        let cache_dir = data_dir.join(".res/default_package/BundleFiles");
        let shipped_dir = data_dir.join("StreamingAssets/.res/default_package");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&shipped_dir).unwrap();
        let clean = b"CLEAN_SHIPPED_ARCHIVE";
        let corrupt = b"DIRTY_CACHE_OVERRIDE!";
        fs::write(shipped_dir.join("qdfevq5hs3qgubrgdwoyua.r"), clean).unwrap();
        fs::write(cache_dir.join("qdfevq5hs3qgubrgdwoyua.r"), corrupt).unwrap();

        let err = locate_archive_file_named(
            data_dir,
            "default_package",
            Some("qdfevq5hs3qgubrgdwoyua.r"),
            clean.len() as u64,
            crc32(clean),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("cache archive"));
        assert!(err.contains("qdfevq5hs3qgubrgdwoyua.r"));

        // Removing the corrupt cache override lets the clean shipped copy resolve immediately.
        fs::remove_file(cache_dir.join("qdfevq5hs3qgubrgdwoyua.r")).unwrap();
        let ok_path = locate_archive_file_named(
            data_dir,
            "default_package",
            Some("qdfevq5hs3qgubrgdwoyua.r"),
            clean.len() as u64,
            crc32(clean),
        )
        .unwrap();
        assert_eq!(ok_path, shipped_dir.join("qdfevq5hs3qgubrgdwoyua.r"));

        // Tolerant manifest discovery survives one corrupt historical .hash without hiding valid active manifest.
        let mdir = data_dir.join(".res/raw_base_package/ManifestFiles");
        fs::create_dir_all(&mdir).unwrap();
        fs::write(mdir.join("0release_raw_base_package_3330236.bytes"), &ser).unwrap();
        fs::write(
            mdir.join("0release_raw_base_package_3330236.hash"),
            md5_hex(&ser),
        )
        .unwrap();
        fs::write(mdir.join("0release_raw_base_package_3299062.bytes"), b"bad").unwrap();
        fs::write(
            mdir.join("0release_raw_base_package_3299062.hash"),
            "00000000000000000000000000000000",
        )
        .unwrap();
        let disc = discover_package_manifests(data_dir, "raw_base_package").unwrap();
        assert_eq!(disc.manifests.len(), 1);
        assert_eq!(disc.manifests[0].manifest.package_version, "3330236");
        assert_eq!(disc.errors.len(), 1);
    }

    /// Denies directory listing to Everyone until dropped, so `is_dir()` succeeds but
    /// `read_dir()` fails.
    #[cfg(windows)]
    struct DenyListing(PathBuf);

    #[cfg(windows)]
    impl DenyListing {
        fn icacls(dir: &Path, args: &[&str]) -> bool {
            std::process::Command::new("icacls")
                .arg(dir)
                .args(args)
                .output()
                .is_ok_and(|o| o.status.success())
        }

        fn new(dir: &Path) -> Self {
            let guard = Self(dir.to_path_buf());
            assert!(Self::icacls(dir, &["/deny", "*S-1-1-0:(RD)"]));
            guard
        }
    }

    #[cfg(windows)]
    impl Drop for DenyListing {
        fn drop(&mut self) {
            Self::icacls(&self.0, &["/remove:d", "*S-1-1-0"]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_observer_records_unreadable_manifest_dir_as_error() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("AzurPromiliaJP_Data");
        let manifest_dir = data_dir.join(".res/default_package/ManifestFiles");
        fs::create_dir_all(&manifest_dir).unwrap();
        assert!(observe_active_packages(dir.path(), &data_dir)
            .manifest_errors
            .is_empty());

        let _deny = DenyListing::new(&manifest_dir);
        let discovery_error = discover_package_manifests(&data_dir, "default_package")
            .unwrap_err()
            .to_string();

        let observed = observe_active_packages(dir.path(), &data_dir);
        assert_eq!(
            observed.manifest_errors,
            BTreeMap::from([("default_package".to_string(), vec![discovery_error])])
        );
        assert!(observed.packages.is_empty());
    }
}
