mod inspect;

use ap_core::catalog::{default_state_dir, DataPackSummary};
use ap_core::channel::{
    download_data_pack, fetch_channel, fetch_languages, load_channel_file, load_data_pack_file,
    DEFAULT_CHANNEL_URL, DEFAULT_LANGUAGES_URL,
};
use ap_core::engine::{BuildDrift, PatchEngine, PatchOptions};
use ap_core::hotfix::KiboHudOptions;
use ap_core::news::verify_live_news;
use ap_core::repair::CacheRepairOptions;
use ap_core::selftest::run_synthetic_self_test;
use ap_core::sources::{
    default_source_pack_filename, load_overlay_file, sync_source, TranslationSourceId,
    UpstreamRevision, KNOWN_TRANSLATION_SOURCES,
};
use ap_core::updater::{
    apply_release_zip_to_dir, check_latest_release, cleanup_stale_update_files,
    download_and_verify_release, UpdateCheckResult,
};
use clap::{Args, Parser, Subcommand};
use inspect::{run_inspect, InspectCommand};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;

#[derive(Parser)]
#[command(
    name = "ap-patch",
    version,
    about = "Clean-room open-source multi-language patcher & mod manager for Azur Promilia (JP PC)"
)]
struct Cli {
    /// Emit machine-readable JSON where supported
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect a game installation and patcher state directory
    Status {
        #[arg(long)]
        game_dir: PathBuf,
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
    /// List all supported translation sources, languages, licenses, and sync methods
    Sources,
    /// Fetch channel/source metadata and optionally download verified packs into --out-dir
    Sync {
        /// Translation source to sync (lani27, kibotl, ph1-st, kowa-lski, ruza-lang)
        #[arg(long, default_value = "lani27")]
        source: String,
        /// Target language code (e.g. en, ru, id, es, fr, pt-BR, or 'all' when --out-dir is set)
        #[arg(long)]
        lang: Option<String>,
        #[arg(long, default_value = DEFAULT_CHANNEL_URL)]
        channel_url: String,
        #[arg(long, default_value = DEFAULT_LANGUAGES_URL)]
        languages_url: String,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// Sync the upstream main branch instead of the commit pinned in this release.
        /// The result has not been checked against a game client.
        #[arg(long)]
        unpinned: bool,
    },
    /// Parse and cryptographically verify an english-data.zip (catalog, mapping, graphics, news)
    VerifyData {
        #[arg(long)]
        zip: PathBuf,
        #[arg(long)]
        channel: Option<PathBuf>,
    },
    /// Fetch live JP public news endpoints and verify byte-range SHA-256 splicing
    VerifyNews {
        #[arg(long)]
        zip: PathBuf,
        #[arg(long, default_value_t = 5)]
        limit: usize,
    },
    /// Apply translations and selected mods transactionally
    Apply {
        #[arg(long)]
        game_dir: PathBuf,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        user_cache_dir: Option<PathBuf>,
        #[arg(long)]
        zip: PathBuf,
        /// Path to a community (.language-pack.json.gz) or external (.source-pack.json.gz) overlay
        #[arg(long)]
        lang_pack: Option<PathBuf>,
        /// Select a synced translation source by ID (lani27, kibotl, ph1-st, kowa-lski, ruza-lang)
        #[arg(long)]
        source: Option<String>,
        /// Select a synced language for --source (defaults to the source's default language)
        #[arg(long)]
        lang: Option<String>,
        /// Directory containing synced source/language packs (defaults to the --zip parent folder)
        #[arg(long)]
        packs_dir: Option<PathBuf>,
        #[arg(long = "mod")]
        mods: Vec<String>,
        #[arg(long)]
        mob_distance: Option<u16>,
        #[arg(long)]
        async_shaders: bool,
        #[arg(long)]
        disable_taa: bool,
        #[arg(long)]
        full_text: bool,
        #[arg(long)]
        news: bool,
        #[arg(long)]
        no_ui_layouts: bool,
        #[arg(long)]
        no_graphics: bool,
        #[command(flatten)]
        kibo_hud: KiboHudArgs,
    },
    /// Restore byte-exact Japanese game files from the patcher receipt
    Restore {
        #[arg(long)]
        game_dir: PathBuf,
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
    /// Recover from an interrupted patch or cache-repair transaction journal
    Recover {
        #[arg(long)]
        game_dir: PathBuf,
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
    /// Heal contaminated .res/ cache packs offline from verified backups and optionally purge broken cache overrides
    RepairCache {
        #[arg(long)]
        game_dir: PathBuf,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Delete proven corrupt .r files under .res/<pkg>/BundleFiles/ that cannot be healed from backups (never touches StreamingAssets/)
        #[arg(long)]
        purge_unhealable: bool,
        /// After a confirmed game update, restore still-patched files/TAA and retire the stale receipt
        #[arg(long)]
        retire_stale_receipt: bool,
        /// Show the planned repair actions without modifying any files
        #[arg(long)]
        dry_run: bool,
    },
    /// Run a complete synthetic end-to-end round-trip verification (no official client required)
    SelfTest,
    /// Check GitHub Releases for a newer patcher and install it beside this executable
    SelfUpdate {
        /// Only report whether an update is available
        #[arg(long)]
        check: bool,
    },
    /// Inspect bundles, LRGB1001 table headers, and launcher manifest.json sizes
    Inspect {
        #[command(subcommand)]
        cmd: InspectCommand,
    },
}

/// Kibo HUD mods, deployed as a HybridCLR hotfix. They cannot be combined with --full-text.
#[derive(Args, Debug, Default)]
struct KiboHudArgs {
    /// Show special Kibo on the HUD from farther away
    #[arg(long)]
    kibo_hud_range: bool,
    /// Range in meters (50-50000, default 5000); implies --kibo-hud-range
    #[arg(long, value_name = "METERS")]
    kibo_hud_range_m: Option<u32>,
    /// Mark nearby Kibo whose capture record is below 5/5
    #[arg(long)]
    kibo_capture_book: bool,
    /// Range in meters (50-6000, default 1500); implies --kibo-capture-book
    #[arg(long, value_name = "METERS")]
    kibo_capture_book_range_m: Option<u32>,
    /// Mark Kibo eggs in the open world
    #[arg(long)]
    kibo_egg_hud: bool,
    /// Range in meters (50-50000, default 5000); implies --kibo-egg-hud
    #[arg(long, value_name = "METERS")]
    kibo_egg_hud_range_m: Option<u32>,
    /// Write Kibo HUD diagnostics to the game's Player.log
    #[arg(long)]
    kibo_hud_debug: bool,
}

impl From<KiboHudArgs> for KiboHudOptions {
    fn from(args: KiboHudArgs) -> Self {
        let defaults = Self::default();
        Self {
            hud_range: args.kibo_hud_range || args.kibo_hud_range_m.is_some(),
            hud_range_m: args.kibo_hud_range_m.unwrap_or(defaults.hud_range_m),
            capture_book: args.kibo_capture_book || args.kibo_capture_book_range_m.is_some(),
            capture_book_range_m: args
                .kibo_capture_book_range_m
                .unwrap_or(defaults.capture_book_range_m),
            egg_hud: args.kibo_egg_hud || args.kibo_egg_hud_range_m.is_some(),
            egg_hud_range_m: args
                .kibo_egg_hud_range_m
                .unwrap_or(defaults.egg_hud_range_m),
            debug_log: args.kibo_hud_debug,
        }
    }
}

fn run(cli: Cli) -> ap_core::error::Result<()> {
    match cli.cmd {
        Command::Status {
            game_dir,
            state_dir,
        } => {
            let st = state_dir.unwrap_or_else(|| default_state_dir(&game_dir));
            let engine = PatchEngine::new(&game_dir, &st);
            let status = engine.inspect_status()?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!("Game root:       {}", status.game_root.display());
                println!("Valid layout:    {}", status.valid_game_layout);
                println!("Async shaders:   {}", status.async_shaders);
                println!("Interrupted tx:  {}", status.interrupted_transaction);
                if status.repair_journal_present {
                    println!("Repair journal:  true (run 'ap-patch recover')");
                }
                println!("Packages:        {:?}", status.packages);
                match &status.build_drift {
                    BuildDrift::Stock => {}
                    BuildDrift::Aligned => println!("Build drift:     aligned"),
                    BuildDrift::GameUpdated { .. } => {
                        let summary = status.build_drift.change_summary().unwrap_or_default();
                        println!("Build drift:     GAME UPDATED ({summary})");
                    }
                    BuildDrift::Unknown { reason } => {
                        println!("Build drift:     unknown ({reason})");
                    }
                }
                if !status.manifest_errors.is_empty() {
                    println!("Manifest errors: {:?}", status.manifest_errors);
                }
                if !status.temp_part_files.is_empty() {
                    println!("TempFiles parts: {:?}", status.temp_part_files);
                }
                if let Some(r) = &status.installed_receipt {
                    let src = r.source.as_deref().unwrap_or("lani27");
                    println!(
                        "Installed patch: source={} lang={} rev={} files={}",
                        src,
                        r.language,
                        r.data_revision,
                        r.files.len()
                    );
                } else {
                    println!("Installed patch: none (clean JP)");
                }
            }
        }
        Command::Sources => {
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(KNOWN_TRANSLATION_SOURCES)?
                );
            } else {
                println!(
                    "Supported translation sources ({}):",
                    KNOWN_TRANSLATION_SOURCES.len()
                );
                for desc in KNOWN_TRANSLATION_SOURCES {
                    println!();
                    println!("  {} — {}", desc.id, desc.name);
                    println!("    Languages: {}", desc.languages.join(", "));
                    println!("    Repo:      {}", desc.repo_url);
                    println!("    License:   {}", desc.license);
                    println!("    Sync:      {}", desc.sync_method);
                    if let Some(sha) = desc.pinned_commit {
                        println!("    Pinned:    {sha}");
                    }
                    println!("    Summary:   {}", desc.summary);
                    println!("    Note:      {}", desc.caveat);
                }
            }
        }
        Command::Sync {
            source,
            lang,
            channel_url,
            languages_url,
            out_dir,
            unpinned,
        } => {
            let source_id = TranslationSourceId::from_str(&source)?;
            if unpinned && source_id == TranslationSourceId::Lani27 {
                return Err(ap_core::error::PatchError::Unsupported(
                    "--unpinned applies to git-hosted sources; lani27 packs are verified against channel.json and languages.json".into(),
                ));
            }
            let revision = if unpinned {
                UpstreamRevision::Latest
            } else {
                UpstreamRevision::Pinned
            };
            let is_default_lani_sync = source_id == TranslationSourceId::Lani27 && lang.is_none();

            if is_default_lani_sync {
                let channel = fetch_channel(&channel_url)?;
                let languages = fetch_languages(&languages_url)?;
                if let Some(dir) = out_dir {
                    let zip_dest = dir.join("english-data.zip");
                    let loaded = download_data_pack(&channel, &zip_dest)?;
                    let summary = DataPackSummary::from_parts(
                        &loaded.catalog,
                        &loaded.mapping,
                        loaded.news.as_ref(),
                    )?;
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "channel": channel,
                                "languages": languages,
                                "downloaded_zip": zip_dest,
                                "summary": summary
                            }))?
                        );
                    } else {
                        println!("Synced data version: {}", channel.data.version);
                        println!("Saved verified zip:  {}", zip_dest.display());
                        println!(
                            "Catalog entries:     {} ({:?})",
                            summary.total_entries, summary.entries_by_table
                        );
                        println!(
                            "Hosted languages:    {}",
                            languages
                                .languages
                                .keys()
                                .cloned()
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                } else if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "channel": channel,
                            "languages": languages
                        }))?
                    );
                } else {
                    println!(
                        "Channel state:    {} (seq {})",
                        channel.state, channel.sequence
                    );
                    println!(
                        "Latest data:      {} ({} bytes)",
                        channel.data.version, channel.data.size
                    );
                    println!("Latest patcher:   {}", channel.latest_patcher);
                    println!(
                        "Hosted languages: {}",
                        languages
                            .languages
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            } else {
                let desc = source_id.descriptor();
                let Some(dir) = out_dir else {
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(desc)?);
                    } else {
                        println!("Source:    {} ({})", desc.id, desc.name);
                        println!("Languages: {}", desc.languages.join(", "));
                        println!("Repo:      {}", desc.repo_url);
                        println!("License:   {}", desc.license);
                        println!("Sync:      {}", desc.sync_method);
                        if let Some(sha) = desc.pinned_commit {
                            println!("Pinned:    {sha}");
                        }
                        println!("Pass --out-dir <DIR> to download and verify this source.");
                    }
                    return Ok(());
                };

                let langs: Vec<String> = match lang.as_deref() {
                    Some("all") => desc.languages.iter().map(|s| (*s).to_string()).collect(),
                    Some(l) => vec![l.to_string()],
                    None => vec![desc.default_language.to_string()],
                };

                let mut reports = Vec::with_capacity(langs.len());
                for target_lang in &langs {
                    let outcome = sync_source(
                        source_id,
                        target_lang,
                        &dir,
                        Some(&channel_url),
                        Some(&languages_url),
                        revision,
                    )?;
                    reports.push(outcome.report);
                }

                if cli.json {
                    if reports.len() == 1 {
                        println!("{}", serde_json::to_string_pretty(&reports[0])?);
                    } else {
                        println!("{}", serde_json::to_string_pretty(&reports)?);
                    }
                } else {
                    for rep in &reports {
                        let pin_note = match rep.revision {
                            Some(UpstreamRevision::Latest) => " (unpinned)",
                            Some(UpstreamRevision::Pinned) => " (pinned)",
                            None => "",
                        };
                        println!(
                            "Synced {} [{}] @ {}{pin_note}",
                            rep.source, rep.language, rep.upstream_ref
                        );
                        println!("  Saved pack:   {}", rep.output_path.display());
                        println!("  SHA-256:      {}", rep.output_sha256);
                        println!("  Entries:      {}", rep.entry_count);
                        println!("  License:      {}", rep.license);
                    }
                }
            }
        }
        Command::VerifyData { zip, channel } => {
            let chan = match channel {
                Some(p) => Some(load_channel_file(&p)?),
                None => None,
            };
            let loaded = load_data_pack_file(&zip, chan.as_ref().map(|c| &c.data))?;
            let summary = DataPackSummary::from_parts(
                &loaded.catalog,
                &loaded.mapping,
                loaded.news.as_ref(),
            )?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("Verified english-data.zip (SHA-256: {})", loaded.zip_sha256);
                println!("Language:       {}", summary.language);
                println!("Revision:       {}", summary.revision);
                println!("Total entries:  {}", summary.total_entries);
                for (tbl, cnt) in &summary.entries_by_table {
                    println!("  - {:10}: {}", tbl, cnt);
                }
                println!("Graphics (BC3): {}", summary.graphics_count);
                println!("UI layouts:     {}", summary.ui_layouts_count);
                println!(
                    "Optional mods:  {} ({})",
                    summary.optional_mods_count,
                    summary.optional_mod_features.join(", ")
                );
                println!("News articles:  {}", summary.news_articles_count);
                println!("Binary profiles:{}", summary.profiles_count);
                println!(
                    "Pack capabilities: {}",
                    if summary.pack_capabilities_declared {
                        "declared and supported"
                    } else {
                        "unsupported"
                    }
                );
            }
        }
        Command::VerifyNews { zip, limit } => {
            let loaded = load_data_pack_file(&zip, None)?;
            let news = loaded.news.ok_or_else(|| {
                ap_core::error::PatchError::MissingContent(
                    "news.catalog.json not present in zip".into(),
                )
            })?;
            let report = verify_live_news(&news, limit);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Live JP news verification: {}/{} matched",
                    report.matched, report.checked
                );
                for err in &report.failed {
                    println!("  FAILED: {err}");
                }
            }
        }
        Command::Apply {
            game_dir,
            state_dir,
            user_cache_dir,
            zip,
            lang_pack,
            source,
            lang,
            packs_dir,
            mods,
            mob_distance,
            async_shaders,
            disable_taa,
            full_text,
            news,
            no_ui_layouts,
            no_graphics,
            kibo_hud,
        } => {
            let st = state_dir.unwrap_or_else(|| default_state_dir(&game_dir));
            let pack = load_data_pack_file(&zip, None)?;
            let overlay = if let Some(p) = lang_pack {
                if source.is_some() || lang.is_some() {
                    return Err(ap_core::error::PatchError::Unsupported(
                        "pass either --lang-pack or --source/--lang, not both".into(),
                    ));
                }
                Some(load_overlay_file(&p)?)
            } else if source.is_some() || lang.is_some() {
                let src = match source.as_deref() {
                    Some(s) => TranslationSourceId::from_str(s)?,
                    None => TranslationSourceId::Lani27,
                };
                let target_lang = lang.as_deref().unwrap_or_else(|| src.default_language());
                if src == TranslationSourceId::Lani27 && target_lang == "en" {
                    None
                } else {
                    let dir = packs_dir.unwrap_or_else(|| {
                        zip.parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .unwrap_or_else(|| Path::new("."))
                            .to_path_buf()
                    });
                    let path = dir.join(default_source_pack_filename(src, target_lang));
                    if !path.is_file() {
                        return Err(ap_core::error::PatchError::MissingContent(format!(
                            "synced pack '{}' not found; run: ap-patch sync --source {} --lang {} --out-dir {}",
                            path.display(),
                            src,
                            target_lang,
                            dir.display()
                        )));
                    }
                    Some(load_overlay_file(&path)?)
                }
            } else {
                None
            };
            let opts = PatchOptions {
                enable_ui_layouts: !no_ui_layouts,
                enable_graphics: !no_graphics,
                enable_full_text: full_text,
                enable_news_cache: news,
                async_shaders,
                disable_taa,
                mob_distance_increase: mob_distance,
                optional_features: mods,
                kibo_hud: kibo_hud.into(),
            };
            let kibo_hud_mods = opts.kibo_hud.active_mod_names();
            let mut engine = PatchEngine::new(&game_dir, &st);
            if let Some(uc) = user_cache_dir {
                engine = engine.with_user_cache_dir(uc);
            }
            let report = engine.apply_with_overlay(&pack, overlay.as_ref(), &opts)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Applied '{}' ({}) patch successfully!",
                    report.language, report.source
                );
                println!(
                    "  Gameplay rows:  {}/{} replaced ({} vstrings appended)",
                    report.gameplay_replaced, report.gameplay_total, report.vstrings_appended
                );
                println!("  Static UI:      {} replaced", report.static_ui_replaced);
                println!("  Startup CSV:    {} replaced", report.startup_replaced);
                println!("  Packed CSV:    {} replaced", report.csv_replaced);
                println!("  SDK text:      {} replaced", report.sdk_replaced);
                println!(
                    "  UI layouts:     {} fields patched",
                    report.ui_layout_fields_patched
                );
                if report.ui_layout_objects_skipped > 0 || report.ui_layout_assets_missing > 0 {
                    println!(
                        "  UI drift skips: {} stale object(s), {} missing asset(s)",
                        report.ui_layout_objects_skipped, report.ui_layout_assets_missing
                    );
                }
                println!(
                    "  Optional mods:  {} fields patched",
                    report.optional_mod_fields_patched
                );
                println!("  Graphics:       {} replaced", report.graphics_replaced);
                println!("  Full-text hook: {}", report.full_text_hooked);
                if report.kibo_hud_deployed {
                    println!("  Kibo HUD mods:  {}", kibo_hud_mods.join(", "));
                }
                println!("  Disable TAA:    {}", report.taa_disabled);
                if let Some(d) = report.mob_distance_value {
                    println!("  Mob distance:   set to {d}");
                }
                if report.news.attempted > 0 {
                    println!(
                        "  News cached:    {}/{} ({} failed)",
                        report.news.cached,
                        report.news.attempted,
                        report.news.failed.len()
                    );
                }
                println!("  Files committed:{}", report.files_committed);
            }
        }
        Command::Restore {
            game_dir,
            state_dir,
        } => {
            let st = state_dir.unwrap_or_else(|| default_state_dir(&game_dir));
            let engine = PatchEngine::new(&game_dir, &st);
            let n = engine.restore()?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "restored": n }))?
                );
            } else {
                println!("Restored {n} original Japanese file(s) byte-for-byte.");
            }
        }
        Command::Recover {
            game_dir,
            state_dir,
        } => {
            let st = state_dir.unwrap_or_else(|| default_state_dir(&game_dir));
            let engine = PatchEngine::new(&game_dir, &st);
            let n = engine.recover()?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "recovered": n }))?
                );
            } else {
                println!("Recovered {n} file(s) from interrupted transaction journal.");
            }
        }
        Command::RepairCache {
            game_dir,
            state_dir,
            purge_unhealable,
            retire_stale_receipt,
            dry_run,
        } => {
            let st = state_dir.unwrap_or_else(|| default_state_dir(&game_dir));
            let engine = PatchEngine::new(&game_dir, &st);
            let report = engine.repair_cache(CacheRepairOptions {
                purge_unhealable,
                retire_stale_receipt,
                dry_run,
            })?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                let prefix = if report.dry_run { "[DRY-RUN] " } else { "" };
                println!(
                    "{prefix}Cache repair summary: {} healed, {} purged, {} skipped, {} pending TempFiles",
                    report.healed.len(),
                    report.purged.len(),
                    report.skipped.len(),
                    report.pending_temp_downloads.len()
                );
                for h in &report.healed {
                    println!(
                        "  HEALED  {} ({} dirty slice(s), crc32=0x{:08x})",
                        h.relative_path, h.dirty_bundles_healed, h.expected_crc32
                    );
                }
                for p in &report.purged {
                    println!("  PURGED  {}", p.relative_path);
                }
                for s in &report.skipped {
                    println!("  SKIPPED {}: {}", s.relative_path, s.reason);
                }
                for t in &report.pending_temp_downloads {
                    println!("  TEMP    {t} (launch game once so YooAsset commits it)");
                }
                if report.receipt_cleanup.attempted {
                    println!(
                        "  RECEIPT retired={} restored={} already_stock={} missing_cache={} superseded={} unresolved={} taa_restored={}",
                        report.receipt_cleanup.retired,
                        report.receipt_cleanup.files_restored,
                        report.receipt_cleanup.files_already_stock,
                        report.receipt_cleanup.missing_cache_skipped,
                        report.receipt_cleanup.superseded_by_update.len(),
                        report.receipt_cleanup.unresolved.len(),
                        report.receipt_cleanup.taa_restored
                    );
                    for u in &report.receipt_cleanup.unresolved {
                        println!("    UNRESOLVED: {u}");
                    }
                }
            }
        }
        Command::SelfTest => {
            let tmp = tempfile::tempdir()?;
            let report = run_synthetic_self_test(tmp.path())?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("Synthetic end-to-end self-test PASSED:");
                println!(
                    "  Gameplay: {}/{} | StaticUI: {} | Startup: {} | CSV: {} | SDK: {} | UI fields: {} | Mod fields: {} | Graphics: {} | FullText: {} | MobDist: {:?}",
                    report.apply_report.gameplay_replaced,
                    report.apply_report.gameplay_total,
                    report.apply_report.static_ui_replaced,
                    report.apply_report.startup_replaced,
                    report.apply_report.csv_replaced,
                    report.apply_report.sdk_replaced,
                    report.apply_report.ui_layout_fields_patched,
                    report.apply_report.optional_mod_fields_patched,
                    report.apply_report.graphics_replaced,
                    report.apply_report.full_text_hooked,
                    report.apply_report.mob_distance_value,
                );
                println!(
                    "  Async shaders toggle: {} | TAA disable+restore: {}",
                    report.async_shaders_after_apply, report.taa_disabled_and_restored_verified
                );
                println!(
                    "  Byte-exact restore:   {} ({} files)",
                    report.byte_exact_restore_verified, report.files_restored
                );
                println!(
                    "  Crash-recovery WAL:   {}",
                    report.interrupted_recovery_verified
                );
                println!("  Kibo HUD hotfix:      {}", report.kibo_hud_verified);
            }
        }
        Command::SelfUpdate { check } => run_self_update(check, cli.json)?,
        Command::Inspect { cmd } => {
            run_inspect(cmd, cli.json)?;
        }
    }
    Ok(())
}

