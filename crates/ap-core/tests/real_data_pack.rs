use ap_core::catalog::DataPackSummary;
use ap_core::channel::{load_channel_file, load_data_pack_file, load_languages_file};
use std::path::PathBuf;

#[test]
#[ignore = "requires local .local-re/inputs/english-data.zip and .local-re/upstream/channel.json"]
fn test_verify_real_downloaded_data_pack() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();
    let zip_path = workspace_root
        .join(".local-re")
        .join("inputs")
        .join("english-data.zip");
    let channel_path = workspace_root
        .join(".local-re")
        .join("upstream")
        .join("channel.json");
    let languages_path = workspace_root
        .join(".local-re")
        .join("upstream")
        .join("languages.json");

    assert!(
        zip_path.is_file(),
        "missing local real data pack at {}",
        zip_path.display()
    );
    assert!(
        channel_path.is_file(),
        "missing local channel.json at {}",
        channel_path.display()
    );

    let channel = load_channel_file(&channel_path)
        .expect("channel.json should parse and pass capability checks");
    let languages = load_languages_file(&languages_path).expect("languages.json should parse");
    assert!(languages.languages.contains_key("es"));
    assert!(languages.languages.contains_key("fr"));
    assert!(languages.languages.contains_key("id"));
    assert!(languages.languages.contains_key("pt-BR"));

    let loaded = load_data_pack_file(&zip_path, Some(&channel.data))
        .expect("english-data.zip should pass full SHA-256 and size verification");
    let summary =
        DataPackSummary::from_parts(&loaded.catalog, &loaded.mapping, loaded.news.as_ref())
            .expect("catalog, mapping, graphics dimensions, and news should validate");

    assert_eq!(summary.language, "en");
    assert_eq!(summary.total_entries, 72_190);
    assert_eq!(summary.entries_by_table.get("gameplay"), Some(&68_609));
    assert_eq!(summary.entries_by_table.get("static_ui"), Some(&3_244));
    assert_eq!(summary.entries_by_table.get("sdk"), Some(&228));
    assert_eq!(summary.entries_by_table.get("startup"), Some(&109));
    assert_eq!(summary.graphics_count, 89);
    assert_eq!(summary.ui_layouts_count, 35);
    assert_eq!(summary.optional_mods_count, 28);
    assert_eq!(summary.news_articles_count, 25);
    assert_eq!(summary.profiles_count, 1);
    assert!(summary.pack_capabilities_declared);
}
