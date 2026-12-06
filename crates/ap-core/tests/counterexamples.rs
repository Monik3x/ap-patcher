//! Regression witnesses for malformed-input, parser-bounds, path-containment, and cache safety
//! invariants. Each test pins an adversarial or boundary input that must fail cleanly without
//! panicking, over-allocating, or corrupting state.

mod common;

use ap_core::catalog::{
    parse_catalog_gz, parse_language_pack_gz, CatalogEntry, CatalogIndex, TranslationCatalog,
};
use ap_core::codec::MMAP_HEADER_SIZE;
use ap_core::mmap_table::{parse_lrgb_2col_table, parse_lrgb_table_header, parse_table_directory};
use ap_core::serialized::{
    find_hud_uid_text_components, map_typetree_fields, SerializedFile, SerializedObject,
    SerializedType, TypeTreeNode, CLASS_GAME_OBJECT, CLASS_TEXT_ASSET, SERIALIZED_VERSION_22,
    TARGET_WIN64,
};
use ap_core::sources::pack::{parse_external_source_pack_gz, parse_overlay_gz};
use ap_core::sources::parsers::{parse_kibotl_zip, parse_ruza_builtin_bin_gz};
use ap_core::unityfs::UnityFsBundle;
use common::{
    largest_allocation, lz4_literals, no_panic, raw_unityfs, raw_unityfs_layout, total_allocation,
    CappedAlloc, RawBlock, RawNode,
};
use flate2::write::GzEncoder;
use flate2::Compression;
use std::io::Write;
use std::sync::OnceLock;

#[global_allocator]
static ALLOC: CappedAlloc = CappedAlloc;

