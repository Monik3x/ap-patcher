use super::{
    align4, write_unity_aligned_string, SerializedFile, TypeTreeNode, CLASS_GAME_OBJECT,
    CLASS_MONO_BEHAVIOUR, CLASS_RECT_TRANSFORM,
};
use crate::catalog::{FieldKind, FullTextCameraSpec, TypedFieldEdit, UnityObjectPatch};
use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;
use std::collections::HashMap;

/// Flattened field span inside an object's serialized binary blob, produced by TypeTree traversal.
#[derive(Debug, Clone)]
pub struct FieldSpan {
    pub type_name: String,
    pub offset: usize,
    pub size: usize,
}

/// Lookup result for a flattened TypeTree field path; tracks ambiguity explicitly so duplicate
/// paths can never silently overwrite the wrong field.
#[derive(Debug, Clone)]
pub enum FieldLookup {
    Unique(FieldSpan),
    Ambiguous,
}

fn subtree_end(nodes: &[TypeTreeNode], idx: usize) -> usize {
    let base_level = nodes[idx].level;
    let mut i = idx + 1;
    while i < nodes.len() && nodes[i].level > base_level {
        i += 1;
    }
    i
}

fn direct_children(nodes: &[TypeTreeNode], idx: usize) -> Vec<usize> {
    let end = subtree_end(nodes, idx);
    let Some(target_level) = nodes[idx].level.checked_add(1) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (i, node) in nodes.iter().enumerate().take(end).skip(idx + 1) {
        if node.level == target_level {
            out.push(i);
        }
    }
    out
}

fn record_span(spans: &mut HashMap<String, FieldLookup>, path: String, span: FieldSpan) {
    match spans.get_mut(&path) {
        Some(existing) => *existing = FieldLookup::Ambiguous,
        None => {
            spans.insert(path, FieldLookup::Unique(span));
        }
    }
}

pub fn resolve_unique_field<'a>(
    spans: &'a HashMap<String, FieldLookup>,
    path: &str,
) -> Result<&'a FieldSpan> {
    match spans.get(path) {
        Some(FieldLookup::Unique(span)) => Ok(span),
        Some(FieldLookup::Ambiguous) => Err(PatchError::Format(format!(
            "TypeTree field '{path}' is ambiguous"
        ))),
        None => Err(PatchError::Format(format!(
            "TypeTree field '{path}' not found"
        ))),
    }
}

/// Walk an object's serialized bytes according to its `TypeTreeNode` slice and record
/// dotted field paths (including `[i]` array indexing) to unique or ambiguous byte spans.
pub fn map_typetree_fields(
    nodes: &[TypeTreeNode],
    data: &[u8],
) -> Result<HashMap<String, FieldLookup>> {
    if nodes.is_empty() {
        return Ok(HashMap::new());
    }
    let mut spans = HashMap::new();
    let mut pos = 0usize;
    let mut budget = 1_000_000usize;
    walk_node(nodes, 0, "", data, &mut pos, &mut spans, &mut budget)?;
    Ok(spans)
}

fn primitive_byte_size(node: &TypeTreeNode) -> usize {
    match node.type_name.as_str() {
        "bool" | "SInt8" | "UInt8" | "char" => 1,
        "SInt16" | "UInt16" | "short" | "unsigned short" => 2,
        "int" | "SInt32" | "UInt32" | "unsigned int" | "float" => 4,
        "SInt64" | "UInt64" | "long long" | "unsigned long long" | "double" => 8,
        _ => node.byte_size.max(0) as usize,
    }
}

fn walk_node(
    nodes: &[TypeTreeNode],
    idx: usize,
    prefix: &str,
    data: &[u8],
    pos: &mut usize,
    spans: &mut HashMap<String, FieldLookup>,
    budget: &mut usize,
) -> Result<()> {
    let node = &nodes[idx];
    let path = if idx == 0 {
        String::new()
    } else if prefix.is_empty() {
        node.name.clone()
    } else {
        format!("{prefix}.{}", node.name)
    };
    walk_node_at_path(nodes, idx, path, data, pos, spans, budget)
}

