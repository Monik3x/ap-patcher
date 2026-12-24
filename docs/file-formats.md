# File formats

This is the reference for the binary formats, hashes, and ciphers that `crates/ap-core` reads and writes. Each section names the module that implements it.

Each section is tagged with how far it has been checked:

- **Pack-verified**: matches the published Lani27 data packs (`english-data.zip`, `channel.json`, `languages.json`) and the live JP news pages.
- **Client-verified**: also checked against files from an installed Azur Promilia JP PC client (`1.0.2`) and the official Yostar launcher's size check.

## 1. Protected IL2CPP metadata (`global-metadata.dat`) — client-verified

Implemented in `codec.rs`.

- **Container header** (`0x148` bytes):
  - `0x000..0x004`: magic `0x1357feda` (`u32 LE`)
  - `0x004..0x008`: payload byte length (`u32 LE`)
  - `0x008..0x108`: 256-byte lookup table
  - `0x108..0x148`: 64-byte schedule of per-round operations
  - `0x148..`: encrypted payload
- **Decoding**: every 64-byte block, and any partial trailing block, runs all 64 scheduled rounds. Each round emulates a short x86-64 handler in `GameAssembly.dll`, selected through a 256-entry jump table, with the lookup table and block as operands. Emulation is capped at 50 instructions per round.
- **Decoded payload**: 8-byte ASCII magic `CODEPHIL`, then standard IL2CPP v31 metadata (`sanity = 0xFAB11BAF`, `version = 31`).
- **Header tables** used by the patcher (byte offset = `word_index * 4`, each entry `offset: u32 LE`, `size: u32 LE`):
  - `stringLiteral`: word `2`
  - `stringLiteralData`: word `4`
  - `fieldDefaultValues`: word `0x10`
  - `fieldDefaultValueData`: word `0x12`
  - `typeDefinitions`: word `0x28` (stride `0x58`, `byval` at `+0x08`, `fieldStart` at `+0x20`)
  - `fieldRefs`: word `0x2e` (stride `8`, `typeIndex` at `+0x00`, `fieldOffset` at `+0x04`)
- **Runtime keys**: the MMap AES-256 key and IV, the UnityCN AES-128 key, and the PlayerPrefs XOR key are recovered from the decoded metadata using the tokens in `mapping.profiles[]`. No game keys are hard-coded.

## 2. MMap archive cipher (`vstring.bytes`, `table_data.bytes`) — client-verified

Implemented in `codec.rs`.