fn one_type_file(class_id: i32, objects: Vec<SerializedObject>) -> SerializedFile {
    SerializedFile {
        version: SERIALIZED_VERSION_22,
        unity_version: "0.0.0".into(),
        target_platform: TARGET_WIN64,
        enable_type_tree: true,
        types: vec![SerializedType {
            class_id,
            is_stripped: 0,
            script_type_index: -1,
            script_id: None,
            old_type_hash: [0; 16],
            nodes: vec![],
            raw_string_buffer: None,
            type_dependencies: vec![],
        }],
        objects,
        trailing_metadata: vec![],
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("marker present")
}

// --- SerializedFile: every object's type index names a parsed type ---------------------------

#[test]
fn serialized_file_rejects_object_type_index_outside_type_table() {
    for bad in [1i32, 7, -1, i32::MIN, i32::MAX] {
        let raw = one_type_file(
            CLASS_GAME_OBJECT,
            vec![SerializedObject {
                path_id: 1,
                type_index: bad,
                data: vec![0; 8],
            }],
        )
        .serialize();
        if let Ok(sf) = SerializedFile::parse(&raw) {
            let downstream = no_panic(|| find_hud_uid_text_components(&sf));
            panic!(
                "parse accepted type_index {bad} with 1 type; HUD scan then gave {downstream:?}"
            );
        }
    }
}

// --- SerializedFile: counts never drive allocation past the bytes that back them -------------

#[test]
fn serialized_file_huge_object_count_is_rejected_without_allocating() {
    let mut raw = one_type_file(CLASS_TEXT_ASSET, vec![]).serialize();
    // type table: class(4) stripped(1) script_idx(2) hash(16) nodes(4) strbuf(4) deps(4)
    let obj_count_pos = 0x30 + "0.0.0\0".len() + 4 + 1 + 4 + 4 + 1 + 2 + 16 + 4 + 4 + 4;
    assert_eq!(&raw[obj_count_pos..obj_count_pos + 4], &0u32.to_le_bytes());
    raw[obj_count_pos..obj_count_pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(SerializedFile::parse(&raw).is_err());
}

#[test]
fn serialized_file_huge_type_dependency_count_is_rejected_without_allocating() {
    let mut raw = one_type_file(CLASS_TEXT_ASSET, vec![]).serialize();
    let dep_count_pos = 0x30 + "0.0.0\0".len() + 4 + 1 + 4 + 4 + 1 + 2 + 16 + 4 + 4;
    raw[dep_count_pos..dep_count_pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(SerializedFile::parse(&raw).is_err());
}

// --- SerializedFile: object slots are disjoint -----------------------------------------------

#[test]
fn serialized_file_rejects_aliased_object_slots() {
    let sf = one_type_file(
        CLASS_TEXT_ASSET,
        vec![
            SerializedObject {
                path_id: 0x1111_2222_3333_4444,
                type_index: 0,
                data: vec![0xAA; 16],
            },
            SerializedObject {
                path_id: 0x5555_6666_7777_0888,
                type_index: 0,
                data: vec![0xBB; 16],
            },
        ],
    );
    let mut raw = sf.serialize();
    let first = find(&raw, &0x1111_2222_3333_4444i64.to_le_bytes());
    let second = find(&raw, &0x5555_6666_7777_0888i64.to_le_bytes());
    let first_start = raw[first + 8..first + 16].to_vec();
    raw[second + 8..second + 16].copy_from_slice(&first_start);

    let Ok(mut parsed) = SerializedFile::parse(&raw) else {
        return;
    };
    let untouched = parsed.objects[1].data.clone();
    parsed.objects[0].data = vec![0xCC; 16];
    let out = parsed.serialize_exact_size(&raw).unwrap();
    let reparsed = SerializedFile::parse(&out).unwrap();
    panic!(
        "aliased slots accepted: editing object 0 changed object 1 from {:02x?} to {:02x?}",
        &untouched[..4],
        &reparsed.objects[1].data[..4]
    );
}

#[test]
fn serialized_file_aliased_slots_are_rejected_before_any_payload_is_copied() {
    const BIG: usize = 256 << 10;
    const ALIASES: usize = 63;
    let path_id = |i: usize| 0x7A5A_0000_0000_0000i64 + i as i64;
    let mut objects = vec![SerializedObject {
        path_id: path_id(0),
        type_index: 0,
        data: vec![0xAA; BIG],
    }];
    objects.extend((1..=ALIASES).map(|i| SerializedObject {
        path_id: path_id(i),
        type_index: 0,
        data: vec![0xBB; 16],
    }));
    let mut raw = one_type_file(CLASS_TEXT_ASSET, objects).serialize();
    let first = find(&raw, &path_id(0).to_le_bytes());
    let first_start = raw[first + 8..first + 16].to_vec();
    for i in 1..=ALIASES {
        let entry = find(&raw, &path_id(i).to_le_bytes());
        raw[entry + 8..entry + 16].copy_from_slice(&first_start);
        raw[entry + 16..entry + 20].copy_from_slice(&(BIG as u32).to_le_bytes());
    }

    let (res, copied) = total_allocation(|| SerializedFile::parse(&raw).map(|_| ()));
    assert!(res.is_err());
    assert!(
        copied < raw.len(),
        "parse allocated {copied} bytes for a {}-byte file before rejecting aliased slots",
        raw.len()
    );
}

// --- TypeTree: child-level arithmetic cannot overflow ----------------------------------------

#[test]
fn typetree_node_at_level_255_maps_without_overflow() {
    let nodes = vec![TypeTreeNode {
        version: 1,
        level: u8::MAX,
        type_flags: 0,
        type_str_offset: 0,
        name_str_offset: 0,
        type_name: "int".into(),
        name: "Base".into(),
        byte_size: 4,
        index: 0,
        meta_flag: 0,
        ref_type_hash: 0,
    }];
    let spans = no_panic(|| map_typetree_fields(&nodes, &[0; 4]));
    assert!(spans.is_ok(), "level-255 node panicked: {spans:?}");
}

// --- UnityFS: tables and sizes are bounded by the bundle -------------------------------------

#[test]
fn unityfs_node_offset_plus_size_overflow_is_an_error() {
    let bundle = raw_unityfs(
        0,
        &[],
        1,
        &[RawNode {
            offset: u64::MAX - 1,
            size: 2,
            path: "CAB-x",
        }],
        &[],
    );
    let res = no_panic(|| UnityFsBundle::parse(&bundle, None).map(|_| ()));
    assert!(matches!(res, Ok(Err(_))), "got {res:?}");
}

#[test]
fn unityfs_huge_block_count_is_rejected_without_allocating() {
    let bundle = raw_unityfs(u32::MAX, &[], 0, &[], &[]);
    assert!(UnityFsBundle::parse(&bundle, None).is_err());
}

#[test]
fn unityfs_huge_node_count_is_rejected_without_allocating() {
    let bundle = raw_unityfs(0, &[], u32::MAX, &[], &[]);
    assert!(UnityFsBundle::parse(&bundle, None).is_err());
}

#[test]
fn unityfs_declared_uncompressed_sizes_cannot_force_allocation() {
    let block = lz4_literals(b"ab");
    let lie = RawBlock {
        uncompressed_size: u32::MAX,
        compressed_size: block.len() as u32,
        flags: 2,
    };
    let mut payload = block.clone();
    payload.extend_from_slice(&block);
    let bundle = raw_unityfs(
        2,
        &[
            lie,
            RawBlock {
                uncompressed_size: u32::MAX,
                compressed_size: block.len() as u32,
                flags: 2,
            },
        ],
        0,
        &[],
        &payload,
    );
    assert!(UnityFsBundle::parse(&bundle, None).is_err());
}

#[test]
fn unityfs_blocks_cannot_overlap_a_trailing_blocks_info_section() {
    let payload = b"0123456789".to_vec();
    // One stored block that claims the payload plus every byte of the trailing blocks-info.
    let info_len = 16 + 4 + 10 + 4;
    let covers_info = (payload.len() + info_len) as u32;
    let bundle = raw_unityfs_layout(
        1,
        &[RawBlock {
            uncompressed_size: covers_info,
            compressed_size: covers_info,
            flags: 0,
        }],
        0,
        &[],
        &payload,
        true,
    );
    let honest = raw_unityfs_layout(
        1,
        &[RawBlock {
            uncompressed_size: payload.len() as u32,
            compressed_size: payload.len() as u32,
            flags: 0,
        }],
        0,
        &[],
        &payload,
        true,
    );
    assert!(UnityFsBundle::parse(&honest, None).is_ok());
    let res = no_panic(|| UnityFsBundle::parse(&bundle, None).map(|_| ()));
    assert!(matches!(res, Ok(Err(_))), "got {res:?}");
}

#[test]
fn unityfs_lzma_dictionary_size_cannot_force_allocation() {
    // Valid props byte (lc=3, lp=0, pb=2), a ~4 GiB dictionary, and a 2 GiB declared output
    // that is within the expansion bound for this many compressed bytes.
    let mut block = vec![0x5D];
    block.extend_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
    block.resize(5 + (128 << 10), 0);
    let bundle = |uncompressed_size: u32, block: &[u8]| {
        raw_unityfs(
            1,
            &[RawBlock {
                uncompressed_size,
                compressed_size: block.len() as u32,
                flags: 1,
            }],
            0,
            &[],
            block,
        )
    };

    let huge_dict = bundle(0x8000_0000, &block);
    let (res, largest) = largest_allocation(|| UnityFsBundle::parse(&huge_dict, None).map(|_| ()));
    assert!(res.is_err());
    assert!(largest <= huge_dict.len(), "largest allocation {largest}");

    // A short LZMA block cannot declare more output than LZMA can encode in it.
    let tiny = bundle(u32::MAX, &block[..64]);
    let (res, largest) = largest_allocation(|| UnityFsBundle::parse(&tiny, None).map(|_| ()));
    assert!(res.is_err());
    assert!(largest <= 1 << 20, "largest allocation {largest}");
}

#[test]
fn unityfs_block_shorter_than_declared_is_rejected_before_rebuild() {
    let block = lz4_literals(b"0123456789");
    let bundle = raw_unityfs(
        1,
        &[RawBlock {
            uncompressed_size: 100,
            compressed_size: block.len() as u32,
            flags: 2,
        }],
        1,
        &[RawNode {
            offset: 0,
            size: 10,
            path: "CAB-x",
        }],
        &block,
    );
    let parsed = match UnityFsBundle::parse(&bundle, None) {
        Err(_) => return,
        Ok(b) => b,
    };
    let mut dirty = parsed;
    dirty.mark_dirty();
    let rebuilt = no_panic(|| dirty.rebuild_to_fit(None).map(|v| v.len()));
    panic!("parse accepted a 10-byte block declared as 100 bytes; rebuild gave {rebuilt:?}");
}

#[test]
fn unityfs_overlapping_nodes_are_rejected_before_copying() {
    let payload = vec![b'X'; 64];
    let nodes: Vec<RawNode<'_>> = (0..16)
        .map(|_| RawNode {
            offset: 0,
            size: 64,
            path: "CAB-dup",
        })
        .collect();
    let bundle = raw_unityfs(
        1,
        &[RawBlock {
            uncompressed_size: payload.len() as u32,
            compressed_size: payload.len() as u32,
            flags: 0,
        }],
        nodes.len() as u32,
        &nodes,
        &payload,
    );
    let err = UnityFsBundle::parse(&bundle, None).unwrap_err().to_string();
    assert!(err.contains("overlap"), "{err}");
}

// --- MMap tables: LRGB parsers agree and reject ambiguous directories ------------------------

fn lrgb_table(total_rows: u32) -> Vec<u8> {
    let mut t = vec![0u8; 0x30];
    t[0..4].copy_from_slice(&(0x2cu32).to_le_bytes());
    t[4..12].copy_from_slice(b"LRGB1001");
    t[0x0c..0x10].copy_from_slice(&2u32.to_be_bytes());
    t[0x10..0x14].copy_from_slice(&total_rows.to_be_bytes());
    t
}

#[test]
fn mmap_table_header_and_row_parsers_agree_on_total_rows_below_three() {
    for total_rows in 0..=3u32 {
        let buf = lrgb_table(total_rows);
        let header = parse_lrgb_table_header(&buf, 0).is_ok();
        let rows = parse_lrgb_2col_table(&buf, "t", 0).is_ok();
        assert_eq!(
            header, rows,
            "total_rows={total_rows}: header ok={header}, rows ok={rows}"
        );
    }
}

#[test]
fn mmap_table_directory_rejects_duplicate_table_names() {
    let mut buf = vec![0u8; MMAP_HEADER_SIZE];
    buf.extend_from_slice(&2u32.to_le_bytes());
    for off in [0x100u32, 0x200] {
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.push(b'a');
        buf.extend_from_slice(&off.to_le_bytes());
    }
    buf.extend_from_slice(&0u32.to_le_bytes());
    let dir = parse_table_directory(&buf);
    assert!(
        dir.is_err(),
        "duplicate table 'a' resolved to {:?}",
        dir.map(|d| d.base_tables)
    );
}

// --- Sources: decompressed inputs are bounded ------------------------------------------------

/// A ~1.3 MiB gzip stream that inflates to 1.25 GiB of zeros.
fn gzip_bomb() -> &'static [u8] {
    static BOMB: OnceLock<Vec<u8>> = OnceLock::new();
    BOMB.get_or_init(|| {
        let zeros = vec![0u8; 1 << 20];
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        for _ in 0..1280 {
            enc.write_all(&zeros).unwrap();
        }
        enc.finish().unwrap()
    })
}

#[test]
fn sources_gzip_readers_stop_at_the_decompressed_size_limit() {
    let bomb = gzip_bomb();
    type GzRejecter = (&'static str, fn(&[u8]) -> bool);
    let parsers: [GzRejecter; 5] = [
        ("catalog", |b| parse_catalog_gz(b).is_err()),
        ("language pack", |b| parse_language_pack_gz(b).is_err()),
        ("external pack", |b| {
            parse_external_source_pack_gz(b).is_err()
        }),
        ("overlay", |b| parse_overlay_gz(b).is_err()),
        ("ruza builtin", |b| parse_ruza_builtin_bin_gz(b).is_err()),
    ];
    for (name, rejects) in parsers {
        let (rejected, largest) = largest_allocation(|| rejects(bomb));
        assert!(rejected, "{name} accepted the gzip bomb");
        assert!(
            largest <= 512 << 20,
            "{name} requested a {largest}-byte buffer for a {}-byte input",
            bomb.len()
        );
    }
}

/// A zip with one stored member whose central-directory size claims `declared` bytes.
fn zip_with_declared_size(name: &str, body: &[u8], declared: u32) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        w.start_file(name, opts).unwrap();
        w.write_all(body).unwrap();
        w.finish().unwrap();
    }
    let mut raw = buf.into_inner();
    let cd = find(&raw, b"PK\x01\x02");
    raw[cd + 24..cd + 28].copy_from_slice(&declared.to_le_bytes());
    raw
}

#[test]
fn sources_zip_member_declared_size_cannot_force_allocation() {
    let kibo = zip_with_declared_size("official/table/a.jsonl", b"{}", u32::MAX - 1);
    assert!(parse_kibotl_zip(&kibo, "en", "ref").is_err());
    let pack = zip_with_declared_size("english.catalog.json.gz", b"{}", u32::MAX - 1);
    assert!(ap_core::channel::load_data_pack_bytes(&pack, None).is_err());
}

// --- Sources: duplicate archive paths cannot make output depend on member order --------------

fn kibo_zip(members: &[(&str, &str)]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, body) in members {
            w.start_file(*name, opts).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();
    }
    buf.into_inner()
}

