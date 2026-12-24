use crate::catalog::{
    BinaryProfile, CatalogEntry, FieldKind, FullTextCameraSpec, GraphicPatch, NewsArticle,
    NewsCatalog, NewsReplacement, OptionalModPatch, PackedCsvAsset, PatchMapping,
    TranslationCatalog, TypedFieldEdit, UiLayoutPatch, UnityObjectPatch,
};
use crate::channel::LoadedDataPack;
use crate::codec::{
    mmap_encrypt_with_key_table, playerprefs_decode, playerprefs_encode, UnityCnCipher,
    CODEPHIL_MAGIC, IL2CPP_METADATA_SANITY, PROTECTED_METADATA_MAGIC,
};
use crate::engine::{ApplyReport, PatchEngine, PatchOptions};
use crate::error::{PatchError, Result};
use crate::hash::{
    crc32, gameplay_context_key, md5_hex, playerprefs_reg_key, sha256_hex, static_ui_catalog_key,
};
use crate::hotfix::{
    KiboHudOptions, HOTFIX_ASSEMBLY, HOTFIX_ASSEMBLY_NAME, HOTFIX_MANIFEST_NAME,
    HOTFIX_MANIFEST_XML, KIBO_HUD_ASSEMBLY, KIBO_HUD_ASSEMBLY_NAME, KIBO_HUD_CONFIG_NAME,
};
use crate::mmap_table::{
    build_lrgb_2col_table, build_lrgb_3col_const_table, build_table_data_bytes, MOB_FLY_PROFILES,
    MOB_GROUND_PROFILES,
};
use crate::serialized::{
    encode_assetbundle_object, encode_text_asset, write_unity_aligned_string, SerializedFile,
    SerializedObject, SerializedType, TypeTreeNode, CLASS_ASSET_BUNDLE, CLASS_MONO_BEHAVIOUR,
    CLASS_TEXTURE2D, CLASS_TEXT_ASSET, SERIALIZED_VERSION_22, TARGET_WIN64,
};
use crate::settings::{read_async_shaders, MemoryPrefsStore, PrefsStore};
use crate::unityfs::{UnityFsBundle, UnityFsNode, FLAG_UNITYCN_MASK};
use crate::vstring::VStringPool;
use crate::yooasset::{
    YooAssetEntry, YooBundleRecord, YooManifest, YooPackFileRecord, PIPELINE_RAW,
    PIPELINE_SCRIPTABLE, YOOASSET_VERSION,
};
use iced_x86::code_asm::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfTestReport {
    pub apply_report: ApplyReport,
    pub reapply_report: ApplyReport,
    pub async_shaders_after_apply: bool,
    pub taa_disabled_and_restored_verified: bool,
    pub files_restored: usize,
    pub byte_exact_restore_verified: bool,
    pub interrupted_recovery_verified: bool,
    pub kibo_hud_verified: bool,
}

/// Build a minimal valid PE32+ DLL containing an x86-64 metadata decoder stub using `div r11d`
/// (`idx = op % block_len`) so ALL 64 schedule rounds run on both full 64-byte blocks and partial
/// tail blocks (executing all 64 schedule rounds on partial tail blocks).
fn build_synthetic_game_assembly() -> (Vec<u8>, [u32; 3]) {
    let start_rva: u32 = 0x1000;
    let mut a = CodeAssembler::new(64).unwrap();
    let mut handler_labels = Vec::with_capacity(64);
    for _ in 0..64 {
        handler_labels.push(a.create_label());
    }
    let mut end_label = a.create_label();

    for (i, label) in handler_labels.iter_mut().enumerate().take(64) {
        a.set_label(label).unwrap();
        // Compute edx = i % r11d so every schedule entry in 0..64 touches a valid tail byte!
        a.xor(edx, edx).unwrap();
        a.mov(eax, i as u32).unwrap();
        a.div(r11d).unwrap();
        a.mov(al, byte_ptr(rbx + (i as i32))).unwrap();
        a.xor(byte_ptr(r10 + rdx), al).unwrap();
        a.jmp(end_label).unwrap();
    }
    a.set_label(&mut end_label).unwrap();
    a.nop().unwrap();

    let code_bytes = a.assemble(start_rva as u64).unwrap();
    let end_rva = start_rva + (code_bytes.len() as u32) - 1;
    let table_rva = (start_rva + code_bytes.len() as u32 + 15) & !15;

    let mut handler_rvas = [0u32; 64];
    let mut decoder = iced_x86::Decoder::with_ip(
        64,
        &code_bytes,
        start_rva as u64,
        iced_x86::DecoderOptions::NONE,
    );
    let mut idx = 0usize;
    let mut step = 0usize;
    while decoder.can_decode() && idx < 64 {
        let insn = decoder.decode();
        if step == 0 {
            handler_rvas[idx] = insn.ip() as u32;
        }
        step += 1;
        if step == 6 {
            idx += 1;
            step = 0;
        }
    }

    let mut text_section = vec![0u8; (table_rva - start_rva) as usize + 256 * 4];
    text_section[..code_bytes.len()].copy_from_slice(&code_bytes);
    let tbl_off = (table_rva - start_rva) as usize;
    for i in 0..256usize {
        let rva = handler_rvas[i & 63];
        text_section[tbl_off + i * 4..tbl_off + i * 4 + 4].copy_from_slice(&rva.to_le_bytes());
    }

    let raw_off: u32 = 0x200;
    let raw_size = ((text_section.len() + 0x1ff) & !0x1ff) as u32;
    let mut pe = vec![0u8; (raw_off + raw_size) as usize];
    pe[0..2].copy_from_slice(b"MZ");
    pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    pe[0x80..0x84].copy_from_slice(b"PE\0\0");
    pe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
    pe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
    pe[0x94..0x96].copy_from_slice(&0xf0u16.to_le_bytes());
    pe[0x98..0x9a].copy_from_slice(&0x020bu16.to_le_bytes());

    let sh = 0x80 + 24 + 0xf0;
    pe[sh..sh + 5].copy_from_slice(b".text");
    pe[sh + 8..sh + 12].copy_from_slice(&(text_section.len() as u32).to_le_bytes());
    pe[sh + 12..sh + 16].copy_from_slice(&start_rva.to_le_bytes());
    pe[sh + 16..sh + 20].copy_from_slice(&raw_size.to_le_bytes());
    pe[sh + 20..sh + 24].copy_from_slice(&raw_off.to_le_bytes());

    pe[raw_off as usize..raw_off as usize + text_section.len()].copy_from_slice(&text_section);
    (pe, [start_rva, end_rva, table_rva])
}

/// Build a valid IL2CPP v31 `global-metadata.dat` using exact native word*4 header offsets,
/// wrapped in `0x1357feda` + `CODEPHIL` with a 17-byte partial tail block and a NON-identity
/// schedule whose late entries (`round_ops[17..64]`, including `round_ops[63]`) mutate valid tail bytes.
fn build_synthetic_protected_metadata(
    mmap_key: &[u8; 32],
    mmap_iv: &[u8; 16],
    bundle_key: &[u8; 16],
    prefs_key: &[u8; 16],
) -> (Vec<u8>, [u32; 2], u32, u32) {
    let mut meta = vec![0u8; 0x100];
    meta[0..4].copy_from_slice(&IL2CPP_METADATA_SANITY.to_le_bytes());
    meta[4..8].copy_from_slice(&31u32.to_le_bytes());

    // stringLiteral (word 2 -> +0x08) and stringLiteralData (word 4 -> +0x10)
    let lit_data_off = meta.len() as u32;
    meta.extend_from_slice(bundle_key);
    let lit_table_off = meta.len() as u32;
    meta.extend_from_slice(&16u32.to_le_bytes());
    meta.extend_from_slice(&0u32.to_le_bytes());
    meta[0x08..0x0c].copy_from_slice(&lit_table_off.to_le_bytes());
    meta[0x0c..0x10].copy_from_slice(&8u32.to_le_bytes());
    meta[0x10..0x14].copy_from_slice(&lit_data_off.to_le_bytes());
    meta[0x14..0x18].copy_from_slice(&16u32.to_le_bytes());

    // fieldDefaultValues (word 0x10 -> +0x40) and fieldDefaultValueData (word 0x12 -> +0x48)
    let def_data_off = meta.len() as u32;
    meta.extend_from_slice(mmap_key);
    meta.extend_from_slice(mmap_iv);
    meta.extend_from_slice(prefs_key);
    meta[0x48..0x4c].copy_from_slice(&def_data_off.to_le_bytes());
    meta[0x4c..0x50].copy_from_slice(&64u32.to_le_bytes());

    let fdv_off = meta.len() as u32;
    for (field_idx, data_idx) in [(10u32, 0u32), (11, 32), (12, 48)] {
        meta.extend_from_slice(&field_idx.to_le_bytes());
        meta.extend_from_slice(&0u32.to_le_bytes());
        meta.extend_from_slice(&data_idx.to_le_bytes());
    }
    meta[0x40..0x44].copy_from_slice(&fdv_off.to_le_bytes());
    meta[0x44..0x48].copy_from_slice(&36u32.to_le_bytes());

    // typeDefinitions (word 0x28 -> +0xa0): 1 entry of 0x58 bytes (byval=7, fieldStart=10)
    let td_off = meta.len() as u32;
    let mut td = [0u8; 0x58];
    td[8..12].copy_from_slice(&7u32.to_le_bytes());
    td[0x20..0x24].copy_from_slice(&10u32.to_le_bytes());
    meta.extend_from_slice(&td);
    meta[0xa0..0xa4].copy_from_slice(&td_off.to_le_bytes());
    meta[0xa4..0xa8].copy_from_slice(&0x58u32.to_le_bytes());

    // fieldRefs (word 0x2e -> +0xb8): 3 entries of 8 bytes (typeIndex=7, fieldOffset=0,1,2)
    let fr_off = meta.len() as u32;
    for field_off in 0u32..3 {
        meta.extend_from_slice(&7u32.to_le_bytes());
        meta.extend_from_slice(&field_off.to_le_bytes());
    }
    meta[0xb8..0xbc].copy_from_slice(&fr_off.to_le_bytes());
    meta[0xbc..0xc0].copy_from_slice(&24u32.to_le_bytes());

    // Ensure payload length % 64 == 17 so the last 17 bytes (which contain part of `fieldRefs`!)
    // MUST undergo all 64 schedule rounds for key extraction to succeed!
    let mut payload = Vec::with_capacity(8 + meta.len() + 64);
    payload.extend_from_slice(CODEPHIL_MAGIC);
    payload.extend_from_slice(&meta);
    let pad_target = payload.len().div_ceil(64) * 64 + 17;
    let pad_len = pad_target - payload.len();
    // Place `fieldRefs` inside the final 17-byte partial tail block so missing any late round
    // corrupts `fieldRefs` directly and breaks key extraction!
    let mut tail_meta = meta.clone();
    if pad_len > 0 {
        // Re-append fieldRefs right at the end inside the 17-byte partial block
        let new_len_before_fr = pad_target - 8 - 24;
        if new_len_before_fr > tail_meta.len() {
            tail_meta.resize(new_len_before_fr, 0);
            let new_fr_off = tail_meta.len() as u32;
            for field_off in 0u32..3 {
                tail_meta.extend_from_slice(&7u32.to_le_bytes());
                tail_meta.extend_from_slice(&field_off.to_le_bytes());
            }
            tail_meta[0xb8..0xbc].copy_from_slice(&new_fr_off.to_le_bytes());
            tail_meta[0xbc..0xc0].copy_from_slice(&24u32.to_le_bytes());
        }
    }
    let mut payload = Vec::with_capacity(8 + tail_meta.len());
    payload.extend_from_slice(CODEPHIL_MAGIC);
    payload.extend_from_slice(&tail_meta);
    assert_eq!(payload.len() % 64, 17);

    let mut table256 = [0u8; 256];
    for (i, b) in table256.iter_mut().enumerate() {
        *b = ((i * 29 + 7) & 0xff) as u8;
    }
    // Reversed schedule: round_ops[63] = 0 mutates byte 0 of the 17-byte tail!
    let mut round_ops = [0u8; 64];
    for (i, b) in round_ops.iter_mut().enumerate() {
        *b = (63 - i) as u8;
    }

    // Apply all 64 rounds (with `op % chunk.len()`) to BOTH full blocks and the 17-byte tail!
    for chunk in payload.chunks_mut(64) {
        let len = chunk.len();
        for &op in &round_ops {
            let h = (op & 63) as usize;
            chunk[h % len] ^= table256[h];
        }
    }

    let mut protected = Vec::with_capacity(0x148 + payload.len());
    protected.extend_from_slice(&PROTECTED_METADATA_MAGIC.to_le_bytes());
    protected.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    protected.extend_from_slice(&table256);
    protected.extend_from_slice(&round_ops);
    protected.extend_from_slice(&payload);

    let tok0 = 0x8000_0001u32;
    let tok1 = (1u32 << 1) | 0x8000_0001;
    let tok2 = (2u32 << 1) | 0x8000_0001;
    (protected, [tok0, tok1], 0u32, tok2)
}