fn walk_node_at_path(
    nodes: &[TypeTreeNode],
    idx: usize,
    path: String,
    data: &[u8],
    pos: &mut usize,
    spans: &mut HashMap<String, FieldLookup>,
    budget: &mut usize,
) -> Result<()> {
    if *budget == 0 {
        return Err(PatchError::Format(
            "TypeTree traversal budget exceeded".into(),
        ));
    }
    *budget -= 1;

    let node = &nodes[idx];
    let align_after = (node.meta_flag & 0x4000) != 0;
    let start = *pos;
    let children = direct_children(nodes, idx);

    if node.type_name == "string" {
        if *pos + 4 > data.len() {
            return Err(PatchError::Format(format!(
                "truncated string length at '{path}'"
            )));
        }
        let len = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()) as usize;
        *pos += 4;
        if *pos + len > data.len() {
            return Err(PatchError::Format(format!(
                "truncated string body at '{path}'"
            )));
        }
        *pos += len;
        *pos = align4(*pos);
        if !path.is_empty() {
            record_span(
                spans,
                path,
                FieldSpan {
                    type_name: node.type_name.clone(),
                    offset: start,
                    size: *pos - start,
                },
            );
        }
        return Ok(());
    }

    let is_array = ((node.type_flags & 1) != 0
        || node.type_name == "Array"
        || node.type_name == "TypelessData")
        && children.len() == 2
        && nodes[children[0]].name == "size";
    if is_array {
        if *pos + 4 > data.len() {
            return Err(PatchError::Format(format!(
                "truncated Array size at '{path}'"
            )));
        }
        let count = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()) as usize;
        *pos += 4;
        let elem_idx = children[1];
        let elem_is_leaf = direct_children(nodes, elem_idx).is_empty();
        let elem_sz = primitive_byte_size(&nodes[elem_idx]);
        let elem_aligned = (nodes[elem_idx].meta_flag & 0x4000) == 0 || elem_sz.is_multiple_of(4);

        if elem_is_leaf
            && elem_sz > 0
            && elem_aligned
            && (node.type_name == "TypelessData" || count > 16)
        {
            let total = count
                .checked_mul(elem_sz)
                .ok_or_else(|| PatchError::Format("Array payload overflow".into()))?;
            if *pos + total > data.len() {
                return Err(PatchError::Format(format!(
                    "truncated Array payload at '{path}'"
                )));
            }
            *pos += total;
        } else {
            if count > 1_000_000 {
                return Err(PatchError::Format(format!(
                    "oversized Array count {count} at '{path}'"
                )));
            }
            let base_prefix = path.strip_suffix(".Array").unwrap_or(&path);
            for i in 0..count {
                let elem_path = format!("{base_prefix}[{i}]");
                walk_node_at_path(nodes, elem_idx, elem_path, data, pos, spans, budget)?;
            }
        }
        if align_after {
            *pos = align4(*pos);
        }
        if !path.is_empty() {
            record_span(
                spans,
                path,
                FieldSpan {
                    type_name: node.type_name.clone(),
                    offset: start,
                    size: *pos - start,
                },
            );
        }
        return Ok(());
    }

    if children.is_empty() {
        let sz = primitive_byte_size(node);
        if *pos + sz > data.len() {
            return Err(PatchError::Format(format!(
                "truncated primitive field '{path}'"
            )));
        }
        *pos += sz;
        if !path.is_empty() {
            record_span(
                spans,
                path,
                FieldSpan {
                    type_name: node.type_name.clone(),
                    offset: start,
                    size: sz,
                },
            );
        }
        if align_after {
            *pos = align4(*pos);
        }
        return Ok(());
    }

    for &c in &children {
        walk_node(nodes, c, &path, data, pos, spans, budget)?;
    }
    if align_after {
        *pos = align4(*pos);
    }
    if !path.is_empty() {
        record_span(
            spans,
            path,
            FieldSpan {
                type_name: node.type_name.clone(),
                offset: start,
                size: *pos - start,
            },
        );
    }
    Ok(())
}

/// Apply a grouped set of typed field edits to a single Unity object.
/// Verifies `source_sha256` ONCE before any edit, rejects conflicting writes to the same field
/// path, rejects ambiguous TypeTree paths, and commits atomically into `sf.objects[idx].data`.
pub fn apply_grouped_object_edits(
    sf: &mut SerializedFile,
    path_id: i64,
    class_id: i32,
    expected_source_sha256: &str,
    edits: &[TypedFieldEdit],
) -> Result<usize> {
    let idx = sf
        .objects
        .iter()
        .position(|o| o.path_id == path_id)
        .ok_or_else(|| PatchError::Format(format!("object path_id={path_id} not found")))?;
    let actual_class = sf.object_class_id(&sf.objects[idx]).unwrap_or(-1);
    if actual_class != class_id {
        return Err(PatchError::Format(format!(
            "object path_id={path_id} class_id mismatch: expected {class_id}, got {actual_class}"
        )));
    }
    let actual_sha = sha256_hex(&sf.objects[idx].data);
    if actual_sha != expected_source_sha256 {
        return Err(PatchError::ChecksumMismatch {
            target: format!("SerializedObject(path_id={path_id})"),
            expected: expected_source_sha256.to_string(),
            actual: actual_sha,
        });
    }

    // Detect conflicting edits targeting the same field path
    let mut seen: HashMap<&str, &TypedFieldEdit> = HashMap::new();
    let mut unique_edits: Vec<&TypedFieldEdit> = Vec::with_capacity(edits.len());
    for edit in edits {
        if let Some(prev) = seen.get(edit.path.as_str()) {
            if prev.kind != edit.kind || prev.before != edit.before || prev.after != edit.after {
                return Err(PatchError::Mod(format!(
                    "conflicting field edits on object path_id={path_id} field '{}'",
                    edit.path
                )));
            }
            continue;
        }
        seen.insert(edit.path.as_str(), edit);
        unique_edits.push(edit);
    }

    let nodes = sf.types[sf.objects[idx].type_index as usize].nodes.clone();
    let spans = map_typetree_fields(&nodes, &sf.objects[idx].data)?;

    let mut working = sf.objects[idx].data.clone();
    for edit in &unique_edits {
        apply_single_field_edit(&mut working, &spans, edit)?;
    }
    sf.objects[idx].data = working;
    Ok(unique_edits.len())
}

pub fn apply_object_field_patch(
    sf: &mut SerializedFile,
    patch: &UnityObjectPatch,
) -> Result<usize> {
    apply_grouped_object_edits(
        sf,
        patch.path_id,
        patch.class_id,
        &patch.source_sha256,
        &patch.fields,
    )
}