#[test]
fn sources_kibotl_duplicate_member_paths_are_rejected() {
    let trans = ("translations/table/a.jsonl", r#"{"id":"1","en":"Hello"}"#);
    let a = (
        "official/table/a.jsonl",
        r#"{"id":"1","text":"こんにちは"}"#,
    );
    let b = (
        "repo-sha/official/table/a.jsonl",
        r#"{"id":"1","text":"さようなら"}"#,
    );
    let ab = parse_kibotl_zip(&kibo_zip(&[trans, a, b]), "en", "ref");
    let ba = parse_kibotl_zip(&kibo_zip(&[trans, b, a]), "en", "ref");
    match (ab, ba) {
        (Err(_), Err(_)) => {}
        (ab, ba) => panic!(
            "member order decided the source row: {:?} vs {:?}",
            ab.map(|p| p.gameplay_by_table_row),
            ba.map(|p| p.gameplay_by_table_row)
        ),
    }
}

// --- Catalog: digests are canonical lowercase SHA-256 hex ------------------------------------

fn catalog_with_digest(digest: &str) -> TranslationCatalog {
    TranslationCatalog {
        schema: 1,
        language: "en".into(),
        source_locale: "ja".into(),
        policy: String::new(),
        minimum_engine: 1,
        required_capabilities: vec![],
        entries: vec![CatalogEntry {
            table: "t".into(),
            key: "k".into(),
            source_sha256: digest.into(),
            en: "Hello".into(),
            display_en: None,
        }],
        graphics: vec![],
        metadata: None,
        normalization: None,
    }
}

#[test]
fn catalog_rejects_non_canonical_source_digests() {
    let real = ap_core::hash::sha256_hex("こんにちは".as_bytes());
    for digest in [
        "z".repeat(64),
        real.to_ascii_uppercase(),
        format!("{}é", &real[..62]),
    ] {
        let built = CatalogIndex::build(&catalog_with_digest(&digest), None);
        assert!(built.is_err(), "accepted digest {digest:?}");
    }
    assert!(CatalogIndex::build(&catalog_with_digest(&real), None).is_ok());
}

// --- Transactions: journal and receipt paths remain strictly beneath game_root ---------------

#[test]
fn transaction_rejects_path_traversal_and_absolute_targets() {
    use ap_core::tx::{StagedFile, TransactionManager};

    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&game).unwrap();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, b"DO_NOT_TOUCH").unwrap();

    let tx = TransactionManager::new(&game, &state);
    let abs_outside = outside.to_string_lossy().into_owned();
    for bad_path in [
        "../outside.txt",
        "..\\outside.txt",
        "sub/../../outside.txt",
        "/outside.txt",
        "\\outside.txt",
        abs_outside.as_str(),
    ] {
        let res = tx.commit(
            &[StagedFile {
                relative_path: bad_path.into(),
                role: "test".into(),
                new_bytes: b"OVERWRITTEN".to_vec(),
            }],
            "en",
            "rev",
            "c",
            "m",
            vec![],
            None,
            false,
            false,
            None,
        );
        assert!(
            res.is_err(),
            "tx.commit accepted escaping path {bad_path:?}"
        );
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"DO_NOT_TOUCH",
            "outside file was mutated via {bad_path:?}"
        );
    }

    // Also verify a tampered receipt with `../outside.txt` cannot delete/overwrite outside `game_root`.
    let outside_sha = ap_core::hash::sha256_hex(b"DO_NOT_TOUCH");
    std::fs::create_dir_all(&state).unwrap();
    let tampered_receipt = serde_json::json!({
        "schema": 1,
        "created_at": "2026-12-01T00:00:00Z",
        "language": "en",
        "data_revision": "rev",
        "catalog_sha256": "aa",
        "mapping_sha256": "bb",
        "mods": [],
        "mob_distance_increase": null,
        "prev_async_shaders": false,
        "async_shaders": false,
        "taa_backup": null,
        "files": [{
            "relative_path": "../outside.txt",
            "role": "test",
            "originally_absent": true,
            "original_sha256": "",
            "original_size": 0,
            "pre_tx_sha256": null,
            "patched_sha256": outside_sha,
            "patched_size": 12,
            "backup_name": ""
        }]
    });
    std::fs::write(
        state.join("gameplay-installed.json"),
        serde_json::to_vec_pretty(&tampered_receipt).unwrap(),
    )
    .unwrap();
    assert!(
        tx.restore_from_receipt().is_err(),
        "restore_from_receipt must reject escaping relative_path"
    );
    assert_eq!(std::fs::read(&outside).unwrap(), b"DO_NOT_TOUCH");
}