/// Complete clean-room end-to-end synthetic round-trip covering:
/// PE x86 IL2CPP v31 decode (all 64 rounds on a 17-byte partial tail containing `fieldRefs`) ->
/// key extraction -> MMap AES+XOR -> VString absolute-offset hash buckets ->
/// `raw_streaming_package` `table_data.bytes` -> LRGB1001 gameplay (grouped JSON context keys) ->
/// 15-int Mob Distance (+120) -> `resources.assets` startup CSV -> UnityCN UnityFS ->
/// SerializedFile v22 + TypeTree -> AssetBundle.m_Container StaticText -> SDK CSV -> UI Layouts ->
/// multi-mod composition (`no_camera_fade` + `disable_camera_smoothing`, ignoring `scope: "builtin"`) ->
/// BC3 Texture2D -> FullText camera hook (requiring managed helper under LocalLow cache) ->
/// boot.config Async Shaders -> MemoryPrefsStore Disable TAA -> multi-apply baseline preservation ->
/// crash-after-receipt WAL recovery (including leftover lockfile + TAA recovery) -> byte-exact restore!
pub fn run_synthetic_self_test(work_dir: &Path) -> Result<SelfTestReport> {
    let game_root = work_dir.join("SyntheticGame");
    let state_dir = work_dir.join("PatcherState");
    let user_cache_dir = work_dir.join("LocalLowGameCache");
    let data_dir = game_root.join("AzurPromiliaJP_Data");

    fs::create_dir_all(data_dir.join("il2cpp_data").join("Metadata"))?;
    fs::create_dir_all(
        data_dir
            .join(".res")
            .join("raw_base_package")
            .join("BundleFiles"),
    )?;
    fs::create_dir_all(
        data_dir
            .join(".res")
            .join("raw_base_package")
            .join("ManifestFiles"),
    )?;
    fs::create_dir_all(
        data_dir
            .join(".res")
            .join("raw_streaming_package")
            .join("BundleFiles"),
    )?;
    fs::create_dir_all(
        data_dir
            .join(".res")
            .join("raw_streaming_package")
            .join("ManifestFiles"),
    )?;
    fs::create_dir_all(
        data_dir
            .join(".res")
            .join("default_package")
            .join("BundleFiles"),
    )?;
    fs::create_dir_all(
        data_dir
            .join(".res")
            .join("static_package")
            .join("BundleFiles"),
    )?;
    fs::write(data_dir.join("app.info"), "YostarJP\nAzurPromiliaJP\n")?;
    fs::write(
        data_dir.join("boot.config"),
        "gfx-enable-gfx-jobs=1\r\nd3d11-runtime-async-shader=0\r\n",
    )?;

    // 1. Keys + synthetic GameAssembly.dll + protected global-metadata.dat
    let mmap_key = [0x33u8; 32];
    let mmap_iv = [0x77u8; 16];
    let bundle_key = *b"manjuu_aes_key16";
    let prefs_key = *b"yostar_prefs_16!";
    let (asm_bytes, dispatch) = build_synthetic_game_assembly();
    let asm_sha = sha256_hex(&asm_bytes);
    let (prot_meta, codec_refs, bundle_lit, prefs_ref) =
        build_synthetic_protected_metadata(&mmap_key, &mmap_iv, &bundle_key, &prefs_key);

    fs::write(game_root.join("GameAssembly.dll"), &asm_bytes)?;
    fs::write(
        data_dir
            .join("il2cpp_data")
            .join("Metadata")
            .join("global-metadata.dat"),
        &prot_meta,
    )?;

    // 2. VString pool (raw_base_package) + table_data.bytes (raw_streaming_package)
    let pool_asset = "Assets/ResourcesAssets/Config/VString/vstring.bytes";
    let table_asset = "Assets/ResourcesAssets/Config/NewTableMMap/table_data.bytes";
    let static_ui_asset = "Assets/ResourcesLang/jp/UI/StaticText/ui_home.asset";
    let csv_asset = "Assets/ResourcesAssets/UI/StaticPages/updatableBuiltInLangString.csv";
    let ui_prefab_asset = "Assets/ResourcesAssets/UI/CommonModules/Interact/dialog.prefab";
    let cam_prefab_asset = "Assets/ResourcesAssets/Program/Camera/pre_worldVirtualCamera.prefab";
    let tex_asset = "Assets/ResourcesLang/jp/UI/Texture/Achievement/tex_test.png";

    let mut vpool = VStringPool::from_strings(vec![None, Some(pool_asset.into())], 32);
    let table_vid = vpool.intern(table_asset);
    let static_ui_vid = vpool.intern(static_ui_asset);
    let csv_vid = vpool.intern(csv_asset);
    let ui_vid = vpool.intern(ui_prefab_asset);
    let cam_vid = vpool.intern(cam_prefab_asset);
    let tex_vid = vpool.intern(tex_asset);

    let jp_skill_id = vpool.intern("烈風");
    let jp_desc_id = vpool.intern("風の力を解放する");
    let list_int_id = vpool.intern("list<int>");

    let mut mob_rows = Vec::new();
    for (i, title) in MOB_GROUND_PROFILES
        .iter()
        .chain(MOB_FLY_PROFILES.iter())
        .enumerate()
    {
        let tid = vpool.intern(title);
        let base = 50 + (i as i32 % 4) * 25;
        let vals: Vec<String> = (0..15).map(|k| (base + k * 5).to_string()).collect();
        let vid = vpool.intern(&vals.join("|"));
        mob_rows.push((tid, list_int_id, vid));
    }

    let jp_lrgb = build_lrgb_2col_table(&[(1001, jp_skill_id), (1002, jp_desc_id)]);
    let jp_lrgb2 = build_lrgb_2col_table(&[(2001, jp_skill_id)]);
    let const_lrgb = build_lrgb_3col_const_table(&mob_rows);
    let table_plain = build_table_data_bytes(
        &[("game_const", const_lrgb)],
        &[("jp", vec![("lang_skill", jp_lrgb), ("lang_buff", jp_lrgb2)])],
    );
    let pool_plain = vpool.serialize()?;

    let mut kt = [0u8; 4096];
    for (i, b) in kt.iter_mut().enumerate() {
        *b = ((i * 19 + 5) & 0xff) as u8;
    }
    let pool_enc = mmap_encrypt_with_key_table(&pool_plain, &kt, &mmap_key, &mmap_iv)?;
    let table_enc = mmap_encrypt_with_key_table(&table_plain, &kt, &mmap_key, &mmap_iv)?;

    let raw_base_dir = data_dir.join(".res").join("raw_base_package");
    let pool_r = raw_base_dir.join("BundleFiles").join("pool.r");
    fs::write(&pool_r, &pool_enc)?;

    let raw_base_manifest = YooManifest {
        version: YOOASSET_VERSION.into(),
        header_flags: [0; 11],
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
            file_size: pool_enc.len() as u64,
            crc32: crc32(&pool_enc),
            raw_fields: [0; 56],
            pack_file_index: 0,
            pack_offset: 0,
        }],
        bundle_deps: vec![],
        extra_records: vec![],
        pack_files: vec![],
        trailing_bytes: vec![],
    };
    let raw_base_m_bytes = raw_base_manifest.serialize()?;
    let raw_base_m_path = raw_base_dir
        .join("ManifestFiles")
        .join("raw_base_package_3273853.bytes");
    fs::write(&raw_base_m_path, &raw_base_m_bytes)?;
    fs::write(
        raw_base_dir
            .join("ManifestFiles")
            .join("raw_base_package_3273853.hash"),
        md5_hex(&raw_base_m_bytes),
    )?;

    let raw_stream_dir = data_dir.join(".res").join("raw_streaming_package");
    let table_r = raw_stream_dir.join("BundleFiles").join("table.r");
    fs::write(&table_r, &table_enc)?;

    let raw_stream_manifest = YooManifest {
        version: YOOASSET_VERSION.into(),
        header_flags: [0; 11],
        pipeline: PIPELINE_RAW.into(),
        package_name: "raw_streaming_package".into(),
        package_version: "3273853".into(),
        package_note: String::new(),
        assets: vec![YooAssetEntry {
            bundle_id: 0,
            path_vstring_id: table_vid,
            extra: [0; 4],
        }],
        asset_deps: vec![],
        bundles: vec![YooBundleRecord {
            file_size: table_enc.len() as u64,
            crc32: crc32(&table_enc),
            raw_fields: [0; 56],
            pack_file_index: 0,
            pack_offset: 0,
        }],
        bundle_deps: vec![],
        extra_records: vec![],
        pack_files: vec![],
        trailing_bytes: vec![],
    };
    let raw_stream_m_bytes = raw_stream_manifest.serialize()?;
    let raw_stream_m_path = raw_stream_dir
        .join("ManifestFiles")
        .join("raw_streaming_package_3273853.bytes");
    fs::write(&raw_stream_m_path, &raw_stream_m_bytes)?;
    fs::write(
        raw_stream_dir
            .join("ManifestFiles")
            .join("raw_streaming_package_3273853.hash"),
        md5_hex(&raw_stream_m_bytes),
    )?;

    // 2b. Startup `resources.assets` (`builtInLangString` -> `"startup"` table)
    let res_sf = SerializedFile {
        version: SERIALIZED_VERSION_22,
        unity_version: "0.0.0".into(),
        target_platform: TARGET_WIN64,
        enable_type_tree: false,
        types: vec![SerializedType {
            class_id: CLASS_TEXT_ASSET,
            is_stripped: 0,
            script_type_index: -1,
            script_id: None,
            old_type_hash: [0; 16],
            nodes: vec![],
            raw_string_buffer: None,
            type_dependencies: vec![],
        }],
        objects: vec![
            SerializedObject {
                path_id: 5,
                type_index: 0,
                data: encode_text_asset("builtInLangString", "\u{feff}key,jp\nInit_Title,起動中\n"),
            },
            SerializedObject {
                path_id: 6,
                type_index: 0,
                data: encode_text_asset("ja", "\u{feff}/// SDK\r\nInit_Try_again=リトライ\r\n"),
            },
        ],
        trailing_metadata: vec![],
    };
    let resources_assets_path = data_dir.join("resources.assets");
    fs::write(&resources_assets_path, res_sf.serialize())?;

    // 3. Build UnityCN-encrypted UnityFS bundles for default_package
    let cn = UnityCnCipher::build_header(
        &bundle_key,
        [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        [[1, 2, 3, 4], [5, 6, 7, 8], [9, 10, 11, 12], [13, 14, 15, 0]],
        [0x12; 16],
        [0x34; 16],
    )?;

    let mut static_blob = vec![0u8; 28];
    static_blob.extend_from_slice(&1u32.to_le_bytes());
    write_unity_aligned_string(&mut static_blob, "2F7A37CE");
    write_unity_aligned_string(&mut static_blob, "編成");
    let static_ab =
        encode_assetbundle_object("ui_home", &[(&static_ui_asset.to_ascii_lowercase(), 10)]);
    let static_sf = SerializedFile {
        version: SERIALIZED_VERSION_22,
        unity_version: "0.0.0".into(),
        target_platform: TARGET_WIN64,
        enable_type_tree: true,
        types: vec![
            SerializedType {
                class_id: CLASS_ASSET_BUNDLE,
                is_stripped: 0,
                script_type_index: -1,
                script_id: None,
                old_type_hash: [0; 16],
                nodes: vec![],
                raw_string_buffer: None,
                type_dependencies: vec![],
            },
            SerializedType {
                class_id: CLASS_MONO_BEHAVIOUR,
                is_stripped: 0,
                script_type_index: 0,
                script_id: Some([0xaa; 16]),
                old_type_hash: [0; 16],
                nodes: vec![],
                raw_string_buffer: None,
                type_dependencies: vec![],
            },
        ],
        objects: vec![
            SerializedObject {
                path_id: 1,
                type_index: 0,
                data: static_ab,
            },
            SerializedObject {
                path_id: 10,
                type_index: 1,
                data: static_blob,
            },
        ],
        trailing_metadata: vec![],
    };
    let static_bundle = make_unitycn_bundle(&cn, "CAB-static", static_sf.serialize())?;

    let mut ui_obj_data = Vec::new();
    ui_obj_data.push(0u8);
    ui_obj_data.extend_from_slice(&[0u8; 3]);
    ui_obj_data.extend_from_slice(&0.0f32.to_le_bytes());
    let ui_orig_sha = sha256_hex(&ui_obj_data);
    let ui_sf = SerializedFile {
        version: SERIALIZED_VERSION_22,
        unity_version: "0.0.0".into(),
        target_platform: TARGET_WIN64,
        enable_type_tree: true,
        types: vec![SerializedType {
            class_id: CLASS_MONO_BEHAVIOUR,
            is_stripped: 0,
            script_type_index: 0,
            script_id: Some([0xbb; 16]),
            old_type_hash: [0; 16],
            nodes: vec![
                TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0),
                TypeTreeNode::synthetic(1, "bool", "m_enableAutoSizing", 1, 0x4000),
                TypeTreeNode::synthetic(1, "float", "m_fontSizeMax", 4, 0),
            ],
            raw_string_buffer: None,
            type_dependencies: vec![],
        }],
        objects: vec![SerializedObject {
            path_id: 20,
            type_index: 0,
            data: ui_obj_data,
        }],
        trailing_metadata: vec![],
    };
    let ui_bundle = make_unitycn_bundle(&cn, "CAB-ui", ui_sf.serialize())?;

    let mut cam_mod_data = Vec::new();
    cam_mod_data.extend_from_slice(&(-38.0f32).to_le_bytes());
    cam_mod_data.extend_from_slice(&0.25f32.to_le_bytes());
    let cam_mod_sha = sha256_hex(&cam_mod_data);

    let cam_script_id = [0xeau8; 16];
    let cam_hook_data = 0u32.to_le_bytes().to_vec();
    let cam_hook_sha = sha256_hex(&cam_hook_data);

    let cam_sf = SerializedFile {
        version: SERIALIZED_VERSION_22,
        unity_version: "0.0.0".into(),
        target_platform: TARGET_WIN64,
        enable_type_tree: true,
        types: vec![
            SerializedType {
                class_id: CLASS_MONO_BEHAVIOUR,
                is_stripped: 0,
                script_type_index: 0,
                script_id: Some([0xcc; 16]),
                old_type_hash: [0; 16],
                nodes: vec![
                    TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0),
                    TypeTreeNode::synthetic(1, "float", "void_start_angle", 4, 0),
                    TypeTreeNode::synthetic(1, "float", "m_AccelTime", 4, 0),
                ],
                raw_string_buffer: None,
                type_dependencies: vec![],
            },
            SerializedType {
                class_id: CLASS_MONO_BEHAVIOUR,
                is_stripped: 0,
                script_type_index: 1,
                script_id: Some(cam_script_id),
                old_type_hash: [0; 16],
                nodes: vec![
                    TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0),
                    TypeTreeNode::synthetic(1, "TransitionParams", "m_Transitions", -1, 0),
                    TypeTreeNode::synthetic(2, "int", "m_OnCameraLive", 4, 0),
                ],
                raw_string_buffer: None,
                type_dependencies: vec![],
            },
        ],
        objects: vec![
            SerializedObject {
                path_id: 30,
                type_index: 0,
                data: cam_mod_data,
            },
            SerializedObject {
                path_id: 31,
                type_index: 1,
                data: cam_hook_data,
            },
        ],
        trailing_metadata: vec![],
    };
    let cam_bundle = make_unitycn_bundle(&cn, "CAB-cam", cam_sf.serialize())?;

    let orig_bc3 = [0x11u8; 16];
    let patched_bc3 = [0xeeu8; 16];
    let mut tex_obj_data = Vec::new();
    tex_obj_data.extend_from_slice(&4u32.to_le_bytes());
    tex_obj_data.extend_from_slice(&4u32.to_le_bytes());
    tex_obj_data.extend_from_slice(&(orig_bc3.len() as u32).to_le_bytes());
    tex_obj_data.extend_from_slice(&orig_bc3);
    let tex_obj_sha = sha256_hex(&tex_obj_data);
    let tex_sf = SerializedFile {
        version: SERIALIZED_VERSION_22,
        unity_version: "0.0.0".into(),
        target_platform: TARGET_WIN64,
        enable_type_tree: true,
        types: vec![SerializedType {
            class_id: CLASS_TEXTURE2D,
            is_stripped: 0,
            script_type_index: -1,
            script_id: None,
            old_type_hash: [0; 16],
            nodes: vec![
                TypeTreeNode::synthetic(0, "Texture2D", "Base", -1, 0),
                TypeTreeNode::synthetic(1, "int", "m_Width", 4, 0),
                TypeTreeNode::synthetic(1, "int", "m_Height", 4, 0),
                TypeTreeNode::synthetic(1, "TypelessData", "image data", -1, 0),
                TypeTreeNode::synthetic(2, "Array", "Array", -1, 0),
                TypeTreeNode::synthetic(3, "int", "size", 4, 0),
                TypeTreeNode::synthetic(3, "UInt8", "data", 1, 0),
            ],
            raw_string_buffer: None,
            type_dependencies: vec![],
        }],
        objects: vec![SerializedObject {
            path_id: 40,
            type_index: 0,
            data: tex_obj_data,
        }],
        trailing_metadata: vec![],
    };
    let tex_bundle = make_unitycn_bundle(&cn, "CAB-tex", tex_sf.serialize())?;

    let mut def_pack = Vec::new();
    let off0 = def_pack.len() as u32;
    def_pack.extend_from_slice(&static_bundle);
    let off1 = def_pack.len() as u32;
    def_pack.extend_from_slice(&ui_bundle);
    let off2 = def_pack.len() as u32;
    def_pack.extend_from_slice(&cam_bundle);
    let off3 = def_pack.len() as u32;
    def_pack.extend_from_slice(&tex_bundle);

    let def_dir = data_dir.join(".res").join("default_package");
    let def_pack_path = def_dir.join("BundleFiles").join("default_pack0.r");
    fs::write(&def_pack_path, &def_pack)?;

    let def_manifest = YooManifest {
        version: YOOASSET_VERSION.into(),
        header_flags: [0; 11],
        pipeline: PIPELINE_SCRIPTABLE.into(),
        package_name: "default_package".into(),
        package_version: "3273853".into(),
        package_note: String::new(),
        assets: vec![
            YooAssetEntry {
                bundle_id: 0,
                path_vstring_id: static_ui_vid,
                extra: [0; 4],
            },
            YooAssetEntry {
                bundle_id: 1,
                path_vstring_id: ui_vid,
                extra: [0; 4],
            },
            YooAssetEntry {
                bundle_id: 2,
                path_vstring_id: cam_vid,
                extra: [0; 4],
            },
            YooAssetEntry {
                bundle_id: 3,
                path_vstring_id: tex_vid,
                extra: [0; 4],
            },
        ],
        asset_deps: vec![],
        bundles: vec![
            packed_bundle_rec(&static_bundle, 0, off0),
            packed_bundle_rec(&ui_bundle, 0, off1),
            packed_bundle_rec(&cam_bundle, 0, off2),
            packed_bundle_rec(&tex_bundle, 0, off3),
        ],
        bundle_deps: vec![],
        extra_records: vec![],
        pack_files: vec![YooPackFileRecord {
            raw_fields: [0; 48],
            size: def_pack.len() as u64,
            crc32: crc32(&def_pack),
        }],
        trailing_bytes: vec![],
    };
    let def_m_bytes = def_manifest.serialize()?;
    fs::write(def_dir.join("default_package_3273853.bytes"), &def_m_bytes)?;
    fs::write(
        def_dir.join("default_package_3273853.hash"),
        md5_hex(&def_m_bytes),
    )?;

    // 4. Build static_package (SDK CSV TextAsset)
    let csv_sf = SerializedFile {
        version: SERIALIZED_VERSION_22,
        unity_version: "0.0.0".into(),
        target_platform: TARGET_WIN64,
        enable_type_tree: false,
        types: vec![SerializedType {
            class_id: CLASS_TEXT_ASSET,
            is_stripped: 0,
            script_type_index: -1,
            script_id: None,
            old_type_hash: [0; 16],
            nodes: vec![],
            raw_string_buffer: None,
            type_dependencies: vec![],
        }],
        objects: vec![
            SerializedObject {
                path_id: 49,
                type_index: 0,
                data: encode_text_asset("unrelated", "{\"format\":\"json\"}"),
            },
            SerializedObject {
                path_id: 50,
                type_index: 0,
                data: encode_text_asset(
                    "updatableBuiltInLangString",
                    "key,jp\nInit_Title,起動中\nInit_Try_again,リトライ\n",
                ),
            },
        ],
        trailing_metadata: vec![],
    };
    let csv_bundle = make_unitycn_bundle(&cn, "CAB-csv", csv_sf.serialize())?;
    let stat_dir = data_dir.join(".res").join("static_package");
    let stat_pack_path = stat_dir.join("BundleFiles").join("static_pack0.r");
    fs::write(&stat_pack_path, &csv_bundle)?;
    let stat_manifest = YooManifest {
        version: YOOASSET_VERSION.into(),
        header_flags: [0; 11],
        pipeline: PIPELINE_SCRIPTABLE.into(),
        package_name: "static_package".into(),
        package_version: "3075915".into(),
        package_note: String::new(),
        assets: vec![YooAssetEntry {
            bundle_id: 0,
            path_vstring_id: csv_vid,
            extra: [0; 4],
        }],
        asset_deps: vec![],
        bundles: vec![packed_bundle_rec(&csv_bundle, 0, 0)],
        bundle_deps: vec![],
        extra_records: vec![],
        pack_files: vec![YooPackFileRecord {
            raw_fields: [0; 48],
            size: csv_bundle.len() as u64,
            crc32: crc32(&csv_bundle),
        }],
        trailing_bytes: vec![],
    };
    let stat_m_bytes = stat_manifest.serialize()?;
    fs::write(stat_dir.join("static_package_3075915.bytes"), &stat_m_bytes)?;
    fs::write(
        stat_dir.join("static_package_3075915.hash"),
        md5_hex(&stat_m_bytes),
    )?;

    let tracked_paths = [
        pool_r.clone(),
        table_r.clone(),
        resources_assets_path.clone(),
        data_dir.join("boot.config"),
        def_pack_path.clone(),
        stat_pack_path.clone(),
        raw_base_m_path.clone(),
        raw_stream_m_path.clone(),
        def_dir.join("default_package_3273853.bytes"),
        stat_dir.join("static_package_3075915.bytes"),
    ];
    let orig_shas: Vec<String> = tracked_paths
        .iter()
        .map(|p| sha256_hex(&fs::read(p).unwrap()))
        .collect();
    let orig_res_len = fs::metadata(&resources_assets_path)?.len();
    let orig_boot_len = fs::metadata(data_dir.join("boot.config"))?.len();
    let orig_stat_pack_len = fs::metadata(&stat_pack_path)?.len();

    // 5. Build synthetic LoadedDataPack matching exact native formats
    let skill_ctx_key = gameplay_context_key(
        "烈風",
        &[
            ("lang_buff".to_string(), "2001".to_string()),
            ("lang_skill".to_string(), "1001".to_string()),
        ],
    );
    let desc_ctx_key = gameplay_context_key(
        "風の力を解放する",
        &[("lang_skill".to_string(), "1002".to_string())],
    );

    let catalog = TranslationCatalog {
        schema: 1,
        language: "en".into(),
        source_locale: "jp".into(),
        policy: "synthetic-test".into(),
        minimum_engine: 1,
        required_capabilities: vec![
            "declarative-mapping-v1".into(),
            "mmap-jp-v1".into(),
            "source-context-sha256".into(),
            "unity-graphics-bc3-v1".into(),
            "unity-packed-csv-jp-v1".into(),
            "unity-packed-static-ui-v1".into(),
        ],
        entries: vec![
            CatalogEntry {
                table: "gameplay".into(),
                key: skill_ctx_key,
                source_sha256: sha256_hex("烈風".as_bytes()),
                en: "Gale".into(),
                display_en: None,
            },
            CatalogEntry {
                table: "gameplay".into(),
                key: desc_ctx_key,
                source_sha256: sha256_hex("風の力を解放する".as_bytes()),
                en: "Unleash the power of wind".into(),
                display_en: None,
            },
            CatalogEntry {
                table: "static_ui".into(),
                key: static_ui_catalog_key(static_ui_asset, "2F7A37CE"),
                source_sha256: sha256_hex("編成".as_bytes()),
                en: "Party Setup".into(),
                display_en: None,
            },
            CatalogEntry {
                table: "sdk".into(),
                key: "Init_Try_again".into(),
                source_sha256: sha256_hex("リトライ".as_bytes()),
                en: "Retry".into(),
                display_en: None,
            },
            CatalogEntry {
                table: "startup".into(),
                key: "Init_Title".into(),
                source_sha256: sha256_hex("起動中".as_bytes()),
                en: "Launching".into(),
                display_en: None,
            },
        ],
        graphics: vec![GraphicPatch {
            asset: tex_asset.into(),
            package: "default_package".into(),
            path_id: 40,
            width: 4,
            height: 4,
            source_sha256: tex_obj_sha,
            source_data_sha256: sha256_hex(&orig_bc3),
            data_hex: hex::encode(patched_bc3),
            reviewed: None,
            bindings: vec![],
        }],
        metadata: None,
        normalization: None,
    };

    let mapping = PatchMapping {
        schema: 1,
        revision: "synthetic-20261201".into(),
        layouts: BTreeMap::from([
            ("manifest".into(), "yooasset-2.3.1-raw".into()),
            ("pool".into(), "vstring-absolute-v1".into()),
            ("table".into(), "LRGB1001-qI".into()),
        ]),
        pool_asset: pool_asset.into(),
        table_asset: table_asset.into(),
        pool_self_id: 1,
        static_ui_prefixes: vec!["Assets/ResourcesLang/jp/UI/StaticText/".into()],
        packed_csv_assets: vec![PackedCsvAsset {
            asset: csv_asset.into(),
            package: "static_package".into(),
        }],
        ui_layouts: vec![UiLayoutPatch {
            asset: ui_prefab_asset.into(),
            package: "default_package".into(),
            bindings: vec![],
            objects: vec![UnityObjectPatch {
                class_id: CLASS_MONO_BEHAVIOUR,
                path_id: 20,
                source_sha256: ui_orig_sha,
                fields: vec![
                    TypedFieldEdit {
                        path: "m_enableAutoSizing".into(),
                        kind: FieldKind::Bool,
                        before: serde_json::json!(0),
                        after: serde_json::json!(1),
                    },
                    TypedFieldEdit {
                        path: "m_fontSizeMax".into(),
                        kind: FieldKind::Float,
                        before: serde_json::json!(0.0),
                        after: serde_json::json!(22.0),
                    },
                ],
            }],
        }],
        optional_mods: vec![
            OptionalModPatch {
                feature: "no_camera_fade".into(),
                asset: cam_prefab_asset.into(),
                package: "default_package".into(),
                scope: Some("current".into()),
                objects: vec![UnityObjectPatch {
                    class_id: CLASS_MONO_BEHAVIOUR,
                    path_id: 30,
                    source_sha256: cam_mod_sha.clone(),
                    fields: vec![TypedFieldEdit {
                        path: "void_start_angle".into(),
                        kind: FieldKind::Float,
                        before: serde_json::json!(-38.0),
                        after: serde_json::json!(-91.0),
                    }],
                }],
            },
            OptionalModPatch {
                feature: "no_camera_fade".into(),
                asset: cam_prefab_asset.into(),
                package: "default_package".into(),
                scope: Some("builtin".into()),
                objects: vec![UnityObjectPatch {
                    class_id: CLASS_MONO_BEHAVIOUR,
                    path_id: 30,
                    source_sha256: cam_mod_sha.clone(),
                    fields: vec![TypedFieldEdit {
                        path: "void_start_angle".into(),
                        kind: FieldKind::Float,
                        before: serde_json::json!(-38.0),
                        after: serde_json::json!(-99.0),
                    }],
                }],
            },
            OptionalModPatch {
                feature: "disable_camera_smoothing".into(),
                asset: cam_prefab_asset.into(),
                package: "default_package".into(),
                scope: Some("current".into()),
                objects: vec![UnityObjectPatch {
                    class_id: CLASS_MONO_BEHAVIOUR,
                    path_id: 30,
                    source_sha256: cam_mod_sha,
                    fields: vec![TypedFieldEdit {
                        path: "m_AccelTime".into(),
                        kind: FieldKind::Float,
                        before: serde_json::json!(0.25),
                        after: serde_json::json!(0.0),
                    }],
                }],
            },
        ],
        full_text_camera: Some(FullTextCameraSpec {
            schema: 1,
            package: "default_package".into(),
            assets: vec![cam_prefab_asset.into()],
            native_sha256: asm_sha.clone(),
            script_id: hex::encode(cam_script_id),
            component_sha256: vec![cam_hook_sha],
            event: "m_Transitions.m_OnCameraLive".into(),
        }),
        profiles: vec![BinaryProfile {
            assembly_sha256: asm_sha,
            dispatch,
            codec_field_references: codec_refs,
            bundle_key_literal: bundle_lit,
            prefs_key_reference: prefs_ref,
        }],
    };

    let pack = LoadedDataPack {
        catalog,
        mapping,
        news: Some(NewsCatalog {
            schema: 1,
            articles: vec![NewsArticle {
                url: "https://example.invalid/news.html".into(),
                source_sha256: sha256_hex(b"<p>test</p>"),
                source_size: 11,
                replacements: vec![NewsReplacement {
                    start: 3,
                    end: 7,
                    sha256: sha256_hex(b"test"),
                    en: "ok".into(),
                }],
            }],
        }),
        zip_sha256: "synthetic".into(),
        catalog_gz_sha256: "synthetic_cat".into(),
        mapping_sha256: "synthetic_map".into(),
        news_sha256: None,
    };

    let mut prefs = MemoryPrefsStore::default();
    let mut uid_bin = playerprefs_encode("987654321", &prefs_key).into_bytes();
    uid_bin.push(0);
    prefs.set_binary(&playerprefs_reg_key("lastUid"), &uid_bin)?;
    let key_36 = playerprefs_reg_key("setting_987654321_36");
    let key_42 = playerprefs_reg_key("setting_987654321_42");
    let mut orig_36 = playerprefs_encode("0", &prefs_key).into_bytes();
    orig_36.push(0);
    prefs.set_binary(&key_36, &orig_36)?;

    let engine = PatchEngine::new(&game_root, &state_dir).with_user_cache_dir(&user_cache_dir);

    // 5b. Negative guard checks: unknown mod feature AND full_text without managed helper MUST fail!
    let bad_mod_opts = PatchOptions {
        optional_features: vec!["nonexistent_mod".into()],
        ..PatchOptions::default()
    };
    assert!(engine
        .apply_with_prefs_overlay_and_progress(&pack, None, &bad_mod_opts, Some(&mut prefs), |_| {})
        .is_err());

    let missing_helper_opts = PatchOptions {
        enable_full_text: true,
        ..PatchOptions::default()
    };
    assert!(engine
        .apply_with_prefs_overlay_and_progress(
            &pack,
            None,
            &missing_helper_opts,
            Some(&mut prefs),
            |_| {}
        )
        .is_err());

    // Place synthetic managed HybridCLR helper files under LocalLow cache so camera hook can proceed.
    let hotfix_dir = user_cache_dir
        .join("CodeRes")
        .join("HybridCLR")
        .join("HotfixDlls");
    fs::create_dir_all(&hotfix_dir)?;
    fs::write(hotfix_dir.join("Assembly-CSharp.dll"), b"SYNTHETIC_DLL")?;
    fs::write(hotfix_dir.join("hotfix_manifest.xml"), b"<manifest/>")?;

    // 6. Execute full Apply 1 with ALL features enabled!
    let opts1 = PatchOptions {
        enable_ui_layouts: true,
        enable_graphics: true,
        enable_full_text: true,
        enable_news_cache: false,
        async_shaders: true,
        disable_taa: true,
        mob_distance_increase: Some(120),
        optional_features: vec!["no_camera_fade".into(), "disable_camera_smoothing".into()],
        kibo_hud: KiboHudOptions::default(),
    };
    let apply_report = engine.apply_with_prefs_overlay_and_progress(
        &pack,
        None,
        &opts1,
        Some(&mut prefs),
        |_| {},
    )?;
    let async_shaders_after_apply = read_async_shaders(&data_dir.join("boot.config"))?;

    // Launcher-checked files must preserve exact byte sizes; raw and in-place manifests stay untouched.
    assert_eq!(fs::metadata(&resources_assets_path)?.len(), orig_res_len);
    assert_eq!(
        fs::metadata(data_dir.join("boot.config"))?.len(),
        orig_boot_len
    );
    assert_eq!(fs::metadata(&stat_pack_path)?.len(), orig_stat_pack_len);
    assert_eq!(sha256_hex(&fs::read(&raw_base_m_path)?), orig_shas[6]);
    assert_eq!(sha256_hex(&fs::read(&raw_stream_m_path)?), orig_shas[7]);
    assert_eq!(
        sha256_hex(&fs::read(stat_dir.join("static_package_3075915.bytes"))?),
        orig_shas[9]
    );

    assert_eq!(apply_report.gameplay_replaced, 3);
    assert_eq!(apply_report.static_ui_replaced, 1);
    assert_eq!(apply_report.startup_replaced, 1);
    assert_eq!(apply_report.csv_replaced, 2);
    assert_eq!(apply_report.sdk_replaced, 1);
    assert_eq!(apply_report.ui_layout_fields_patched, 2);
    assert_eq!(apply_report.optional_mod_fields_patched, 2);
    assert_eq!(apply_report.graphics_replaced, 1);
    assert!(apply_report.full_text_hooked);
    assert_eq!(apply_report.mob_distance_value, Some(265));
    assert!(apply_report.taa_disabled);
    assert!(async_shaders_after_apply);

    let r1 = engine.tx().load_receipt()?.unwrap();
    assert!(r1.mods.contains(&"full_text_camera_hook".to_string()));
    assert!(r1.mods.contains(&"no_camera_fade".to_string()));
    assert!(r1.mods.contains(&"disable_camera_smoothing".to_string()));

    let v36 = prefs.get_binary(&key_36)?.unwrap();
    let v42 = prefs.get_binary(&key_42)?.unwrap();
    assert_eq!(
        playerprefs_decode(&String::from_utf8(v36).unwrap(), &prefs_key)?,
        "1"
    );
    assert_eq!(
        playerprefs_decode(&String::from_utf8(v42).unwrap(), &prefs_key)?,
        "1"
    );

    // 7. Re-apply with reduced options (baseline preservation + TAA untoggle)
    let opts2 = PatchOptions {
        enable_ui_layouts: true,
        enable_graphics: false,
        enable_full_text: false,
        enable_news_cache: false,
        async_shaders: false,
        disable_taa: false,
        mob_distance_increase: None,
        optional_features: vec!["no_camera_fade".into()],
        kibo_hud: KiboHudOptions::default(),
    };
    let reapply_report = engine.apply_with_prefs_overlay_and_progress(
        &pack,
        None,
        &opts2,
        Some(&mut prefs),
        |_| {},
    )?;
    assert_eq!(reapply_report.optional_mod_fields_patched, 1);
    assert!(!reapply_report.full_text_hooked);
    assert!(!reapply_report.taa_disabled);

    let taa_disabled_and_restored_verified =
        prefs.get_binary(&key_36)? == Some(orig_36.clone()) && prefs.get_binary(&key_42)?.is_none();
    assert!(taa_disabled_and_restored_verified);

    // 8. Full Restore -> byte-exact equality with ORIGINAL pre-Apply-1 baselines!
    let files_restored = engine.restore_with_prefs(Some(&mut prefs))?;
    let restored_shas: Vec<String> = tracked_paths
        .iter()
        .map(|p| sha256_hex(&fs::read(p).unwrap()))
        .collect();
    let byte_exact_restore_verified = orig_shas == restored_shas;
    assert!(byte_exact_restore_verified);
    assert!(!read_async_shaders(&data_dir.join("boot.config"))?);

    // 9. Apply again, simulate crash with leftover journal + receipt + lockfile, and verify recover!
    let _ = engine.apply_with_prefs_overlay_and_progress(
        &pack,
        None,
        &opts1,
        Some(&mut prefs),
        |_| {},
    )?;
    let receipt = engine.tx().load_receipt()?.unwrap();
    let fake_journal = crate::tx::TransactionJournal {
        schema: 1,
        started_at: "2026-12-01T00:00:00Z".into(),
        stage: "applying".into(),
        prev_async_shaders: Some(receipt.prev_async_shaders),
        taa_backup: receipt.taa_backup.clone(),
        prior_taa_backup: None,
        hotfix_backup: None,
        files: receipt.files,
    };
    fs::write(
        engine.tx().journal_path(),
        serde_json::to_vec_pretty(&fake_journal)?,
    )?;
    assert!(engine.tx().has_interrupted_transaction());
    let recovered = engine.recover_with_prefs(Some(&mut prefs))?;
    let post_recover_shas: Vec<String> = tracked_paths
        .iter()
        .map(|p| sha256_hex(&fs::read(p).unwrap()))
        .collect();
    let interrupted_recovery_verified = recovered > 0
        && orig_shas == post_recover_shas
        && engine.tx().load_receipt()?.is_none()
        && prefs.get_binary(&key_36)? == Some(orig_36)
        && prefs.get_binary(&key_42)?.is_none()
        && !read_async_shaders(&data_dir.join("boot.config"))?;
    assert!(interrupted_recovery_verified);

    // 10. Kibo HUD deployment next to the user's own helper files, and again without any.
    let stock_files: Vec<(&Path, Vec<u8>)> = tracked_paths
        .iter()
        .map(|p| Ok((p.as_path(), fs::read(p)?)))
        .collect::<Result<_>>()?;
    verify_kibo_hud_cycle(&engine, &pack, &hotfix_dir, &def_pack_path, &stock_files)?;
    fs::remove_dir_all(user_cache_dir.join("CodeRes"))?;
    verify_kibo_hud_cycle(&engine, &pack, &hotfix_dir, &def_pack_path, &stock_files)?;
    let kibo_hud_verified = !user_cache_dir.join("CodeRes").exists();
    assert!(kibo_hud_verified);

    Ok(SelfTestReport {
        apply_report,
        reapply_report,
        async_shaders_after_apply,
        taa_disabled_and_restored_verified,
        files_restored,
        byte_exact_restore_verified,
        interrupted_recovery_verified,
        kibo_hud_verified,
    })
}