fn current_exe_location() -> ap_core::error::Result<(PathBuf, Option<String>)> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().map(Path::to_path_buf).ok_or_else(|| {
        ap_core::error::PatchError::MissingContent("executable has no parent directory".into())
    })?;
    let name = exe.file_name().map(|n| n.to_string_lossy().into_owned());
    Ok((dir, name))
}

fn run_self_update(check_only: bool, json: bool) -> ap_core::error::Result<()> {
    let result = check_latest_release(env!("CARGO_PKG_VERSION"))?;
    let release = match &result {
        UpdateCheckResult::UpToDate { current, latest } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!("ap-patch v{current} is up to date (latest release v{latest}).");
            }
            return Ok(());
        }
        UpdateCheckResult::UpdateAvailable { current, release } => {
            if check_only {
                if json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!(
                        "Update available: v{current} -> v{} ({})",
                        release.version, release.html_url
                    );
                }
                return Ok(());
            }
            release.clone()
        }
    };

    let (install_dir, exe_name) = current_exe_location()?;
    let zip = download_and_verify_release(&release, |_, detail| {
        if !json {
            eprintln!("{detail}");
        }
    })?;
    let mut outcome = apply_release_zip_to_dir(&zip, &install_dir, exe_name.as_deref())?;
    outcome.version = release.version.clone();
    if json {
        println!("{}", serde_json::to_string_pretty(&outcome)?);
    } else {
        println!(
            "Updated to v{} in {} ({} files). Restart ap-patch to use the new version.",
            outcome.version,
            install_dir.display(),
            outcome.updated_files.len()
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    if let Ok((dir, _)) = current_exe_location() {
        cleanup_stale_update_files(&dir);
    }
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kibo_hud(args: &[&str]) -> KiboHudOptions {
        let base = ["ap-patch", "apply", "--game-dir", "g", "--zip", "z"];
        match Cli::try_parse_from(base.iter().chain(args)).unwrap().cmd {
            Command::Apply { kibo_hud, .. } => kibo_hud.into(),
            _ => panic!("not parsed as apply"),
        }
    }

    #[test]
    fn a_kibo_hud_range_enables_only_its_own_mod() {
        assert_eq!(kibo_hud(&[]), KiboHudOptions::default());
        assert_eq!(
            kibo_hud(&["--kibo-capture-book-range-m", "800", "--kibo-egg-hud"]),
            KiboHudOptions {
                capture_book: true,
                capture_book_range_m: 800,
                egg_hud: true,
                ..KiboHudOptions::default()
            }
        );
    }
}