fn commit_one(
    tx: &ap_core::tx::TransactionManager,
    files: &[(&str, &[u8])],
) -> ap_core::error::Result<()> {
    let staged: Vec<_> = files
        .iter()
        .map(|(p, b)| ap_core::tx::StagedFile {
            relative_path: (*p).into(),
            role: "test".into(),
            new_bytes: b.to_vec(),
        })
        .collect();
    tx.commit(
        &staged,
        "en",
        "rev",
        "c",
        "m",
        vec![],
        None,
        false,
        false,
        None,
    )
    .map(|_| ())
}

#[test]
fn transaction_one_file_cannot_get_two_receipt_records_through_path_aliases() {
    use ap_core::tx::TransactionManager;

    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    let state = dir.path().join("state");
    std::fs::create_dir_all(game.join("data")).unwrap();
    std::fs::write(game.join("data/Foo.r"), b"ORIGINAL").unwrap();
    let tx = TransactionManager::new(&game, &state);

    for aliases in [
        &[("data/Foo.r", &b"A"[..]), ("data/./Foo.r", &b"B"[..])][..],
        &[("./data/Foo.r", &b"A"[..])][..],
        &[("data//Foo.r", &b"A"[..])][..],
        &[("data/Foo.r.", &b"A"[..])][..],
        &[("data/Foo.r ", &b"A"[..])][..],
        &[("data/Foo.r::$DATA", &b"A"[..])][..],
    ] {
        assert!(commit_one(&tx, aliases).is_err(), "accepted {aliases:?}");
        assert_eq!(std::fs::read(game.join("data/Foo.r")).unwrap(), b"ORIGINAL");
        assert!(tx.load_receipt().unwrap().is_none());
    }

    if cfg!(windows) {
        assert!(commit_one(&tx, &[("data/Foo.r", b"A"), ("DATA/foo.R", b"B")]).is_err());

        // Re-applying under another case must reuse the first record's baseline, not snapshot
        // the patched bytes as a second "original".
        commit_one(&tx, &[("data/Foo.r", b"PATCHED_1")]).unwrap();
        commit_one(&tx, &[("data/foo.r", b"PATCHED_2")]).unwrap();
        let receipt = tx.load_receipt().unwrap().unwrap();
        assert_eq!(receipt.files.len(), 1);
        assert_eq!(
            receipt.files[0].original_sha256,
            ap_core::hash::sha256_hex(b"ORIGINAL")
        );
        tx.restore_from_receipt().unwrap();
        assert_eq!(std::fs::read(game.join("data/Foo.r")).unwrap(), b"ORIGINAL");
    }
}