/// Apply, reconfigure, disable, restore, and recover the Kibo HUD mods, ending with the game files
/// and `hotfix_dir` exactly as they were.
fn verify_kibo_hud_cycle(
    engine: &PatchEngine,
    pack: &LoadedDataPack,
    hotfix_dir: &Path,
    camera_pack: &Path,
    stock_files: &[(&Path, Vec<u8>)],
) -> Result<()> {
    let read_hotfix = || {
        [
            HOTFIX_ASSEMBLY_NAME,
            KIBO_HUD_ASSEMBLY_NAME,
            HOTFIX_MANIFEST_NAME,
            KIBO_HUD_CONFIG_NAME,
        ]
        .map(|name| fs::read(hotfix_dir.join(name)).ok())
    };
    let original_hotfix = read_hotfix();
    let user_has_helper = original_hotfix[0].is_some();
    let assert_stock = || {
        for (path, bytes) in stock_files {
            assert!(
                fs::read(path).unwrap() == *bytes,
                "{} not stock",
                path.display()
            );
        }
        assert_eq!(read_hotfix(), original_hotfix);
    };
    let apply = |opts: &PatchOptions| {
        engine.apply_with_prefs_overlay_and_progress(
            pack,
            None,
            opts,
            None::<&mut MemoryPrefsStore>,
            |_| {},
        )
    };

    let plain = PatchOptions::default();
    let kibo = PatchOptions {
        kibo_hud: KiboHudOptions {
            hud_range: true,
            egg_hud: true,
            ..KiboHudOptions::default()
        },
        ..plain.clone()
    };
    let full_text = PatchOptions {
        enable_full_text: true,
        ..plain.clone()
    };

    // Rejected options leave no trace.
    let mut both = kibo.clone();
    both.enable_full_text = true;
    assert!(matches!(apply(&both), Err(PatchError::Mod(_))));
    let mut out_of_range = kibo.clone();
    out_of_range.kibo_hud.capture_book_range_m = 6001;
    assert!(matches!(apply(&out_of_range), Err(PatchError::Mod(_))));
    assert_stock();

    let report = apply(&kibo)?;
    assert!(report.kibo_hud_deployed && !report.full_text_hooked);
    let expected_files = |opts: &PatchOptions| -> Result<_> {
        Ok([
            Some(HOTFIX_ASSEMBLY.to_vec()),
            Some(KIBO_HUD_ASSEMBLY.to_vec()),
            Some(HOTFIX_MANIFEST_XML.as_bytes().to_vec()),
            Some(opts.kibo_hud.to_runtime_config_json()?),
        ])
    };
    assert_eq!(read_hotfix(), expected_files(&kibo)?);
    let receipt = engine.tx().load_receipt()?.unwrap();
    assert_eq!(receipt.mods, ["kibo_hud_range", "kibo_egg_hud"]);
    let hooked_camera = fs::read(camera_pack)?;

    // Our own DLL must not pass for the helper that full text needs from the user.
    let full_text_result = apply(&full_text);
    if user_has_helper {
        assert!(full_text_result?.full_text_hooked);
        assert_eq!(read_hotfix(), original_hotfix);
        // Both features install the same camera hook.
        assert!(fs::read(camera_pack)? == hooked_camera);
    } else {
        assert!(matches!(full_text_result, Err(PatchError::Mod(_))));
        assert_eq!(read_hotfix(), expected_files(&kibo)?);
    }

    let mut reconfigured = kibo.clone();
    reconfigured.kibo_hud.hud_range_m = 12_000;
    reconfigured.kibo_hud.egg_hud = false;
    apply(&reconfigured)?;
    assert_eq!(read_hotfix(), expected_files(&reconfigured)?);

    // Disabling the mods removes them while the rest of the patch stays installed.
    let report = apply(&plain)?;
    assert!(!report.kibo_hud_deployed);
    assert_eq!(read_hotfix(), original_hotfix);
    assert!(fs::read(camera_pack)? != hooked_camera);
    let receipt = engine.tx().load_receipt()?.unwrap();
    assert!(receipt.hotfix_backup.is_none() && receipt.mods.is_empty());

    apply(&kibo)?;
    engine.restore_with_prefs(None::<&mut MemoryPrefsStore>)?;
    assert_stock();

    // Crash after every file was written but before the journal was cleared.
    apply(&kibo)?;
    let receipt = engine.tx().load_receipt()?.unwrap();
    let journal = crate::tx::TransactionJournal {
        schema: 1,
        started_at: "2026-12-01T00:00:00Z".into(),
        stage: "applying".into(),
        prev_async_shaders: Some(receipt.prev_async_shaders),
        taa_backup: None,
        prior_taa_backup: None,
        hotfix_backup: receipt.hotfix_backup,
        files: receipt.files,
    };
    fs::write(engine.tx().journal_path(), serde_json::to_vec(&journal)?)?;
    engine.recover_with_prefs(None::<&mut MemoryPrefsStore>)?;
    assert!(engine.tx().load_receipt()?.is_none() && !engine.tx().has_interrupted_transaction());
    assert_stock();
    Ok(())
}

