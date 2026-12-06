mod file;
mod text;
mod texture;
mod typetree;

pub const CLASS_TEXTURE2D: i32 = 28;
pub const CLASS_GAME_OBJECT: i32 = 1;
pub const CLASS_TEXT_ASSET: i32 = 49;
pub const CLASS_MONO_BEHAVIOUR: i32 = 114;
pub const CLASS_ASSET_BUNDLE: i32 = 142;
pub const CLASS_RECT_TRANSFORM: i32 = 224;

pub const SERIALIZED_VERSION_22: u32 = 22;
pub const TARGET_WIN64: u32 = 19;

pub(crate) fn align4(n: usize) -> usize {
    (n + 3) & !3
}

pub(crate) fn align8(n: usize) -> usize {
    (n + 7) & !7
}

pub use file::{
    encode_assetbundle_object, resolve_assetbundle_container_path_ids, SerializedFile,
    SerializedObject, SerializedType, TypeTreeNode,
};
pub use text::{
    decode_text_asset, encode_text_asset, parse_unity_aligned_string, patch_csv_text_asset,
    patch_static_ui_table, write_unity_aligned_string,
};
pub(crate) use text::{patch_packed_startup_csv, patch_sdk_text_asset};
pub use texture::{apply_bc3_graphic_patch, apply_graphic_patch_in_bundle};
#[cfg(test)]
pub(crate) use typetree::tests::hud_file;
pub use typetree::{
    apply_full_text_camera_hook, apply_grouped_object_edits, apply_object_field_patch,
    build_cshotfix_camera_calls_payload, find_hud_uid_text_components, hide_text_component,
    map_typetree_fields, resolve_unique_field, zero_component_rect_transform_scale,
    zero_text_component_alpha, FieldLookup, FieldSpan,
};
