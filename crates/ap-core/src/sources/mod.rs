pub mod pack;
pub mod parsers;
pub mod sync;

pub use pack::{
    default_source_pack_filename, default_source_pack_path, load_overlay_file,
    parse_external_source_pack_gz, parse_overlay_gz, write_external_source_pack_gz,
    ExternalSourcePack, ExternalSourceSummary, SourceProvenance, SourceTextEntry,
    TranslationOverlay, TranslationSourceDescriptor, TranslationSourceId, VStringAnchor,
    EXTERNAL_SOURCE_FORMAT, EXTERNAL_SOURCE_SCHEMA, KNOWN_TRANSLATION_SOURCES,
};
pub use parsers::{
    parse_kibotl_zip, parse_kowa_lski_layers, parse_ph1_st_database, parse_ruza_lang_files,
    KowaRawLayers,
};
pub use sync::{
    sync_source, sync_source_with_progress, SyncedSourceOutcome, SyncedSourceReport,
    UpstreamRevision,
};

#[cfg(test)]
mod tests {
    use super::parsers::RUZA_SUPPORTED_REVISION;
    use super::sync::parse_git_info_refs_branch_sha;
    use super::*;
    use crate::catalog::{
        BindingRef, CatalogEntry, CatalogIndex, CommunityLanguagePack, CommunityPackEntry,
        TranslationCatalog,
    };
    use crate::error::PatchError;
    use crate::hash::{sha256_hex, static_ui_catalog_key};
    use crate::vstring::VStringPool;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::{Cursor, Write};
    use std::sync::Arc;
    use zip::write::SimpleFileOptions;

    fn make_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default();
            for (name, content) in files {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(content).unwrap();
            }
            zw.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn test_parse_kibotl_zip_en_and_ru_and_ambiguity() {
        let off_table = concat!(
            r#"{"id":"common_item:100","locale":"jp","text":"炎刃"}"#,
            "\n",
            r#"{"id":"common_item:101","locale":"jp","text":"確認"}"#,
            "\n",
            r#"{"id":"common_item:102","locale":"jp","text":"確認"}"#,
            "\n",
        );
        let tr_table = concat!(
            r#"{"id":"common_item:100","en":"Flame Blade","ru":"Огненный клинок"}"#,
            "\n",
            r#"{"id":"common_item:101","en":"Confirm","ru":"Подтвердить"}"#,
            "\n",
            r#"{"id":"common_item:102","en":"OK","ru":"ОК"}"#,
            "\n",
        );
        let off_static = r#"{"id":"static:0013e1fb","locale":"jp","text":"種族"}"#;
        let tr_static = r#"{"id":"static:0013e1fb","en":"Race","ru":"Раса"}"#;
        let off_startup = r#"{"id":"startup:alert_title","locale":"jp","text":"警告"}"#;
        let tr_startup = r#"{"id":"startup:alert_title","en":"Alert","ru":"Внимание"}"#;

        let zip = make_zip(&[
            (
                "text-deadbeef/official/table/common_item.jsonl",
                off_table.as_bytes(),
            ),
            (
                "text-deadbeef/translations/table/common_item.jsonl",
                tr_table.as_bytes(),
            ),
            (
                "text-deadbeef/official/static/static_ui.jsonl",
                off_static.as_bytes(),
            ),
            (
                "text-deadbeef/translations/static/static_ui.jsonl",
                tr_static.as_bytes(),
            ),
            (
                "text-deadbeef/official/startup/startup.jsonl",
                off_startup.as_bytes(),
            ),
            (
                "text-deadbeef/translations/startup/startup.jsonl",
                tr_startup.as_bytes(),
            ),
        ]);

        let en = parse_kibotl_zip(&zip, "en", "deadbeef").unwrap();
        assert_eq!(en.provenance.source_id, "kibotl");
        assert_eq!(
            en.gameplay_by_table_row["common_item:100"].text,
            "Flame Blade"
        );
        assert_eq!(en.gameplay_by_table_row["common_item:101"].text, "Confirm");
        assert_eq!(en.gameplay_by_table_row["common_item:102"].text, "OK");
        assert_eq!(
            en.by_source_sha256
                .get(&sha256_hex("炎刃".as_bytes()))
                .map(String::as_str),
            Some("Flame Blade")
        );
        assert!(!en
            .by_source_sha256
            .contains_key(&sha256_hex("確認".as_bytes())));
        assert_eq!(en.static_ui_by_entry_id["0013E1FB"].text, "Race");
        assert_eq!(en.startup_by_key["alert_title"].text, "Alert");

        let ru = parse_kibotl_zip(&zip, "ru", "deadbeef").unwrap();
        assert_eq!(ru.provenance.language, "ru");
        assert_eq!(
            ru.gameplay_by_table_row["common_item:100"].text,
            "Огненный клинок"
        );
        assert_eq!(ru.static_ui_by_entry_id["0013E1FB"].text, "Раса");
        assert_eq!(ru.startup_by_key["alert_title"].text, "Внимание");
    }