/// Zero TMP/Graphic alpha fields (`m_Color.a`, `m_fontColor.a`, and `m_fontColor32.rgba` alpha
/// byte) in place on a verified `MonoBehaviour` text object if uniquely present in its TypeTree.
pub fn zero_text_component_alpha(sf: &mut SerializedFile, path_id: i64) -> Result<bool> {
    let Some(idx) = sf.objects.iter().position(|o| o.path_id == path_id) else {
        return Ok(false);
    };
    let nodes = sf.types[sf.objects[idx].type_index as usize].nodes.clone();
    let spans = map_typetree_fields(&nodes, &sf.objects[idx].data)?;
    let data = &mut sf.objects[idx].data;
    let mut changed = false;

    for float_path in ["m_Color.a", "m_fontColor.a"] {
        if let Some(FieldLookup::Unique(span)) = spans.get(float_path) {
            if span.size == 4 && data[span.offset..span.offset + 4] != 0.0f32.to_le_bytes() {
                data[span.offset..span.offset + 4].copy_from_slice(&0.0f32.to_le_bytes());
                changed = true;
            }
        }
    }
    if let Some(FieldLookup::Unique(span)) = spans.get("m_fontColor32.rgba") {
        if span.size == 4 && data[span.offset + 3] != 0 {
            data[span.offset + 3] = 0;
            changed = true;
        }
    }
    Ok(changed)
}