fn make_unitycn_bundle(cn: &UnityCnCipher, node_name: &str, data: Vec<u8>) -> Result<Vec<u8>> {
    let b = UnityFsBundle::new(
        7,
        "5.x.x".into(),
        "2022.3.42f1".into(),
        0x0043 | FLAG_UNITYCN_MASK,
        Some(cn.clone()),
        0x0103,
        0x20000,
        vec![UnityFsNode {
            path: node_name.into(),
            flags: 4,
            data,
        }],
    );
    b.rebuild()
}

fn packed_bundle_rec(bytes: &[u8], pack_idx: u32, pack_off: u32) -> YooBundleRecord {
    YooBundleRecord {
        file_size: bytes.len() as u64,
        crc32: crc32(bytes),
        raw_fields: [0; 56],
        pack_file_index: pack_idx,
        pack_offset: pack_off,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::PatchError;

    struct FailingPrefsStore {
        inner: MemoryPrefsStore,
        fail_on_set_call: Option<usize>,
        set_calls: usize,
        fail_delete: bool,
    }

    impl PrefsStore for FailingPrefsStore {
        fn get_binary(&self, key: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get_binary(key)
        }
        fn set_binary(&mut self, key: &str, value: &[u8]) -> Result<()> {
            self.set_calls += 1;
            if self.fail_on_set_call == Some(self.set_calls) {
                return Err(PatchError::Settings(
                    "injected registry write failure".into(),
                ));
            }
            self.inner.set_binary(key, value)
        }
        fn delete_value(&mut self, key: &str) -> Result<()> {
            if self.fail_delete {
                return Err(PatchError::Settings(
                    "injected registry delete failure".into(),
                ));
            }
            self.inner.delete_value(key)
        }
    }

    #[test]
    fn test_full_synthetic_e2e_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let report = run_synthetic_self_test(tmp.path()).unwrap();
        assert!(report.byte_exact_restore_verified);
        assert!(report.interrupted_recovery_verified);
        assert!(report.taa_disabled_and_restored_verified);
        assert!(report.kibo_hud_verified);
    }

    #[test]
    fn test_failed_taa_write_is_recoverable_and_failed_restore_retains_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        // Reuse run_synthetic_self_test to build a valid synthetic game directory, then test failure paths!
        let _ = run_synthetic_self_test(tmp.path()).unwrap();
        let game_root = tmp.path().join("SyntheticGame");
        let state_dir = tmp.path().join("PatcherState");
        let user_cache_dir = tmp.path().join("LocalLowGameCache");

        // Build minimal pack matching SyntheticGame's GameAssembly.dll & vstring.bytes
        let engine = PatchEngine::new(&game_root, &state_dir).with_user_cache_dir(&user_cache_dir);
        let prefs_key = *b"yostar_prefs_16!";
        let key_36 = playerprefs_reg_key("setting_987654321_36");
        let key_42 = playerprefs_reg_key("setting_987654321_42");
        let mut uid_bin = playerprefs_encode("987654321", &prefs_key).into_bytes();
        uid_bin.push(0);
        let mut orig_36 = playerprefs_encode("0", &prefs_key).into_bytes();
        orig_36.push(0);

        let mut store = FailingPrefsStore {
            inner: MemoryPrefsStore::default(),
            fail_on_set_call: None,
            set_calls: 0,
            fail_delete: false,
        };
        store
            .inner
            .set_binary(&playerprefs_reg_key("lastUid"), &uid_bin)
            .unwrap();
        store.inner.set_binary(&key_36, &orig_36).unwrap();

        let asm_sha = sha256_hex(&fs::read(game_root.join("GameAssembly.dll")).unwrap());
        let (_, dispatch) = build_synthetic_game_assembly();
        let tok0 = 0x8000_0001u32;
        let tok1 = (1u32 << 1) | 0x8000_0001;
        let tok2 = (2u32 << 1) | 0x8000_0001;
        let pack = LoadedDataPack {
            catalog: TranslationCatalog {
                schema: 1,
                language: "en".into(),
                source_locale: "jp".into(),
                policy: "test".into(),
                minimum_engine: 1,
                required_capabilities: vec![],
                entries: vec![],
                graphics: vec![],
                metadata: None,
                normalization: None,
            },
            mapping: PatchMapping {
                schema: 1,
                revision: "test".into(),
                layouts: BTreeMap::new(),
                pool_asset: "Assets/ResourcesAssets/Config/VString/vstring.bytes".into(),
                table_asset: "Assets/ResourcesAssets/Config/NewTableMMap/table_data.bytes".into(),
                pool_self_id: 1,
                static_ui_prefixes: vec![],
                packed_csv_assets: vec![],
                ui_layouts: vec![],
                optional_mods: vec![],
                full_text_camera: None,
                profiles: vec![BinaryProfile {
                    assembly_sha256: asm_sha,
                    dispatch,
                    codec_field_references: [tok0, tok1],
                    bundle_key_literal: 0,
                    prefs_key_reference: tok2,
                }],
            },
            news: None,
            zip_sha256: "z".into(),
            catalog_gz_sha256: "c".into(),
            mapping_sha256: "m".into(),
            news_sha256: None,
        };

        // 1. Inject failure on the 2nd TAA registry write (key_42) after key_36 & boot.config changed!
        store.fail_on_set_call = Some(2);
        let opts = PatchOptions {
            enable_ui_layouts: false,
            enable_graphics: false,
            async_shaders: true,
            disable_taa: true,
            ..PatchOptions::default()
        };
        assert!(engine
            .apply_with_prefs_overlay_and_progress(&pack, None, &opts, Some(&mut store), |_| {})
            .is_err());
        // WAL journal MUST exist with taa_backup & prev_async_shaders!
        assert!(engine.tx().has_interrupted_transaction());
        // key_36 was mutated before key_42 failed:
        assert_ne!(
            store.inner.get_binary(&key_36).unwrap(),
            Some(orig_36.clone())
        );

        // Heal store and recover -> BOTH key_36 and boot.config MUST revert to pre-patch values!
        store.fail_on_set_call = None;
        engine.recover_with_prefs(Some(&mut store)).unwrap();
        assert!(!engine.tx().has_interrupted_transaction());
        assert_eq!(
            store.inner.get_binary(&key_36).unwrap(),
            Some(orig_36.clone())
        );
        assert_eq!(store.inner.get_binary(&key_42).unwrap(), None);
        assert!(
            !read_async_shaders(&game_root.join("AzurPromiliaJP_Data").join("boot.config"))
                .unwrap()
        );

        // 2. Apply cleanly, then inject failure during restore -> receipt MUST be retained!
        engine
            .apply_with_prefs_overlay_and_progress(&pack, None, &opts, Some(&mut store), |_| {})
            .unwrap();
        assert!(engine.tx().load_receipt().unwrap().is_some());

        store.fail_delete = true;
        assert!(engine.restore_with_prefs(Some(&mut store)).is_err());
        assert!(engine.tx().load_receipt().unwrap().is_some()); // receipt MUST NOT be deleted on failed restore!

        // Retry restore with healthy store -> succeeds and removes receipt!
        store.fail_delete = false;
        engine.restore_with_prefs(Some(&mut store)).unwrap();
        assert!(engine.tx().load_receipt().unwrap().is_none());
        assert_eq!(
            store.inner.get_binary(&key_36).unwrap(),
            Some(orig_36.clone())
        );
        assert_eq!(store.inner.get_binary(&key_42).unwrap(), None);

        // 3. Switch active `lastUid` account between Apply 1 and Apply 2:
        // Apply 1 disables TAA for Account 1 (987654321); then user logs into Account 2 (111222333);
        // Apply 2 must restore Account 1's TAA keys AND disable Account 2's TAA keys!
        engine
            .apply_with_prefs_overlay_and_progress(&pack, None, &opts, Some(&mut store), |_| {})
            .unwrap();
        let mut uid2_bin = playerprefs_encode("111222333", &prefs_key).into_bytes();
        uid2_bin.push(0);
        store
            .inner
            .set_binary(&playerprefs_reg_key("lastUid"), &uid2_bin)
            .unwrap();
        let acct2_36 = playerprefs_reg_key("setting_111222333_36");
        let acct2_42 = playerprefs_reg_key("setting_111222333_42");
        engine
            .apply_with_prefs_overlay_and_progress(&pack, None, &opts, Some(&mut store), |_| {})
            .unwrap();

        // Account 1 restored to original; Account 2 disabled ("1")!
        assert_eq!(store.inner.get_binary(&key_36).unwrap(), Some(orig_36));
        assert_eq!(store.inner.get_binary(&key_42).unwrap(), None);
        assert_eq!(
            playerprefs_decode(
                &String::from_utf8(store.inner.get_binary(&acct2_36).unwrap().unwrap()).unwrap(),
                &prefs_key
            )
            .unwrap(),
            "1"
        );
        assert_eq!(
            playerprefs_decode(
                &String::from_utf8(store.inner.get_binary(&acct2_42).unwrap().unwrap()).unwrap(),
                &prefs_key
            )
            .unwrap(),
            "1"
        );

        // Final restore cleans up Account 2 cleanly!
        engine.restore_with_prefs(Some(&mut store)).unwrap();
        assert_eq!(store.inner.get_binary(&acct2_36).unwrap(), None);
        assert_eq!(store.inner.get_binary(&acct2_42).unwrap(), None);

        // 4. Recovery when boot.config had NO async-shader key must NEVER append one to untouched boot.config!
        let boot_path = game_root.join("AzurPromiliaJP_Data").join("boot.config");
        let untouched_boot = b"gfx-enable-gfx-jobs=1\r\ncustom-setting=42\r\n";
        fs::write(&boot_path, untouched_boot).unwrap();
        let journal = crate::tx::TransactionJournal {
            schema: 1,
            started_at: "2026-12-01T00:00:00Z".into(),
            stage: "applying".into(),
            prev_async_shaders: Some(false),
            taa_backup: None,
            prior_taa_backup: None,
            hotfix_backup: None,
            files: vec![],
        };
        fs::write(
            engine.tx().journal_path(),
            serde_json::to_vec_pretty(&journal).unwrap(),
        )
        .unwrap();
        engine.recover_with_prefs(Some(&mut store)).unwrap();
        assert_eq!(fs::read(&boot_path).unwrap(), untouched_boot);
    }

    #[test]
    fn test_streaming_assets_overflow_relocates_to_bundlefiles_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let _ = run_synthetic_self_test(tmp.path()).unwrap();
        let game_root = tmp.path().join("SyntheticGame");
        let state_dir = tmp.path().join("RelocState");
        let data_dir = game_root.join("AzurPromiliaJP_Data");

        // Replace default_package with ONLY shipped StreamingAssets files (no .res/default_package/
        // cache at all) whose texture grows from all-zeros to incompressible bytes, forcing relocation.
        let def_res_dir = data_dir.join(".res").join("default_package");
        fs::remove_dir_all(&def_res_dir).unwrap();
        let sa_def_dir = data_dir
            .join("StreamingAssets")
            .join(".res")
            .join("default_package");
        fs::create_dir_all(&sa_def_dir).unwrap();

        let bundle_key = *b"manjuu_aes_key16";
        let cn = UnityCnCipher::build_header(
            &bundle_key,
            [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
            [[1, 2, 3, 4], [5, 6, 7, 8], [9, 10, 11, 12], [13, 14, 15, 0]],
            [0x12; 16],
            [0x34; 16],
        )
        .unwrap();

        let tex_asset = "Assets/ResourcesLang/jp/UI/Texture/Achievement/tex_test.png";
        let orig_bc3 = vec![0u8; 4096]; // 64x64 BC3: 16*16 blocks * 16 B = 4096 B, compresses to ~40 B
        let mut patched_bc3 = vec![0u8; 4096];
        let mut prng: u64 = 0x9e37_79b9_7f4a_7c15;
        for b in &mut patched_bc3 {
            prng ^= prng << 13;
            prng ^= prng >> 7;
            prng ^= prng << 17;
            *b = (prng & 0xff) as u8;
        }

        let mut tex_obj_data = Vec::new();
        tex_obj_data.extend_from_slice(&64u32.to_le_bytes());
        tex_obj_data.extend_from_slice(&64u32.to_le_bytes());
        tex_obj_data.extend_from_slice(&(orig_bc3.len() as u32).to_le_bytes());
        tex_obj_data.extend_from_slice(&orig_bc3);
        let tex_obj_sha = sha256_hex(&tex_obj_data);

        let tex_sf = SerializedFile {
            version: SERIALIZED_VERSION_22,
            unity_version: "0.0.0".into(),
            target_platform: TARGET_WIN64,
            enable_type_tree: true,
            types: vec![SerializedType {
                class_id: CLASS_TEXTURE2D,
                is_stripped: 0,
                script_type_index: -1,
                script_id: None,
                old_type_hash: [0; 16],
                nodes: vec![
                    TypeTreeNode::synthetic(0, "Texture2D", "Base", -1, 0),
                    TypeTreeNode::synthetic(1, "int", "m_Width", 4, 0),
                    TypeTreeNode::synthetic(1, "int", "m_Height", 4, 0),
                    TypeTreeNode::synthetic(1, "TypelessData", "image data", -1, 0),
                    TypeTreeNode::synthetic(2, "Array", "Array", -1, 0),
                    TypeTreeNode::synthetic(3, "int", "size", 4, 0),
                    TypeTreeNode::synthetic(3, "UInt8", "data", 1, 0),
                ],
                raw_string_buffer: None,
                type_dependencies: vec![],
            }],
            objects: vec![SerializedObject {
                path_id: 40,
                type_index: 0,
                data: tex_obj_data,
            }],
            trailing_metadata: vec![],
        };
        let tex_bundle = make_unitycn_bundle(&cn, "CAB-reloc", tex_sf.serialize()).unwrap();
        let sa_pack_path = sa_def_dir.join("sapack0.r");
        fs::write(&sa_pack_path, &tex_bundle).unwrap();
        let orig_sa_sha = sha256_hex(&tex_bundle);

        // Find tex_asset's vstring id in the synthetic vstring pool (interned at index 7).
        let mmap_key = [0x33u8; 32];
        let mmap_iv = [0x77u8; 16];
        let pool_raw = fs::read(
            data_dir
                .join(".res")
                .join("raw_base_package")
                .join("BundleFiles")
                .join("pool.r"),
        )
        .unwrap();
        let (pool_plain, _) = crate::codec::mmap_decrypt(&pool_raw, &mmap_key, &mmap_iv).unwrap();
        let vpool = VStringPool::parse(&pool_plain).unwrap();
        let tex_vid = vpool.find_id(tex_asset).unwrap();

        let def_manifest = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [0; 11],
            pipeline: PIPELINE_SCRIPTABLE.into(),
            package_name: "default_package".into(),
            package_version: "3273853".into(),
            package_note: String::new(),
            assets: vec![YooAssetEntry {
                bundle_id: 0,
                path_vstring_id: tex_vid,
                extra: [0; 4],
            }],
            asset_deps: vec![],
            bundles: vec![packed_bundle_rec(&tex_bundle, 0, 0)],
            bundle_deps: vec![],
            extra_records: vec![],
            pack_files: vec![YooPackFileRecord::with_filename(
                "sapack0.r",
                tex_bundle.len() as u64,
                crc32(&tex_bundle),
            )
            .unwrap()],
            trailing_bytes: vec![],
        };
        let def_m_bytes = def_manifest.serialize().unwrap();
        let sa_m_path = sa_def_dir.join("0release_default_package_3273853.bytes");
        let sa_h_path = sa_def_dir.join("0release_default_package_3273853.hash");
        fs::write(&sa_m_path, &def_m_bytes).unwrap();
        fs::write(&sa_h_path, md5_hex(&def_m_bytes)).unwrap();
        let orig_manifest_sha = sha256_hex(&def_m_bytes);
        let cache_m_path = def_res_dir
            .join("ManifestFiles")
            .join("0release_default_package_3273853.bytes");
        let cache_h_path = def_res_dir
            .join("ManifestFiles")
            .join("0release_default_package_3273853.hash");

        let asm_sha = sha256_hex(&fs::read(game_root.join("GameAssembly.dll")).unwrap());
        let (_, dispatch) = build_synthetic_game_assembly();
        let tok0 = 0x8000_0001u32;
        let tok1 = (1u32 << 1) | 0x8000_0001;
        let tok2 = (2u32 << 1) | 0x8000_0001;
        let pack = LoadedDataPack {
            catalog: TranslationCatalog {
                schema: 1,
                language: "en".into(),
                source_locale: "jp".into(),
                policy: "test".into(),
                minimum_engine: 1,
                required_capabilities: vec![],
                entries: vec![],
                graphics: vec![GraphicPatch {
                    asset: tex_asset.into(),
                    package: "default_package".into(),
                    path_id: 40,
                    width: 64,
                    height: 64,
                    source_sha256: tex_obj_sha,
                    source_data_sha256: sha256_hex(&orig_bc3),
                    data_hex: hex::encode(&patched_bc3),
                    reviewed: None,
                    bindings: vec![],
                }],
                metadata: None,
                normalization: None,
            },
            mapping: PatchMapping {
                schema: 1,
                revision: "test-reloc".into(),
                layouts: BTreeMap::new(),
                pool_asset: "Assets/ResourcesAssets/Config/VString/vstring.bytes".into(),
                table_asset: "Assets/ResourcesAssets/Config/NewTableMMap/table_data.bytes".into(),
                pool_self_id: 1,
                static_ui_prefixes: vec![],
                packed_csv_assets: vec![],
                ui_layouts: vec![],
                optional_mods: vec![],
                full_text_camera: None,
                profiles: vec![BinaryProfile {
                    assembly_sha256: asm_sha,
                    dispatch,
                    codec_field_references: [tok0, tok1],
                    bundle_key_literal: 0,
                    prefs_key_reference: tok2,
                }],
            },
            news: None,
            zip_sha256: "z".into(),
            catalog_gz_sha256: "c".into(),
            mapping_sha256: "m".into(),
            news_sha256: None,
        };

        // Also verify boot.config without async-shader key is NOT grown on default apply, and
        // enabling async_shaders rejects if it would grow the launcher-checked file.
        let boot_path = data_dir.join("boot.config");
        let no_key_boot = b"gfx-enable-gfx-jobs=1\r\n";
        fs::write(&boot_path, no_key_boot).unwrap();

        let engine = PatchEngine::new(&game_root, &state_dir);
        let opts_gfx = PatchOptions {
            enable_ui_layouts: false,
            enable_graphics: true,
            ..PatchOptions::default()
        };
        let rep1 = engine.apply_with_overlay(&pack, None, &opts_gfx).unwrap();
        assert_eq!(rep1.graphics_replaced, 1);
        assert_eq!(fs::read(&boot_path).unwrap(), no_key_boot);

        let opts_grow_boot = PatchOptions {
            enable_ui_layouts: false,
            enable_graphics: false,
            async_shaders: true,
            ..PatchOptions::default()
        };
        assert!(engine
            .apply_with_overlay(&pack, None, &opts_grow_boot)
            .is_err());

        // Shipped StreamingAssets pack and manifest must remain untouched; overrides appear under .res/.
        assert_eq!(sha256_hex(&fs::read(&sa_pack_path).unwrap()), orig_sa_sha);
        assert_eq!(
            sha256_hex(&fs::read(&sa_m_path).unwrap()),
            orig_manifest_sha
        );
        let override_path = def_res_dir.join("BundleFiles").join("sapack0.r");
        assert!(override_path.is_file());
        assert!(cache_m_path.is_file());
        let override_bytes = fs::read(&override_path).unwrap();
        assert!(override_bytes.len() > tex_bundle.len());

        // Relocated cache manifest must point to the appended bundle and parse cleanly.
        let new_m_bytes = fs::read(&cache_m_path).unwrap();
        assert_eq!(
            fs::read_to_string(&cache_h_path).unwrap(),
            md5_hex(&new_m_bytes)
        );
        let new_m = YooManifest::parse(&new_m_bytes).unwrap();
        let b = &new_m.bundles[0];
        assert_eq!(b.pack_offset as usize, tex_bundle.len());
        let slice =
            &override_bytes[b.pack_offset as usize..b.pack_offset as usize + b.file_size as usize];
        let parsed_b = UnityFsBundle::parse(slice, Some(&bundle_key)).unwrap();
        let parsed_sf = SerializedFile::parse(&parsed_b.nodes[0].data).unwrap();
        assert_eq!(
            &parsed_sf.objects[0].data[12..12 + patched_bc3.len()],
            patched_bc3.as_slice()
        );

        // Re-applying with graphics still enabled is idempotent (reads shipped baseline behind cache override).
        let override_sha1 = sha256_hex(&override_bytes);
        engine.apply_with_overlay(&pack, None, &opts_gfx).unwrap();
        assert_eq!(
            sha256_hex(&fs::read(&override_path).unwrap()),
            override_sha1
        );
        assert_eq!(sha256_hex(&fs::read(&sa_pack_path).unwrap()), orig_sa_sha);
        assert_eq!(
            sha256_hex(&fs::read(&sa_m_path).unwrap()),
            orig_manifest_sha
        );

        // Disabling graphics removes BOTH the relocated pack and relocated manifest overrides.
        let opts_no_gfx = PatchOptions {
            enable_ui_layouts: false,
            enable_graphics: false,
            ..PatchOptions::default()
        };
        engine
            .apply_with_overlay(&pack, None, &opts_no_gfx)
            .unwrap();
        assert!(!override_path.exists());
        assert!(!cache_m_path.exists());
        assert!(!cache_h_path.exists());
        assert_eq!(
            sha256_hex(&fs::read(&sa_m_path).unwrap()),
            orig_manifest_sha
        );
        assert_eq!(sha256_hex(&fs::read(&sa_pack_path).unwrap()), orig_sa_sha);

        // Re-apply graphics and run full restore -> both overrides removed, shipped files untouched.
        engine.apply_with_overlay(&pack, None, &opts_gfx).unwrap();
        assert!(override_path.is_file());
        assert!(cache_m_path.is_file());
        engine.restore().unwrap();
        assert!(!override_path.exists());
        assert!(!cache_m_path.exists());
        assert!(!cache_h_path.exists());
        assert_eq!(
            sha256_hex(&fs::read(&sa_m_path).unwrap()),
            orig_manifest_sha
        );
        assert_eq!(sha256_hex(&fs::read(&sa_pack_path).unwrap()), orig_sa_sha);
    }
}