    #[test]
    fn test_parse_ph1_st_database() {
        let jsonl = concat!(
            r#"{"jp":"炎刃","en":"Flame Blade","status":"reviewed","where":["game"]}"#,
            "\n",
            r#"{"jp":"特別","en":"Special","status":"machine","keys":{"menu/0013e1fb":"Race","startup/alert_title":"Alert"}}"#,
            "\n",
            r#"{"jp":"無視","en":"Ignored","status":"skip"}"#,
            "\n",
        );
        let manifest = serde_json::json!({
            "schema": 1,
            "version": "2026.12.21.1",
            "size": jsonl.len(),
            "sha256": sha256_hex(jsonl.as_bytes()),
        });
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();

        let pack = parse_ph1_st_database(&manifest_bytes, jsonl.as_bytes(), "abc123").unwrap();
        assert_eq!(
            pack.by_source_sha256
                .get(&sha256_hex("炎刃".as_bytes()))
                .map(String::as_str),
            Some("Flame Blade")
        );
        assert_eq!(
            pack.by_source_sha256
                .get(&sha256_hex("特別".as_bytes()))
                .map(String::as_str),
            Some("Special")
        );
        assert!(!pack
            .by_source_sha256
            .contains_key(&sha256_hex("無視".as_bytes())));
        assert_eq!(pack.static_ui_by_entry_id["0013E1FB"].text, "Race");
        assert_eq!(pack.startup_by_key["alert_title"].text, "Alert");

        // Manifest SHA-256 mismatch must fail closed.
        let bad_manifest = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": "2026.12.21.1",
            "size": jsonl.len(),
            "sha256": "0".repeat(64),
        }))
        .unwrap();
        assert!(matches!(
            parse_ph1_st_database(&bad_manifest, jsonl.as_bytes(), "abc123"),
            Err(PatchError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn test_parse_kowa_lski_precedence_including_startup() {
        let layers = KowaRawLayers {
            jp_en_db_jsonl: concat!(
                r#"{"h":"0000","ja":"戻る","en":"Base Back"}"#, "\n",
                r#"{"h":"0001","ja":"確認","en":"Base Confirm"}"#, "\n",
            )
            .as_bytes()
            .to_vec(),
            jp_updates_json: Some(r#"{"確認":"Updated Confirm"}"#.as_bytes().to_vec()),
            official_multilingual_rows_json: Some(
                r#"{"rows":{"alert_title":{"jp":"警告","en":"Official Alert"},"confirm":{"jp":"確認","en":"Should Not Overwrite"}}}"#.as_bytes().to_vec(),
            ),
            jp_reviewed_json: Some(r#"{"戻る":"Reviewed Return"}"#.as_bytes().to_vec()),
            terms_json: Some(r#"{"terms":[{"ja":"確認","en":"Term Confirm"}]}"#.as_bytes().to_vec()),
            jp_ui_supplement_json: Some(r#"{"戻る":"Final Supplement Return"}"#.as_bytes().to_vec()),
            ..Default::default()
        };

        let pack = parse_kowa_lski_layers(&layers, "cafebabe").unwrap();
        assert_eq!(
            pack.by_source_sha256[&sha256_hex("戻る".as_bytes())],
            "Final Supplement Return"
        );
        assert_eq!(
            pack.by_source_sha256[&sha256_hex("確認".as_bytes())],
            "Term Confirm"
        );
        assert_eq!(
            pack.by_source_sha256[&sha256_hex("警告".as_bytes())],
            "Official Alert"
        );
        assert_eq!(pack.startup_by_key["alert_title"].text, "Official Alert");
        // Step 4 must NOT shadow later editorial layers in startup_by_key.
        assert_eq!(pack.startup_by_key["confirm"].text, "Term Confirm");
    }

    #[test]
    fn test_parse_ruza_lang_and_anchor_guards() {
        let full = br#"{"_meta":"ignore","1495183":"Flame Blade"}"#;
        let ui = br#"{"_comment":"skip","11369082":"Lifi"}"#;
        let mut raw_builtin = Vec::new();
        raw_builtin.extend_from_slice(&1u32.to_le_bytes());
        raw_builtin.extend_from_slice(&("alert_title".len() as u16).to_le_bytes());
        raw_builtin.extend_from_slice(b"alert_title");
        raw_builtin.extend_from_slice(&("Peringatan".len() as u32).to_le_bytes());
        raw_builtin.extend_from_slice(b"Peringatan");
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw_builtin).unwrap();
        let builtin_gz = enc.finish().unwrap();

        let pack = parse_ruza_lang_files(
            full,
            ui,
            Some(&builtin_gz),
            "id",
            RUZA_SUPPORTED_REVISION,
            "9eeb1307",
        )
        .unwrap();
        assert_eq!(pack.gameplay_by_vstring_id[&1_495_183].text, "Flame Blade");
        assert_eq!(pack.static_ui_by_entry_id["11369082"].text, "Lifi");
        assert_eq!(pack.startup_by_key["alert_title"].text, "Peringatan");
        assert_eq!(pack.vstring_anchors.len(), 5);

        // Unrecognized revisions fail loudly instead of stamping stale anchors.
        assert!(parse_ruza_lang_files(full, ui, None, "en", "9999999", "9eeb1307").is_err());

        // Anchors reject a pool that lacks expected Japanese anchor strings.
        let tiny_pool = VStringPool::from_strings(vec![Some("wrong".into())], 8);
        assert!(pack.verify_vstring_anchors(&tiny_pool).is_err());

        // Packs with unhashed numeric IDs and empty anchors must also be rejected.
        let mut unguarded = pack;
        unguarded.vstring_anchors.clear();
        assert!(unguarded.verify_vstring_anchors(&tiny_pool).is_err());
    }

    #[test]
    fn test_parse_git_info_refs_exact_branch_boundary() {
        let sample = concat!(
            "001e# service=git-upload-pack\n",
            "000000f1aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HEAD\0multi_ack\n",
            "0043bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/heads/main-backup\n",
            "003dcccccccccccccccccccccccccccccccccccccccc refs/heads/main\n",
        );
        assert_eq!(
            parse_git_info_refs_branch_sha(sample, "main").as_deref(),
            Some("cccccccccccccccccccccccccccccccccccccccc")
        );
        assert_eq!(
            parse_git_info_refs_branch_sha(sample, "main-backup").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert!(parse_git_info_refs_branch_sha(sample, "dev").is_none());
    }

    #[test]
    fn test_every_git_source_pins_a_full_commit() {
        for desc in KNOWN_TRANSLATION_SOURCES {
            match (desc.id, desc.pinned_commit) {
                (TranslationSourceId::Lani27, pin) => assert_eq!(pin, None),
                (id, Some(sha)) => assert!(
                    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                    "{id} pin {sha:?} is not a lowercase 40-hex commit"
                ),
                (id, None) => panic!("{id} syncs from git but has no pinned commit"),
            }
        }
    }

    #[test]
    fn test_resolve_commit_uses_pin_without_network_and_latest_calls_resolver() {
        use super::sync::resolve_commit;

        let expected_pin = TranslationSourceId::KiboTl
            .descriptor()
            .pinned_commit
            .unwrap();
        let pinned = resolve_commit(
            TranslationSourceId::KiboTl,
            UpstreamRevision::Pinned,
            || {
                panic!("pinned resolution must not call branch resolver");
            },
        )
        .unwrap();
        assert_eq!(pinned, expected_pin);

        let latest = resolve_commit(
            TranslationSourceId::KiboTl,
            UpstreamRevision::Latest,
            || Ok("0123456789abcdef0123456789abcdef01234567".into()),
        )
        .unwrap();
        assert_eq!(latest, "0123456789abcdef0123456789abcdef01234567");

        assert!(resolve_commit(
            TranslationSourceId::Lani27,
            UpstreamRevision::Pinned,
            || Ok(String::new())
        )
        .is_err());
    }

    #[test]
    fn test_overlay_gz_autodetects_community_and_external() {
        let tmp = tempfile::tempdir().unwrap();
        let full = br#"{"1495183":"Pedang Api"}"#;
        let ui = br#"{"11369082":"Lifi"}"#;
        let ext = parse_ruza_lang_files(full, ui, None, "id", RUZA_SUPPORTED_REVISION, "9eeb1307")
            .unwrap();
        let ext_path = tmp.path().join("ruza-lang-id.source-pack.json.gz");
        write_external_source_pack_gz(&ext, &ext_path).unwrap();

        let loaded_ext = load_overlay_file(&ext_path).unwrap();
        assert!(matches!(loaded_ext, TranslationOverlay::External(_)));
        assert_eq!(loaded_ext.language(), "id");
        assert_eq!(loaded_ext.source_id(), "ruza-lang");

        let comm = CommunityLanguagePack {
            schema: 1,
            language: "es".into(),
            language_name: Some("Spanish".into()),
            entries: vec![CommunityPackEntry {
                table: "startup".into(),
                key: "confirm".into(),
                source_sha256: sha256_hex("確認".as_bytes()),
                reference_sha256: None,
                text: "Confirmar".into(),
            }],
        };
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&serde_json::to_vec(&comm).unwrap()).unwrap();
        let comm_gz = enc.finish().unwrap();
        let loaded_comm = parse_overlay_gz(&comm_gz).unwrap();
        assert!(matches!(loaded_comm, TranslationOverlay::Community(_)));
        assert_eq!(loaded_comm.language(), "es");
        assert_eq!(loaded_comm.source_id(), "lani27");

        // Community language pack schema > 1 (e.g. Thai/Korean embedded SDF font packs) must fail loudly.
        let mut sdf_pack = comm;
        sdf_pack.schema = 2;
        let mut sdf_enc = GzEncoder::new(Vec::new(), Compression::default());
        sdf_enc
            .write_all(&serde_json::to_vec(&sdf_pack).unwrap())
            .unwrap();
        let sdf_gz = sdf_enc.finish().unwrap();
        assert!(parse_overlay_gz(&sdf_gz).is_err());
    }

    #[test]
    fn test_catalog_index_external_overlay_lookups_and_bindings() {
        let asset_path = "Assets/ResourcesLang/jp/UI/StaticText/ui_main.asset";
        let cat = TranslationCatalog {
            schema: 1,
            language: "en".into(),
            source_locale: "jp".into(),
            policy: "test".into(),
            minimum_engine: 1,
            required_capabilities: vec![],
            entries: vec![
                CatalogEntry {
                    table: "startup".into(),
                    key: "alert_title".into(),
                    source_sha256: sha256_hex("警告".as_bytes()),
                    en: "Warning".into(),
                    display_en: None,
                },
                CatalogEntry {
                    table: "static_ui".into(),
                    key: static_ui_catalog_key(asset_path, "0013E1FB"),
                    source_sha256: sha256_hex("種族".as_bytes()),
                    en: "Species".into(),
                    display_en: None,
                },
                CatalogEntry {
                    table: "sdk".into(),
                    key: "sdk_err".into(),
                    source_sha256: sha256_hex("エラー".as_bytes()),
                    en: "Base SDK Error".into(),
                    display_en: None,
                },
                CatalogEntry {
                    table: "sdk".into(),
                    key: "login_login".into(),
                    source_sha256: sha256_hex("炎刃".as_bytes()),
                    en: "Log In".into(),
                    display_en: None,
                },
                CatalogEntry {
                    table: "gameplay".into(),
                    key: "gp_bound_key".into(),
                    source_sha256: sha256_hex("炎刃".as_bytes()),
                    en: "Flame Blade".into(),
                    display_en: None,
                },
            ],
            graphics: vec![],
            metadata: None,
            normalization: None,
        };

        let off_static = r#"{"id":"static:0013E1FB","locale":"jp","text":"種族"}"#;
        let tr_static = r#"{"id":"static:0013E1FB","en":"Race","ru":"Раса"}"#;
        let off_startup = r#"{"id":"startup:alert_title","locale":"jp","text":"警告"}"#;
        let tr_startup = r#"{"id":"startup:alert_title","en":"Alert","ru":"Внимание"}"#;
        let off_table = r#"{"id":"common_item:42","locale":"jp","text":"炎刃"}"#;
        let tr_table = r#"{"id":"common_item:42","en":"Flame Blade","ru":"Огненный клинок"}"#;

        let zip = make_zip(&[
            ("official/table/common_item.jsonl", off_table.as_bytes()),
            ("translations/table/common_item.jsonl", tr_table.as_bytes()),
            ("official/static/static_ui.jsonl", off_static.as_bytes()),
            ("translations/static/static_ui.jsonl", tr_static.as_bytes()),
            ("official/startup/startup.jsonl", off_startup.as_bytes()),
            ("translations/startup/startup.jsonl", tr_startup.as_bytes()),
        ]);

        let ext = parse_kibotl_zip(&zip, "ru", "rev1").unwrap();
        let mut idx = CatalogIndex::build_with_overlay(
            &cat,
            Some(&TranslationOverlay::External(Arc::new(ext))),
        )
        .unwrap();

        assert_eq!(idx.language, "ru");
        assert_eq!(idx.source_id, "kibotl");
        assert_eq!(
            idx.lookup_gameplay_row("common_item", "42", &sha256_hex("炎刃".as_bytes())),
            Some("Огненный клинок")
        );
        assert_eq!(
            idx.lookup_static_ui(None, "0013E1FB", &sha256_hex("種族".as_bytes())),
            Some("Раса")
        );
        assert_eq!(
            idx.lookup_startup("alert_title", &sha256_hex("警告".as_bytes())),
            Some("Внимание")
        );
        // SDK always stays on base catalog even when gameplay shares the same JP source hash.
        assert_eq!(
            idx.lookup_sdk("sdk_err", &sha256_hex("エラー".as_bytes())),
            Some("Base SDK Error")
        );
        assert_eq!(
            idx.lookup_sdk("login_login", &sha256_hex("炎刃".as_bytes())),
            Some("Log In")
        );
        assert!(!idx.bindings_match(&[BindingRef {
            table: "static_ui".into(),
            key: static_ui_catalog_key(asset_path, "0013E1FB"),
            en: "Species".into(),
        }]));
        assert!(idx.bindings_match(&[BindingRef {
            table: "sdk".into(),
            key: "sdk_err".into(),
            en: "Base SDK Error".into(),
        }]));
        // Gameplay bindings use resolved effective text when recorded from gameplay patching.
        let gp_binding = BindingRef {
            table: "gameplay".into(),
            key: "gp_bound_key".into(),
            en: "Flame Blade".into(),
        };
        assert!(!idx.bindings_match(std::slice::from_ref(&gp_binding)));
        idx.set_resolved_gameplay_bindings(std::collections::HashMap::from([(
            "gp_bound_key".into(),
            Some("Flame Blade".into()),
        )]));
        assert!(idx.bindings_match(std::slice::from_ref(&gp_binding)));
        idx.set_resolved_gameplay_bindings(std::collections::HashMap::from([(
            "gp_bound_key".into(),
            Some("Огненный клинок".into()),
        )]));
        assert!(!idx.bindings_match(&[gp_binding]));
    }
}