fn read_string_field(
    spans: &HashMap<String, FieldLookup>,
    data: &[u8],
    path: &str,
) -> Option<String> {
    let Some(FieldLookup::Unique(span)) = spans.get(path) else {
        return None;
    };
    let len = u32::from_le_bytes(data.get(span.offset..span.offset + 4)?.try_into().ok()?) as usize;
    let bytes = data.get(span.offset + 4..span.offset + 4 + len)?;
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// Find the text components of the network-info HUD UID label: the GameObject named `txt_uid`
/// whose parent also has `txt_net` and `imgNet` children. The label exists both in
/// `moduleNetworkInfo.prefab` and baked into `[Game UI Root].prefab`, which is the copy the
/// in-game HUD shows. Returns an empty list when the file has no such label and errors when
/// more than one matches.
pub fn find_hud_uid_text_components(sf: &SerializedFile) -> Result<Vec<i64>> {
    let mut names: HashMap<i64, String> = HashMap::new();
    let mut parents: HashMap<i64, i64> = HashMap::new();
    let mut rect_owner: HashMap<i64, i64> = HashMap::new();
    let mut texts: Vec<(i64, i64)> = Vec::new();
    for obj in &sf.objects {
        let ty = &sf.types[obj.type_index as usize];
        if !matches!(
            ty.class_id,
            CLASS_GAME_OBJECT | CLASS_RECT_TRANSFORM | CLASS_MONO_BEHAVIOUR
        ) {
            continue;
        }
        let spans = map_typetree_fields(&ty.nodes, &obj.data)?;
        match ty.class_id {
            CLASS_GAME_OBJECT => {
                if let Some(name) = read_string_field(&spans, &obj.data, "m_Name") {
                    names.insert(obj.path_id, name);
                }
            }
            CLASS_RECT_TRANSFORM => {
                let go = read_i64_field(&spans, &obj.data, "m_GameObject.m_PathID")?;
                let father = read_i64_field(&spans, &obj.data, "m_Father.m_PathID")?;
                rect_owner.insert(obj.path_id, go);
                parents.insert(go, father);
            }
            _ => {
                if spans.contains_key("m_text") {
                    let go = read_i64_field(&spans, &obj.data, "m_GameObject.m_PathID")?;
                    texts.push((obj.path_id, go));
                }
            }
        }
    }
    let named = |name: &str| -> Vec<i64> {
        names
            .iter()
            .filter(|(_, n)| n.as_str() == name)
            .map(|(go, _)| *go)
            .collect()
    };
    let has_sibling = |father: i64, name: &str| {
        named(name)
            .iter()
            .any(|go| parents.get(go) == Some(&father))
    };
    let labels: Vec<i64> = named("txt_uid")
        .into_iter()
        .filter(|go| {
            parents.get(go).is_some_and(|father| {
                rect_owner.contains_key(father)
                    && has_sibling(*father, "txt_net")
                    && has_sibling(*father, "imgNet")
            })
        })
        .collect();
    match labels.as_slice() {
        [] => Ok(Vec::new()),
        [label] => {
            let mut found: Vec<i64> = texts
                .iter()
                .filter(|(_, go)| go == label)
                .map(|(pid, _)| *pid)
                .collect();
            found.sort_unstable();
            if found.is_empty() {
                return Err(PatchError::Format(format!(
                    "HUD UID GameObject path_id={label} has no text component"
                )));
            }
            Ok(found)
        }
        _ => Err(PatchError::Format(format!(
            "found {} network-info HUD UID labels in one file",
            labels.len()
        ))),
    }
}

/// Hide a text component in place: `m_Enabled = 0`, zero alpha, and zero scale on its
/// `RectTransform`.
pub fn hide_text_component(sf: &mut SerializedFile, path_id: i64) -> Result<bool> {
    let Some(idx) = sf.objects.iter().position(|o| o.path_id == path_id) else {
        return Ok(false);
    };
    let spans = map_typetree_fields(
        &sf.types[sf.objects[idx].type_index as usize].nodes,
        &sf.objects[idx].data,
    )?;
    let enabled = resolve_unique_field(&spans, "m_Enabled")?;
    if enabled.size != 1 {
        return Err(PatchError::Format(format!(
            "field 'm_Enabled' has size {}",
            enabled.size
        )));
    }
    let data = &mut sf.objects[idx].data;
    let mut changed = data[enabled.offset] != 0;
    data[enabled.offset] = 0;
    changed |= zero_text_component_alpha(sf, path_id)?;
    changed |= zero_component_rect_transform_scale(sf, path_id)?;
    Ok(changed)
}

fn read_i64_field(spans: &HashMap<String, FieldLookup>, data: &[u8], path: &str) -> Result<i64> {
    let span = resolve_unique_field(spans, path)?;
    if span.size != 8 {
        return Err(PatchError::Format(format!(
            "field '{path}' has size {}",
            span.size
        )));
    }
    Ok(i64::from_le_bytes(
        data[span.offset..span.offset + 8].try_into().unwrap(),
    ))
}

/// Zero `m_LocalScale` on the `RectTransform` that shares a GameObject with `component_path_id`.
/// Game code can re-enable a text component or overwrite its color at runtime; a zero scale
/// still hides it. Fails unless exactly one same-file `RectTransform` owns that GameObject.
pub fn zero_component_rect_transform_scale(
    sf: &mut SerializedFile,
    component_path_id: i64,
) -> Result<bool> {
    let Some(comp_idx) = sf
        .objects
        .iter()
        .position(|o| o.path_id == component_path_id)
    else {
        return Ok(false);
    };
    let comp = &sf.objects[comp_idx];
    let comp_spans = map_typetree_fields(&sf.types[comp.type_index as usize].nodes, &comp.data)?;
    let game_object = read_i64_field(&comp_spans, &comp.data, "m_GameObject.m_PathID")?;

    let mut owners = Vec::new();
    for (idx, obj) in sf.objects.iter().enumerate() {
        let ty = &sf.types[obj.type_index as usize];
        if ty.class_id != CLASS_RECT_TRANSFORM {
            continue;
        }
        let spans = map_typetree_fields(&ty.nodes, &obj.data)?;
        if read_i64_field(&spans, &obj.data, "m_GameObject.m_PathID")? == game_object {
            owners.push((idx, spans));
        }
    }
    let [(rect_idx, spans)] = owners.as_slice() else {
        return Err(PatchError::Format(format!(
            "expected one RectTransform for GameObject path_id={game_object}, found {}",
            owners.len()
        )));
    };

    let data = &mut sf.objects[*rect_idx].data;
    let mut changed = false;
    for axis in ["m_LocalScale.x", "m_LocalScale.y", "m_LocalScale.z"] {
        let span = resolve_unique_field(spans, axis)?;
        if span.size != 4 {
            return Err(PatchError::Format(format!(
                "field '{axis}' has size {}",
                span.size
            )));
        }
        if data[span.offset..span.offset + 4] != 0.0f32.to_le_bytes() {
            data[span.offset..span.offset + 4].copy_from_slice(&0.0f32.to_le_bytes());
            changed = true;
        }
    }
    Ok(changed)
}

fn apply_single_field_edit(
    obj_data: &mut [u8],
    spans: &HashMap<String, FieldLookup>,
    edit: &TypedFieldEdit,
) -> Result<()> {
    let span = resolve_unique_field(spans, &edit.path)?;
    match edit.kind {
        FieldKind::Bool => {
            if span.size != 1 {
                return Err(PatchError::Format(format!(
                    "bool field '{}' has size {}",
                    edit.path, span.size
                )));
            }
            let expected = json_to_u8(&edit.before)?;
            let after = json_to_u8(&edit.after)?;
            if obj_data[span.offset] != expected {
                return Err(PatchError::Format(format!(
                    "field '{}' before value mismatch: expected {expected}, got {}",
                    edit.path, obj_data[span.offset]
                )));
            }
            obj_data[span.offset] = after;
        }
        FieldKind::Int => {
            if span.size != 4 {
                return Err(PatchError::Format(format!(
                    "int field '{}' has size {}",
                    edit.path, span.size
                )));
            }
            let expected = edit
                .before
                .as_i64()
                .ok_or_else(|| PatchError::Format("invalid int before value".into()))?
                as i32;
            let after = edit
                .after
                .as_i64()
                .ok_or_else(|| PatchError::Format("invalid int after value".into()))?
                as i32;
            let cur =
                i32::from_le_bytes(obj_data[span.offset..span.offset + 4].try_into().unwrap());
            if cur != expected {
                return Err(PatchError::Format(format!(
                    "field '{}' before value mismatch: expected {expected}, got {cur}",
                    edit.path
                )));
            }
            obj_data[span.offset..span.offset + 4].copy_from_slice(&after.to_le_bytes());
        }
        FieldKind::Float => {
            if span.size != 4 {
                return Err(PatchError::Format(format!(
                    "float field '{}' has size {}",
                    edit.path, span.size
                )));
            }
            let expected = edit
                .before
                .as_f64()
                .ok_or_else(|| PatchError::Format("invalid float before value".into()))?
                as f32;
            let after = edit
                .after
                .as_f64()
                .ok_or_else(|| PatchError::Format("invalid float after value".into()))?
                as f32;
            let cur =
                f32::from_le_bytes(obj_data[span.offset..span.offset + 4].try_into().unwrap());
            if (cur - expected).abs() > 1e-4 {
                return Err(PatchError::Format(format!(
                    "field '{}' before value mismatch: expected {expected}, got {cur}",
                    edit.path
                )));
            }
            obj_data[span.offset..span.offset + 4].copy_from_slice(&after.to_le_bytes());
        }
    }
    Ok(())
}

fn json_to_u8(v: &serde_json::Value) -> Result<u8> {
    if let Some(b) = v.as_bool() {
        return Ok(u8::from(b));
    }
    if let Some(n) = v.as_u64() {
        return Ok(u8::from(n != 0));
    }
    Err(PatchError::Format(format!("invalid bool value: {v}")))
}

/// Build the exact serialized `PersistentCallGroup` payload inserted by `fulltext_camera`:
/// 2 identical `RuntimeOnly` Void calls to `CsHotfix, Assembly-CSharp :: ApplyHotfix2`.
pub fn build_cshotfix_camera_calls_payload() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&2u32.to_le_bytes()); // m_Calls.Array.size = 2
    for _ in 0..2 {
        out.extend_from_slice(&[0u8; 12]); // m_Target: PPtr(fileID=0, pathID=0)
        write_unity_aligned_string(&mut out, "CsHotfix, Assembly-CSharp");
        write_unity_aligned_string(&mut out, "ApplyHotfix2");
        out.extend_from_slice(&1u32.to_le_bytes()); // m_Mode = 1 (Void)
                                                    // ArgumentCache:
        out.extend_from_slice(&[0u8; 12]); // m_ObjectArgument PPtr(0,0)
        write_unity_aligned_string(&mut out, ""); // m_ObjectArgumentAssemblyTypeName
        out.extend_from_slice(&0i32.to_le_bytes()); // m_IntArgument
        out.extend_from_slice(&0f32.to_le_bytes()); // m_FloatArgument
        write_unity_aligned_string(&mut out, ""); // m_StringArgument
        out.extend_from_slice(&0u32.to_le_bytes()); // m_BoolArgument (aligned)
        out.extend_from_slice(&2u32.to_le_bytes()); // m_CallState = 2 (RuntimeOnly)
    }
    out
}