#[cfg(windows)]
fn junction(link: &std::path::Path, target: &std::path::Path) {
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed");
}

#[cfg(windows)]
#[test]
fn transaction_backup_snapshots_cannot_escape_state_dir_through_a_junction() {
    use ap_core::tx::TransactionManager;

    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    let state = dir.path().join("state");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(game.join("a.r"), b"ORIGINAL").unwrap();
    junction(&state.join("originals"), &outside);

    let tx = TransactionManager::new(&game, &state);
    assert!(commit_one(&tx, &[("a.r", b"PATCHED")]).is_err());
    assert_eq!(std::fs::read(game.join("a.r")).unwrap(), b"ORIGINAL");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

    // A receipt whose snapshot sits behind the junction is not trusted on restore either.
    let sha = ap_core::hash::sha256_hex(b"ORIGINAL");
    std::fs::write(outside.join(format!("{sha}.bak")), b"ORIGINAL").unwrap();
    std::fs::write(game.join("a.r"), b"PATCHED").unwrap();
    std::fs::write(game.join("GameAssembly.dll"), b"NEW_ASM").unwrap();
    std::fs::create_dir_all(game.join("AzurPromiliaJP_Data")).unwrap();
    let receipt = serde_json::json!({
        "schema": 1,
        "created_at": "2026-12-01T00:00:00Z",
        "language": "en",
        "data_revision": "rev",
        "catalog_sha256": "aa",
        "mapping_sha256": "bb",
        "assembly_sha256": ap_core::hash::sha256_hex(b"OLD_ASM"),
        "mods": [],
        "mob_distance_increase": null,
        "prev_async_shaders": false,
        "async_shaders": false,
        "taa_backup": null,
        "files": [{
            "relative_path": "a.r",
            "role": "test",
            "originally_absent": false,
            "original_sha256": sha,
            "original_size": 8,
            "pre_tx_sha256": sha,
            "patched_sha256": ap_core::hash::sha256_hex(b"PATCHED"),
            "patched_size": 7,
            "backup_name": format!("{sha}.bak")
        }]
    });
    std::fs::write(
        state.join("gameplay-installed.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();
    assert!(tx.restore_from_receipt().is_err());
    assert_eq!(std::fs::read(game.join("a.r")).unwrap(), b"PATCHED");

    // Health inspection and stale-receipt retirement must also reject the junctioned snapshot.
    let health = ap_core::health::inspect_install_health(
        &game,
        &state,
        ap_core::health::HealthCheckOptions::default(),
    )
    .unwrap();
    assert_eq!(health.receipt.unwrap().backup_errors, 1);
    let retire = ap_core::repair::repair_cache_with_prefs::<ap_core::settings::MemoryPrefsStore>(
        &game,
        &state,
        ap_core::repair::CacheRepairOptions {
            purge_unhealable: false,
            retire_stale_receipt: true,
            dry_run: true,
        },
        None,
    )
    .unwrap();
    assert!(
        !retire.receipt_cleanup.unresolved.is_empty(),
        "stale-receipt retirement must not trust a junctioned originals/ snapshot"
    );

    // The same layout with a real `originals/` directory restores normally.
    std::fs::remove_dir(state.join("originals")).unwrap();
    std::fs::create_dir(state.join("originals")).unwrap();
    std::fs::copy(
        outside.join(format!("{sha}.bak")),
        state.join("originals").join(format!("{sha}.bak")),
    )
    .unwrap();
    tx.restore_from_receipt().unwrap();
    assert_eq!(std::fs::read(game.join("a.r")).unwrap(), b"ORIGINAL");
}

#[test]
fn transaction_restore_rejects_duplicate_target_records_before_mutating() {
    use ap_core::tx::TransactionManager;

    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&game).unwrap();
    let tx = TransactionManager::new(&game, &state);
    commit_one(&tx, &[("created.r", b"NEW")]).unwrap();
    let mut receipt = tx.load_receipt().unwrap().unwrap();
    let dup = receipt.files[0].clone();
    receipt.files.push(dup);
    std::fs::write(
        tx.receipt_path(),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();
    assert!(tx.restore_from_receipt().is_err());
    assert_eq!(std::fs::read(game.join("created.r")).unwrap(), b"NEW");
}

// --- News cache: body length cannot truncate through i32 -------------------------------------

#[test]
fn news_checked_body_length_rejects_above_i32_max() {
    use ap_core::news::checked_news_body_length;

    assert_eq!(checked_news_body_length(0).unwrap(), 0);
    assert_eq!(
        checked_news_body_length(i32::MAX as usize).unwrap(),
        i32::MAX
    );
    assert!(checked_news_body_length((i32::MAX as usize) + 1).is_err());
    assert!(checked_news_body_length(usize::MAX).is_err());
}