- `0x0000..0x0004`: archive version (`u32 LE`), must be `1`.
- `0x0004..0x0008`: encrypted key-table length (`u32 LE`), must be `0x1010` (4,096 + 16).
- `0x0008..0x1018`: AES-256-CBC (PKCS#7) ciphertext of a 4,096-byte XOR key table.
- `0x1018..`: payload XORed in place with `key_table[(key_table[(pos >> 12) & 0xff] + pos) & 0xfff]`.

## 3. VString pool (`vstring-absolute-v1`) — client-verified

Implemented in `vstring.rs`.

- The decrypted buffer keeps the `0x1018`-byte MMap header.
- At `0x1018`, a 24-byte hash region header: `hash_region_size`, `self_off` (`0x1018`), `buckets_off` (`0x1030`), `entries_off` (`0x1030 + bucket_count * 4`), `bucket_count`, `string_count` (all `u32 LE`).
- `0x1030..entries_off`: `bucket_count` absolute `u32 LE` offsets (`0` = empty). Each points to `[u32 count][count × (u64 hash, u32 id)]`.
- Hash: **SpookyHashV2 64-bit**, seeds `0, 0`. Test vectors: empty input `0x232706fc6bf50919`; 191 × `'a'` `0x3558b3f73df840b3`; 192 × `'a'` `0x0508209d05251212`. Bucket index is `hash % bucket_count`.
- JP client `Assets/` records may be bucketed by the ASCII-lowercased path while the stored text keeps its original spelling. Lookup still compares stored bytes.
- Text region header at `0x1018 + hash_region_size` (20 bytes): `text_region_size`, `text_self_off`, `offsets_table_off`, `strings_data_off`, `string_count`.
- `offsets_table_off`: `string_count` absolute `u32 LE` offsets to `[i32 LE length][UTF-8 bytes]` records. Length `-1` is a null slot.
- **Patching rule**: untouched bytes and buckets are preserved verbatim. New strings and rewritten buckets are appended at the tail, and only touched bucket slots change.

## 4. MMap tables (`LRGB1001`) and gameplay context keys — client-verified

Implemented in `mmap_table.rs` and `hash.rs`.

- `table_data.bytes` keeps the `0x1018`-byte MMap header. At `0x1018` sits the base table directory: `u32 LE count`, then `count × [u32 LE name_len][UTF-8 name][u32 LE absolute offset]` (including `game_const`). It is followed by `locale_count: u32 LE` and `locale_count × [u32 LE locale_len][UTF-8 locale][table directory]` (including `jp`).
- Each table offset starts with `[u32 LE table_size]` followed by `LRGB1001...`.
- **Gameplay catalog key**:
  1. Group all rows across the `jp` tables by shared `vstring_id`.
  2. Collect the unique `(table_name, row_id_decimal)` pairs, sorted.
  3. Serialize the UTF-8 JSON `["<jp_text>", [["<table_name>", "<row_id>"], ...]]` with `", "` separators.
  4. Take the lowercase hex SHA-256 of those bytes.
- **Mob render distance** (`--mob-distance`):
  - Reads the 3-column `game` constants table (`title_vid`, `type_vid == "list<int>"`, `value_vid`; LRGB header strings use `0x16 <u8 len> <utf8>`) for four ground profiles (`BIG_WORLD_AOI2D_{LOW,MIDDLE,HIGH,BEST}_PC`) and four fly profiles (`..._PCFly`).
  - Each value must be exactly 15 pipe-delimited integers, with the first five in `1..=1000`.
  - Writes `max(ground[0..4][0..5]) + delta` (`delta` in `0..=250`) into `[0..5]` of all eight profiles and preserves `[5..15]`.

## 5. YooAsset 2.3.1 manifests — client-verified

Implemented in `yooasset.rs`.

- Strings are prefixed by a `u16 LE` byte length.
- Manifest search locations (cache before shipped): `<data_dir>/.res/<pkg>/ManifestFiles/`, `<data_dir>/.res/<pkg>/`, `<data_dir>/StreamingAssets/.res/<pkg>/ManifestFiles/`, and `<data_dir>/StreamingAssets/.res/<pkg>/`.
- Package contents:
  - `vstring.bytes`: `raw_base_package`
  - `table_data.bytes`: `raw_streaming_package`
  - Static UI, UI layouts, optional mods, BC3/sparse graphics, full-text camera prefabs: `default_package` (packed `.r` archives)
  - Packed startup CSV (`updatableBuiltInLangString.csv`): `static_package`
  - Built-in startup CSV and Japanese SDK strings: `AzurPromiliaJP_Data/resources.assets`
- The companion `.hash` file holds the lowercase hex MD5 of the `.bytes` manifest.
- Bytes after the parsed records are preserved on rewrite. Both build pipelines end with `bundle_deps`, `extra_records`, and `pack_files` (48 bytes per pack record).
- **Pack filenames**: each 48-byte pack record encodes the exact `.r` filename in `raw_fields[0x00..0x10]` as two `u64 LE` words `(u_hi, u_lo)`, read as `n = u_hi * 38^12 + u_lo` in base 38 with the 1-indexed alphabet `['\0', '0'..='9', 'a'..='z', '.']`. `raw_fields[0x10..0x20]` holds the stem without `.r`. This matched 40,096 of 40,096 records across all five packages.
- **Receipts and health**: `gameplay-installed.json` records `assembly_sha256`, the active `package_versions`, and the modified sub-bundle `patched_slices`. Older receipts infer package versions from recorded `manifest_<package>` paths and report `Unknown` drift when evidence is incomplete. `inspect health` is read-only: it never creates `.ap-patcher-state` or `.ap-patcher.lock`, resolves archives by exact filename with cache-over-shipped precedence, and checks whether CRC-mismatched cache packs can be healed from `.ap-patcher-state/originals/*.bak`.
- **Cache repair**: `repair-cache` keeps its own `cache-repair-transaction.json` journal and `repair-backups/` preimages under `.ap-patcher.lock`. Cache healing and `--purge-unhealable` stay strictly inside junction-checked `.res/<pkg>/BundleFiles/` (never deleting or healing `StreamingAssets/`), and `--retire-stale-receipt` preflights before touching any file: it restores verified original backups for files still matching `patched_sha256` (including receipt-owned `StreamingAssets/` files) while leaving game-updated files untouched and retaining the receipt if any backup is missing or corrupt.

## 6. UnityFS v7/v8, UnityCN, and launcher size checks — client-verified

Implemented in `unityfs.rs` and `codec.rs`.

- Standard UnityFS header, blocks info, and directory nodes, with uncompressed, LZ4/LZ4HC, and LZMA blocks.
- Every block must lie between the header and the end of the block data, which stops before a trailing blocks-info section (`flags & 0x80`). All block ranges are checked before any block is decompressed. A block may not declare more output than 255× (LZ4) or 16,384× (LZMA) its compressed size, and the LZMA decoder never allocates a dictionary over 64 MiB. Directory nodes must lie within the decompressed stream and must not overlap.
- **UnityCN** (`flags & 0x1400 != 0`): 70-byte (`0x46`) header. `hdr[0x25..0x35] XOR AES-128-ECB(key, hdr[0x35..0x45])` must match `#$manjuuunity*!@`, and `hdr[0x04..0x14] XOR AES-128-ECB(key, hdr[0x14..0x24])` unpacks into 32 nibbles: a 16-nibble decryption S-box permutation followed by a 16-nibble 4×4 transposed key matrix.
- **LZ4 block cipher**: `token_idx` starts at `block_index`. Each LZ4 sequence transforms its control byte using `token_idx`, increments `token_idx` by 1, then initializes `sub_idx = token_idx` and advances `sub_idx` across that sequence's extended literal-length bytes, 2-byte match offset, and extended match-length bytes without feeding back into `token_idx`. Raw literal bytes and untouched bundles are returned byte-for-byte without re-encoding.
- **Launcher size check**: the Yostar launcher's `LocalGameStartCheck` compares on-disk sizes with `manifest.json` for `resources.assets`, `boot.config`, and every `StreamingAssets/.res/` archive. Any mismatch triggers a repair. To keep sizes exact:
  - `SerializedFile::serialize_preserving_layout` patches objects in place when they fit, and `serialize_exact_size` repacks and zero-pads `resources.assets` to its original length when they don't.
  - `UnityFsBundle::rebuild_to_fit` keeps untouched blocks verbatim, recompresses dirty blocks with LZ4HC (keeping UnityCN encryption), pads to the original slot size, and falls back to unencrypted LZMA for dirty or largest blocks when LZ4HC overflows.
  - When a patched bundle still can't fit (for example, reviewed English artwork), `StreamingAssets/` is left untouched. An expanded copy of the archive goes to `AzurPromiliaJP_Data/.res/<pkg>/BundleFiles/<pack>.r`, which YooAsset reads first and the launcher doesn't check, and only `.res/<pkg>/ManifestFiles/*.bytes` and `.hash` are updated.
- `ap-patch inspect manifest-diff` and the GUI size check use the same read-only comparison.

## 7. Unity `SerializedFile` v22 and TypeTrees — client-verified

Implemented in `serialized/`.

- TypeTree node string offsets (`0x80000000` common-string references) and the raw string buffer are preserved verbatim on serialization.
- Ambiguous TypeTree field paths are rejected.
- Object slots must not overlap. This is checked before any object payload is copied.
- `static_ui` targets resolve through class-142 `AssetBundle.m_Container` (case-insensitive asset path, `m_FileID == 0`).
- `StaticText` stores aligned name and version strings after its 28-byte MonoBehaviour header, then a list of aligned key/value pairs. When the path hash isn't in the catalog, row IDs and Japanese source digests must identify a single catalog namespace.
- A community overlay entry must match the Japanese source digest and, when given, the digest of the English reference. Outdated entries fall back to the current English text.
- UI layouts (checked by `bindings_match`) and selected optional mods (`scope == "current"`) are grouped per `(package, asset, path_id)`, so several edits to one object compose, `source_sha256` is checked once, and conflicting field writes are rejected. For `hide_hud_uid`, upstream's `m_Enabled: 1 -> 1` no-op on `txt_uid` is normalized to `1 -> 0`, its text alpha fields are zeroed in place, and the `m_LocalScale` of the one `RectTransform` that shares its GameObject is set to zero. The in-game HUD uses a second copy of this module baked into `Assets/ResourcesAssets/Scene/Prefab/[Game UI Root].prefab` (`NetworkInfo/moduleNetworkInfo/txt_uid`), which the mapping does not target. The patcher finds that copy as the only `txt_uid` whose parent also has `txt_net` and `imgNet` children, and hides its text the same way. Apply fails if the asset or label is missing or ambiguous.
- Textures: full BC3 replacement and sparse reviewed patches for `texture_format` 4 (`RGBA32`), 10 (`BC1`), and 12 (`BC3`), with root path ID, class, and SHA-256 checks. Handles inline `image data` and `.resS` streams referenced by `Texture2D.m_StreamData`.
- `full_text_camera` requires the `GameAssembly.dll` digest to match and the managed HybridCLR helper (`Assembly-CSharp.dll` and `hotfix_manifest.xml`) to be present under `LocalLow/YostarJP/AzurPromiliaJP/CodeRes/HybridCLR/HotfixDlls/`. This repository doesn't ship that helper.
- **Kibo HUD hotfix**: the same prefab hook and digest check, but the assemblies come from this project. `crates/ap-core/hotfix/*.cs` is compiled at build time with the .NET Framework 4 `csc.exe` (or `AP_CSC`), and every game type is looked up by name at runtime. Four fixed files go into `LocalLow\YostarJP\AzurPromiliaJP\CodeRes\HybridCLR\HotfixDlls\`:
  1. `Assembly-CSharp.dll`: a loader shim with one `MethodDef`, `CsHotfix.ApplyHotfix2`, that references only `mscorlib` and `UnityEngine.CoreModule`.
  2. `ApPatcher.KiboHud.dll`: the runtime with all three mods, which the shim loads as an interpreted assembly through `Assembly.Load(byte[])`. It references `mscorlib`, `UnityEngine.CoreModule`, and `UnityEngine.UIModule`.
  3. `hotfix_manifest.xml`: tells the game to replace `CsHotfix.ApplyHotfix2` with the shim's version.
  4. `ap-kibo-hud.json`: a flat object with `hud_range`, `hud_range_m` (50–50000), `capture_book`, `capture_book_range_m` (50–6000), `egg_hud`, `egg_hud_range_m` (50–50000), and `debug_log`.
- **One hotfix slot**: the game loads one `Assembly-CSharp.dll` hotfix, so the Kibo HUD mods and full text exclude each other. `LocalLow` is also shared by every install of the game for that Windows user. If `ap-patcher` Kibo HUD files are already there but the current game root has no receipt for them (left over, or owned by another install), apply refuses instead of adopting or overwriting them. `--full-text` does not accept `ap-patcher`'s own shim as the external helper.
- **Egg HUD languages**: rarity colors and element egg icons come from numeric table IDs and work in every language. Purple outlines for special eggs and species portraits (which replace the egg icon) are parsed from localized display names, and only Chinese, Japanese, and English text is recognized. Other languages still show rarity colors and egg icons.

## 8. News cache, settings, and transactions — pack-verified

Implemented in `news.rs`, `settings.rs`, and `tx.rs`.

- **BestHTTP `HTTPCache` v3**, rooted at `%USERPROFILE%\AppData\LocalLow\YostarJP\AzurPromiliaJP`:
  - The index at `<root>\Library` holds a `u32 LE` version (`3`), an `i64 LE` timestamp, a `u32 LE` entry count, and varint-prefixed URL records (`body_length`, `mapped_name`, `etag`, `last_modified`).
  - Each response lives at `<root>\HTTPCache\<MAPPED_NAME_UPPER_HEX>` (ID `10` → `HTTPCache\A`) as a complete `HTTP/1.1 200 OK` response with validators and a UTF-8 HTML body.
  - Updates validate the whole batch first, allocate new mapped IDs so existing responses survive a failure, publish `Library` atomically, and read everything back.
  - Publishing and recovery from `Library.ap_backup` both hold an exclusive OS lock on `<root>\Library.ap_lock`, so recovery can't remove a backup that a concurrent update just wrote.
- **DX11 async shaders**: `boot.config` is replaced transactionally, preserving its exact original byte length on apply and restoring its original bytes (or absence) across restore and recovery.
- **Disable TAA**: reads the active `lastUid` on every apply, records the original `setting_{uid}_36_h...` and `setting_{uid}_42_h...` values in the journal before writing `HKCU\Software\YostarJP\AzurPromiliaJP`, then writes `"1\0"` (`REG_BINARY`, XOR + Base64).
- **Transactions**: an exclusive OS lock on `.ap-patcher.lock` (released by the OS if the process dies). Reused `<sha>.bak` backups are verified by SHA-256 before any write. Target paths have one accepted spelling: `.`, empty, `:`, and trailing dot or space segments are rejected, and duplicates are matched case-insensitively on Windows. `originals/` and every `.bak` inside it must be real files and directories inside the state directory, not links or junctions. `gameplay-transaction.json` records `originally_absent`, `original_sha256`, `pre_tx_sha256`, and `patched_sha256` for every file, plus TAA backups. Files are replaced with `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`. The receipt and journal stay until both file and settings restoration succeed.
- **Kibo HUD files** live outside the game root, so the journal and receipt track them in a separate optional `hotfix_backup`: the absolute `HotfixDlls` path, how many of its three directory levels were created, and per file the same digests and `.bak` name as game files. Only the four fixed file names (`ap-kibo-hud.json`, `ApPatcher.KiboHud.dll`, `Assembly-CSharp.dll`, `hotfix_manifest.xml`) described in section 7 are accepted. Neither the files nor `CodeRes/HybridCLR/HotfixDlls` may be links or junctions. A file changed by something else stops apply and restore before any write. Turning the mods off, restoring, recovering, or retiring a stale receipt puts back files that existed before and removes the rest.

## 9. External translation packs (`ap-external-source-v1`)

Implemented in `sources/`.

- Every non-Lani27 source compiles into a gzip JSON overlay, `<source>-<lang>.source-pack.json.gz` (`format = "ap-external-source-v1"`, `schema = 1`). Lani27's `english-data.zip` still provides asset discovery, decryption profiles, size preservation, optional mods, and fallback rows.
- Git-hosted sources sync the commit pinned in their descriptor (`pinned_commit`). `ap-patch sync --unpinned` syncs the current `main` head instead, and the sync report records which was used.
- Sources and their match keys:
  - **`lani27`** (`en`, `de`, `es`, `fr`, `id`, `pt-BR`): `english-data.zip` from `channel.json` and hosted `.language-pack.json.gz` overlays from `languages.json`, each checked by SHA-256.
  - **`kibotl`** (`en`, `ru`): commit zipball joining `official/` and `translations/` JSONL into per-row `gameplay_by_table_row` (`<table_name>:<row_key>` + Japanese SHA-256), unambiguous `by_source_sha256`, `static_ui_by_entry_id`, and `startup_by_key`.
  - **`ph1-st`** (`en`): `english/{strings.translatable.jsonl,strings.extra.jsonl,ui_text.json,startup_text.json}` mapped to `gameplay_by_vstring_id` (with source SHA-256), `by_source_sha256`, `static_ui_by_entry_id`, and `startup_by_key`.
  - **`kowa-lski`** (`en`): `jp-en.jsonl` plus eight editorial override layers compiled into exact-Japanese `by_source_sha256` and `startup_by_key`.
  - **`ruza-lang`** (`en`, `id`): `patches/full-<lang>-*.json` and `patches/static-ui-<lang>-*.json` mapped to `gameplay_by_vstring_id` and `static_ui_by_entry_id`, guarded by five JP VString anchors (`1504642`, `1504654`, `1504660`, `1519035`, `1558043`) that fail loudly if a game update renumbers pool IDs.
- `parse_overlay_gz` accepts both community language packs and external source packs. `CatalogIndex::bindings_match` re-checks UI layout and artwork bindings against the active overlay, and every patched file goes through the same size-preserving, journaled, read-back-verified pipeline.