/// Patch the camera `MonoBehaviour` inside `pre_worldVirtualCamera.prefab` so that
/// `m_Transitions.m_OnCameraLive` invokes `CsHotfix.ApplyHotfix2` twice on live camera transition.
pub fn apply_full_text_camera_hook(
    sf: &mut SerializedFile,
    spec: &FullTextCameraSpec,
) -> Result<()> {
    let target_script = hex::decode(&spec.script_id)
        .map_err(|e| PatchError::Catalog(format!("invalid script_id hex: {e}")))?;
    if target_script.len() != 16 {
        return Err(PatchError::Catalog(
            "full_text_camera.script_id must be 16 bytes".into(),
        ));
    }

    let matching: Vec<usize> = sf
        .objects
        .iter()
        .enumerate()
        .filter(|(_, o)| {
            let Some(ty) = sf.types.get(o.type_index as usize) else {
                return false;
            };
            if ty.class_id != CLASS_MONO_BEHAVIOUR {
                return false;
            }
            if ty.script_id.as_ref().map(|a| a.as_slice()) != Some(target_script.as_slice()) {
                return false;
            }
            let sha = sha256_hex(&o.data);
            spec.component_sha256.is_empty() || spec.component_sha256.contains(&sha)
        })
        .map(|(i, _)| i)
        .collect();

    if matching.len() != 1 {
        return Err(PatchError::Mod(format!(
            "Full text: camera script component missing or ambiguous (found {})",
            matching.len()
        )));
    }

    let idx = matching[0];
    let nodes = sf.types[sf.objects[idx].type_index as usize].nodes.clone();
    let spans = map_typetree_fields(&nodes, &sf.objects[idx].data)?;
    let event_span = resolve_unique_field(&spans, &spec.event)?;
    if event_span.size != 4 {
        return Err(PatchError::Mod(
            "Full text: preserve existing camera actions (non-empty event)".into(),
        ));
    }
    let cur_count = u32::from_le_bytes(
        sf.objects[idx].data[event_span.offset..event_span.offset + 4]
            .try_into()
            .unwrap(),
    );
    if cur_count != 0 {
        return Err(PatchError::Mod(
            "Full text: preserve existing camera actions".into(),
        ));
    }

    let replacement = build_cshotfix_camera_calls_payload();
    let old = &sf.objects[idx].data;
    let mut patched = Vec::with_capacity(old.len() - 4 + replacement.len());
    patched.extend_from_slice(&old[..event_span.offset]);
    patched.extend_from_slice(&replacement);
    patched.extend_from_slice(&old[event_span.offset + 4..]);
    sf.objects[idx].data = patched;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::serialized::{
        parse_unity_aligned_string, SerializedObject, SerializedType, SERIALIZED_VERSION_22,
        TARGET_WIN64,
    };

    #[test]
    fn test_ambiguous_typetree_field_rejected() {
        let mut obj_data = Vec::new();
        obj_data.extend_from_slice(&1.0f32.to_le_bytes());
        obj_data.extend_from_slice(&2.0f32.to_le_bytes());
        let orig_sha = sha256_hex(&obj_data);

        let nodes = vec![
            TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0),
            TypeTreeNode::synthetic(1, "float", "dup_field", 4, 0),
            TypeTreeNode::synthetic(1, "float", "dup_field", 4, 0),
        ];

        let mut sf = SerializedFile {
            version: SERIALIZED_VERSION_22,
            unity_version: "0.0.0".into(),
            target_platform: TARGET_WIN64,
            enable_type_tree: true,
            types: vec![SerializedType {
                class_id: CLASS_MONO_BEHAVIOUR,
                is_stripped: 0,
                script_type_index: 0,
                script_id: Some([0x11; 16]),
                old_type_hash: [0x22; 16],
                nodes,
                raw_string_buffer: None,
                type_dependencies: vec![],
            }],
            objects: vec![SerializedObject {
                path_id: 99,
                type_index: 0,
                data: obj_data,
            }],
            trailing_metadata: vec![],
        };

        let patch = UnityObjectPatch {
            class_id: CLASS_MONO_BEHAVIOUR,
            path_id: 99,
            source_sha256: orig_sha,
            fields: vec![TypedFieldEdit {
                path: "dup_field".into(),
                kind: FieldKind::Float,
                before: serde_json::json!(1.0),
                after: serde_json::json!(9.0),
            }],
        };
        let err = apply_object_field_patch(&mut sf, &patch).unwrap_err();
        assert!(err.to_string().contains("ambiguous"));
    }

    #[test]
    fn test_grouped_multi_mod_edits_and_conflict_rejection() {
        let mut obj_data = Vec::new();
        obj_data.extend_from_slice(&(-38.0f32).to_le_bytes());
        obj_data.extend_from_slice(&0.5f32.to_le_bytes());
        let orig_sha = sha256_hex(&obj_data);

        let nodes = vec![
            TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0),
            TypeTreeNode::synthetic(1, "float", "void_start_angle", 4, 0),
            TypeTreeNode::synthetic(1, "float", "smoothing_factor", 4, 0),
        ];

        let mut sf = SerializedFile {
            version: SERIALIZED_VERSION_22,
            unity_version: "0.0.0".into(),
            target_platform: TARGET_WIN64,
            enable_type_tree: true,
            types: vec![SerializedType {
                class_id: CLASS_MONO_BEHAVIOUR,
                is_stripped: 0,
                script_type_index: 0,
                script_id: Some([0x11; 16]),
                old_type_hash: [0x22; 16],
                nodes,
                raw_string_buffer: None,
                type_dependencies: vec![],
            }],
            objects: vec![SerializedObject {
                path_id: 30,
                type_index: 0,
                data: obj_data,
            }],
            trailing_metadata: vec![],
        };

        let edits = vec![
            TypedFieldEdit {
                path: "void_start_angle".into(),
                kind: FieldKind::Float,
                before: serde_json::json!(-38.0),
                after: serde_json::json!(-91.0),
            },
            TypedFieldEdit {
                path: "smoothing_factor".into(),
                kind: FieldKind::Float,
                before: serde_json::json!(0.5),
                after: serde_json::json!(0.0),
            },
        ];
        assert_eq!(
            apply_grouped_object_edits(&mut sf, 30, CLASS_MONO_BEHAVIOUR, &orig_sha, &edits)
                .unwrap(),
            2
        );
        assert!(
            (f32::from_le_bytes(sf.objects[0].data[0..4].try_into().unwrap()) - (-91.0)).abs()
                < 1e-6
        );
        assert!(
            (f32::from_le_bytes(sf.objects[0].data[4..8].try_into().unwrap()) - 0.0).abs() < 1e-6
        );

        let cur_sha = sha256_hex(&sf.objects[0].data);
        let conflict = vec![
            TypedFieldEdit {
                path: "void_start_angle".into(),
                kind: FieldKind::Float,
                before: serde_json::json!(-91.0),
                after: serde_json::json!(-50.0),
            },
            TypedFieldEdit {
                path: "void_start_angle".into(),
                kind: FieldKind::Float,
                before: serde_json::json!(-91.0),
                after: serde_json::json!(-10.0),
            },
        ];
        assert!(
            apply_grouped_object_edits(&mut sf, 30, CLASS_MONO_BEHAVIOUR, &cur_sha, &conflict)
                .is_err()
        );
    }

    #[test]
    fn test_typetree_typeless_data_followed_by_stream_data_path() {
        let mut typeless = TypeTreeNode::synthetic(1, "TypelessData", "image data", -1, 0x4001);
        typeless.type_flags = 1;
        let nodes = vec![
            TypeTreeNode::synthetic(0, "Texture2D", "Base", -1, 0),
            TypeTreeNode::synthetic(1, "int", "m_Width", 4, 0),
            typeless,
            TypeTreeNode::synthetic(2, "int", "size", 4, 1),
            TypeTreeNode::synthetic(2, "UInt8", "data", 1, 1),
            TypeTreeNode::synthetic(1, "StreamingInfo", "m_StreamData", -1, 0),
            TypeTreeNode::synthetic(2, "UInt64", "offset", 8, 0),
            TypeTreeNode::synthetic(2, "unsigned int", "size", 4, 0),
            TypeTreeNode::synthetic(2, "string", "path", -1, 0),
        ];

        let stream_path = "archive:/CAB-test/CAB-test.resS";
        let mut data = Vec::new();
        data.extend_from_slice(&244i32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&64u64.to_le_bytes());
        data.extend_from_slice(&32u32.to_le_bytes());
        write_unity_aligned_string(&mut data, stream_path);

        let spans = map_typetree_fields(&nodes, &data).unwrap();
        let img = resolve_unique_field(&spans, "image data").unwrap();
        assert_eq!(img.offset, 4);
        assert_eq!(img.size, 4);

        let off_span = resolve_unique_field(&spans, "m_StreamData.offset").unwrap();
        assert_eq!(
            u64::from_le_bytes(
                data[off_span.offset..off_span.offset + 8]
                    .try_into()
                    .unwrap()
            ),
            64
        );
        let sz_span = resolve_unique_field(&spans, "m_StreamData.size").unwrap();
        assert_eq!(
            u32::from_le_bytes(data[sz_span.offset..sz_span.offset + 4].try_into().unwrap()),
            32
        );
        let path_span = resolve_unique_field(&spans, "m_StreamData.path").unwrap();
        let mut p = path_span.offset;
        assert_eq!(
            parse_unity_aligned_string(&data, &mut p).unwrap(),
            stream_path
        );
        assert_eq!(p, data.len());
    }

    #[test]
    fn test_zero_text_component_alpha() {
        let mut data = Vec::new();
        data.push(1u8);
        data.extend_from_slice(&[0u8; 3]);
        data.extend_from_slice(&1.0f32.to_le_bytes());
        data.extend_from_slice(&0.8f32.to_le_bytes());
        data.extend_from_slice(&[0xff, 0xff, 0xff, 0xcc]);

        let mut sf = SerializedFile {
            version: SERIALIZED_VERSION_22,
            unity_version: "0.0.0".into(),
            target_platform: TARGET_WIN64,
            enable_type_tree: true,
            types: vec![SerializedType {
                class_id: CLASS_MONO_BEHAVIOUR,
                is_stripped: 0,
                script_type_index: 0,
                script_id: Some([0x11; 16]),
                old_type_hash: [0; 16],
                nodes: vec![
                    TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0),
                    TypeTreeNode::synthetic(1, "UInt8", "m_Enabled", 1, 0x4000),
                    TypeTreeNode::synthetic(1, "ColorRGBA", "m_Color", -1, 0),
                    TypeTreeNode::synthetic(2, "float", "a", 4, 0),
                    TypeTreeNode::synthetic(1, "ColorRGBA", "m_fontColor", -1, 0),
                    TypeTreeNode::synthetic(2, "float", "a", 4, 0),
                    TypeTreeNode::synthetic(1, "ColorRGBA", "m_fontColor32", -1, 0),
                    TypeTreeNode::synthetic(2, "unsigned int", "rgba", 4, 0),
                ],
                raw_string_buffer: None,
                type_dependencies: vec![],
            }],
            objects: vec![SerializedObject {
                path_id: 77,
                type_index: 0,
                data,
            }],
            trailing_metadata: vec![],
        };

        assert!(zero_text_component_alpha(&mut sf, 77).unwrap());
        assert_eq!(&sf.objects[0].data[4..8], &0.0f32.to_le_bytes());
        assert_eq!(&sf.objects[0].data[8..12], &0.0f32.to_le_bytes());
        assert_eq!(&sf.objects[0].data[12..16], &[0xff, 0xff, 0xff, 0x00]);
        assert!(!zero_text_component_alpha(&mut sf, 77).unwrap());
    }

    fn rect_scale_file(rect_owners: &[i64]) -> SerializedFile {
        let pptr_go = |level: u8| {
            vec![
                TypeTreeNode::synthetic(level, "PPtr<GameObject>", "m_GameObject", -1, 0),
                TypeTreeNode::synthetic(level + 1, "int", "m_FileID", 4, 0),
                TypeTreeNode::synthetic(level + 1, "SInt64", "m_PathID", 8, 0),
            ]
        };
        let mut text_nodes = vec![TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0)];
        text_nodes.extend(pptr_go(1));
        let mut rect_nodes = vec![TypeTreeNode::synthetic(0, "RectTransform", "Base", -1, 0)];
        rect_nodes.extend(pptr_go(1));
        rect_nodes.extend([
            TypeTreeNode::synthetic(1, "Vector3f", "m_LocalScale", -1, 0),
            TypeTreeNode::synthetic(2, "float", "x", 4, 0),
            TypeTreeNode::synthetic(2, "float", "y", 4, 0),
            TypeTreeNode::synthetic(2, "float", "z", 4, 0),
        ]);
        let ty = |class_id, nodes| SerializedType {
            class_id,
            is_stripped: 0,
            script_type_index: -1,
            script_id: None,
            old_type_hash: [0; 16],
            nodes,
            raw_string_buffer: None,
            type_dependencies: vec![],
        };
        let go_ref = |go: i64| {
            let mut d = 0i32.to_le_bytes().to_vec();
            d.extend_from_slice(&go.to_le_bytes());
            d
        };
        let mut objects = vec![SerializedObject {
            path_id: 77,
            type_index: 0,
            data: go_ref(5),
        }];
        for (i, owner) in rect_owners.iter().enumerate() {
            let mut data = go_ref(*owner);
            for _ in 0..3 {
                data.extend_from_slice(&1.0f32.to_le_bytes());
            }
            objects.push(SerializedObject {
                path_id: 200 + i as i64,
                type_index: 1,
                data,
            });
        }
        SerializedFile {
            version: SERIALIZED_VERSION_22,
            unity_version: "0.0.0".into(),
            target_platform: TARGET_WIN64,
            enable_type_tree: true,
            types: vec![
                ty(CLASS_MONO_BEHAVIOUR, text_nodes),
                ty(CLASS_RECT_TRANSFORM, rect_nodes),
            ],
            objects,
            trailing_metadata: vec![],
        }
    }

    #[test]
    fn test_zero_component_rect_transform_scale_targets_owning_rect_only() {
        let mut sf = rect_scale_file(&[9, 5]);
        assert!(zero_component_rect_transform_scale(&mut sf, 77).unwrap());
        assert_eq!(
            &sf.objects[1].data[12..24],
            &[1.0f32; 3].map(f32::to_le_bytes).concat()[..]
        );
        assert_eq!(&sf.objects[2].data[12..24], &[0u8; 12]);
        assert!(!zero_component_rect_transform_scale(&mut sf, 77).unwrap());
        assert!(!zero_component_rect_transform_scale(&mut sf, 404).unwrap());
    }

    /// GameObjects `(path_id, name, parent GameObject or 0)`; each gets RectTransform
    /// `path_id + 100`, and GameObjects whose name starts with `txt_` get a text component at
    /// `path_id + 200`.
    pub(crate) fn hud_file(gos: &[(i64, &str, i64)]) -> SerializedFile {
        let pptr = |level: u8, name: &str| {
            vec![
                TypeTreeNode::synthetic(level, "PPtr<Object>", name, -1, 0),
                TypeTreeNode::synthetic(level + 1, "int", "m_FileID", 4, 0),
                TypeTreeNode::synthetic(level + 1, "SInt64", "m_PathID", 8, 0),
            ]
        };
        let go_nodes = vec![
            TypeTreeNode::synthetic(0, "GameObject", "Base", -1, 0),
            TypeTreeNode::synthetic(1, "string", "m_Name", -1, 0),
        ];
        let mut rect_nodes = vec![TypeTreeNode::synthetic(0, "RectTransform", "Base", -1, 0)];
        rect_nodes.extend(pptr(1, "m_GameObject"));
        rect_nodes.extend(pptr(1, "m_Father"));
        rect_nodes.push(TypeTreeNode::synthetic(
            1,
            "Vector3f",
            "m_LocalScale",
            -1,
            0,
        ));
        for axis in ["x", "y", "z"] {
            rect_nodes.push(TypeTreeNode::synthetic(2, "float", axis, 4, 0));
        }
        let mut text_nodes = vec![TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0)];
        text_nodes.extend(pptr(1, "m_GameObject"));
        text_nodes.extend([
            TypeTreeNode::synthetic(1, "UInt8", "m_Enabled", 1, 0x4000),
            TypeTreeNode::synthetic(1, "ColorRGBA", "m_Color", -1, 0),
            TypeTreeNode::synthetic(2, "float", "a", 4, 0),
            TypeTreeNode::synthetic(1, "string", "m_text", -1, 0),
        ]);
        let ty = |class_id, nodes| SerializedType {
            class_id,
            is_stripped: 0,
            script_type_index: -1,
            script_id: None,
            old_type_hash: [0; 16],
            nodes,
            raw_string_buffer: None,
            type_dependencies: vec![],
        };
        let pptr_bytes = |pid: i64| [0i32.to_le_bytes().as_slice(), &pid.to_le_bytes()].concat();
        let mut objects = Vec::new();
        for &(go, name, parent) in gos {
            let mut data = Vec::new();
            write_unity_aligned_string(&mut data, name);
            objects.push(SerializedObject {
                path_id: go,
                type_index: 0,
                data,
            });
            let mut data = pptr_bytes(go);
            data.extend(pptr_bytes(if parent == 0 { 0 } else { parent + 100 }));
            data.extend([1.0f32; 3].map(f32::to_le_bytes).concat());
            objects.push(SerializedObject {
                path_id: go + 100,
                type_index: 1,
                data,
            });
            if name.starts_with("txt_") {
                let mut data = pptr_bytes(go);
                data.extend([1, 0, 0, 0]);
                data.extend(0.8f32.to_le_bytes());
                write_unity_aligned_string(&mut data, name);
                objects.push(SerializedObject {
                    path_id: go + 200,
                    type_index: 2,
                    data,
                });
            }
        }
        SerializedFile {
            version: SERIALIZED_VERSION_22,
            unity_version: "0.0.0".into(),
            target_platform: TARGET_WIN64,
            enable_type_tree: true,
            types: vec![
                ty(CLASS_GAME_OBJECT, go_nodes),
                ty(CLASS_RECT_TRANSFORM, rect_nodes),
                ty(CLASS_MONO_BEHAVIOUR, text_nodes),
            ],
            objects,
            trailing_metadata: vec![],
        }
    }

    const NETWORK_INFO: [(i64, &str, i64); 4] = [
        (1, "moduleNetworkInfo", 0),
        (2, "txt_uid", 1),
        (3, "txt_net", 1),
        (4, "imgNet", 1),
    ];

    #[test]
    fn test_hide_hud_uid_label_found_by_hierarchy_and_hidden() {
        // A player-card style txt_uid without txt_net/imgNet siblings is not the HUD label.
        let mut gos = NETWORK_INFO.to_vec();
        gos.extend([(5, "pagePlayerCard", 0), (6, "txt_uid", 5)]);
        let mut sf = hud_file(&gos);
        assert_eq!(find_hud_uid_text_components(&sf).unwrap(), vec![202]);

        let before = sf.clone();
        assert!(hide_text_component(&mut sf, 202).unwrap());
        let obj = |sf: &SerializedFile, pid: i64| {
            sf.objects
                .iter()
                .find(|o| o.path_id == pid)
                .unwrap()
                .data
                .clone()
        };
        let label = obj(&sf, 202);
        assert_eq!(label[12], 0);
        assert_eq!(&label[16..20], &0.0f32.to_le_bytes());
        assert_eq!(&obj(&sf, 102)[24..36], &[0u8; 12]);
        for untouched in [101, 103, 104, 106, 203, 206] {
            assert_eq!(obj(&sf, untouched), obj(&before, untouched), "{untouched}");
        }
        assert!(!hide_text_component(&mut sf, 202).unwrap());
    }

    #[test]
    fn test_hide_hud_uid_label_absent_or_ambiguous() {
        let no_ping: Vec<_> = NETWORK_INFO
            .iter()
            .copied()
            .filter(|g| g.1 != "txt_net")
            .collect();
        assert!(find_hud_uid_text_components(&hud_file(&no_ping))
            .unwrap()
            .is_empty());

        let mut twice = NETWORK_INFO.to_vec();
        twice.extend(
            NETWORK_INFO.map(|(go, name, parent)| {
                (go + 10, name, if parent == 0 { 0 } else { parent + 10 })
            }),
        );
        assert!(find_hud_uid_text_components(&hud_file(&twice)).is_err());
    }

    #[test]
    fn test_zero_component_rect_transform_scale_rejects_missing_or_ambiguous_owner() {
        for owners in [&[9][..], &[5, 5][..]] {
            let mut sf = rect_scale_file(owners);
            let before = sf.objects.clone();
            assert!(zero_component_rect_transform_scale(&mut sf, 77).is_err());
            assert!(sf
                .objects
                .iter()
                .zip(&before)
                .all(|(a, b)| a.data == b.data));
        }
    }
}
