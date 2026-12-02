use super::{
    map_typetree_fields, parse_unity_aligned_string, resolve_unique_field, SerializedFile,
    CLASS_TEXTURE2D,
};
use crate::catalog::GraphicPatch;
use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;
use crate::unityfs::UnityFsBundle;

enum TextureDataLocation {
    Inline {
        offset: usize,
        len: usize,
    },
    Streamed {
        offset: usize,
        len: usize,
        path: String,
    },
}

fn validate_texture_object_and_plan(
    sf: &SerializedFile,
    patch: &GraphicPatch,
) -> Result<(usize, TextureDataLocation)> {
    // Verify reviewed root object identity/digest when present
    if let Some(rev) = &patch.reviewed {
        if let Some(root_pid) = rev.root_path_id {
            let root_obj = sf
                .objects
                .iter()
                .find(|o| o.path_id == root_pid)
                .ok_or_else(|| {
                    PatchError::Format(format!(
                        "graphic {} missing reviewed root_path_id={root_pid}",
                        patch.asset
                    ))
                })?;
            if let Some(expected_cls) = rev.root_class {
                let actual_cls = sf.object_class_id(root_obj).unwrap_or(-1);
                if actual_cls != expected_cls {
                    return Err(PatchError::Format(format!(
                        "graphic {} root_path_id={root_pid} class mismatch: expected {expected_cls}, got {actual_cls}",
                        patch.asset
                    )));
                }
            }
            if let Some(expected_root_sha) = &rev.root_sha256 {
                if !expected_root_sha.is_empty() {
                    let actual_root_sha = sha256_hex(&root_obj.data);
                    if actual_root_sha != *expected_root_sha {
                        return Err(PatchError::ChecksumMismatch {
                            target: format!("Texture2D.root({})", patch.asset),
                            expected: expected_root_sha.clone(),
                            actual: actual_root_sha,
                        });
                    }
                }
            }
        }
    }

    let idx = sf
        .objects
        .iter()
        .position(|o| o.path_id == patch.path_id)
        .ok_or_else(|| {
            PatchError::Format(format!("Texture2D path_id={} not found", patch.path_id))
        })?;
    if sf.object_class_id(&sf.objects[idx]) != Some(CLASS_TEXTURE2D) {
        return Err(PatchError::Format(
            "target graphic object is not Texture2D (28)".into(),
        ));
    }
    let obj_data = &sf.objects[idx].data;
    let actual_obj_sha = sha256_hex(obj_data);
    if actual_obj_sha != patch.source_sha256 {
        return Err(PatchError::ChecksumMismatch {
            target: format!("Texture2D({})", patch.asset),
            expected: patch.source_sha256.clone(),
            actual: actual_obj_sha,
        });
    }

    let nodes = &sf.types[sf.objects[idx].type_index as usize].nodes;
    let spans = map_typetree_fields(nodes, obj_data)?;
    let img_span = resolve_unique_field(&spans, "image data")
        .or_else(|_| resolve_unique_field(&spans, "image data.Array"))?;

    let data_start = img_span.offset + 4; // skip u32 size prefix
    if data_start > obj_data.len() {
        return Err(PatchError::Format(
            "Texture2D image data header out of bounds".into(),
        ));
    }
    let orig_len =
        u32::from_le_bytes(obj_data[img_span.offset..data_start].try_into().unwrap()) as usize;
    if orig_len > 0 {
        let data_end = data_start
            .checked_add(orig_len)
            .ok_or_else(|| PatchError::Format("Texture2D image data overflow".into()))?;
        if data_end > obj_data.len() {
            return Err(PatchError::Format(
                "Texture2D image data out of bounds".into(),
            ));
        }
        return Ok((
            idx,
            TextureDataLocation::Inline {
                offset: data_start,
                len: orig_len,
            },
        ));
    }

    let off_span = resolve_unique_field(&spans, "m_StreamData.offset")?;
    let stream_offset_u64 = match off_span.size {
        4 => u32::from_le_bytes(
            obj_data[off_span.offset..off_span.offset + 4]
                .try_into()
                .unwrap(),
        ) as u64,
        8 => u64::from_le_bytes(
            obj_data[off_span.offset..off_span.offset + 8]
                .try_into()
                .unwrap(),
        ),
        other => {
            return Err(PatchError::Format(format!(
                "Texture2D m_StreamData.offset has unsupported size {other}"
            )));
        }
    };
    let stream_offset = usize::try_from(stream_offset_u64)
        .map_err(|_| PatchError::Format("Texture2D m_StreamData.offset overflow".into()))?;

    let sz_span = resolve_unique_field(&spans, "m_StreamData.size")?;
    if sz_span.size != 4 {
        return Err(PatchError::Format(format!(
            "Texture2D m_StreamData.size has unsupported size {}",
            sz_span.size
        )));
    }
    let stream_size = u32::from_le_bytes(
        obj_data[sz_span.offset..sz_span.offset + 4]
            .try_into()
            .unwrap(),
    ) as usize;

    let path_span = resolve_unique_field(&spans, "m_StreamData.path")?;
    let mut path_pos = path_span.offset;
    let stream_path = parse_unity_aligned_string(obj_data, &mut path_pos)?;
    if stream_size == 0 || stream_path.is_empty() {
        return Err(PatchError::Format(format!(
            "Texture2D {} has neither inline image data nor valid m_StreamData",
            patch.asset
        )));
    }

    Ok((
        idx,
        TextureDataLocation::Streamed {
            offset: stream_offset,
            len: stream_size,
            path: stream_path,
        },
    ))
}

fn compute_patched_texture_bytes(orig: &[u8], patch: &GraphicPatch) -> Result<Vec<u8>> {
    let orig_data_sha = sha256_hex(orig);
    if orig_data_sha != patch.source_data_sha256 {
        return Err(PatchError::ChecksumMismatch {
            target: format!("Texture2D.image_data({})", patch.asset),
            expected: patch.source_data_sha256.clone(),
            actual: orig_data_sha,
        });
    }

    if !patch.data_hex.is_empty() {
        let new_bc3 = hex::decode(&patch.data_hex)
            .map_err(|e| PatchError::Catalog(format!("invalid BC3 hex in {}: {e}", patch.asset)))?;
        if orig.len() != new_bc3.len() {
            return Err(PatchError::Format(format!(
                "BC3 length mismatch for {}: original {} != patched {}",
                patch.asset,
                orig.len(),
                new_bc3.len()
            )));
        }
        Ok(new_bc3)
    } else if let Some(rev) = &patch.reviewed {
        let tf = rev.texture_format.unwrap_or(12);
        let (unit_bytes, _) =
            crate::catalog::texture_format_geometry(tf, patch.width, patch.height)?;
        let mut working_img = orig.to_vec();
        for blk_patch in &rev.patches {
            let bytes = hex::decode(&blk_patch.data_hex).map_err(|e| {
                PatchError::Catalog(format!("invalid texture delta hex in {}: {e}", patch.asset))
            })?;
            let byte_off = blk_patch
                .first
                .checked_mul(unit_bytes)
                .ok_or_else(|| PatchError::Format("texture delta offset overflow".into()))?;
            let byte_end = byte_off
                .checked_add(bytes.len())
                .ok_or_else(|| PatchError::Format("texture delta end overflow".into()))?;
            if byte_end > working_img.len() {
                return Err(PatchError::Format(format!(
                    "texture delta patch {byte_off}..{byte_end} exceeds image length {}",
                    working_img.len()
                )));
            }
            working_img[byte_off..byte_end].copy_from_slice(&bytes);
        }
        if !rev.encoded_sha256.is_empty() {
            let final_sha = sha256_hex(&working_img);
            if final_sha != rev.encoded_sha256 {
                return Err(PatchError::ChecksumMismatch {
                    target: format!("Texture2D.patched({})", patch.asset),
                    expected: rev.encoded_sha256.clone(),
                    actual: final_sha,
                });
            }
        }
        Ok(working_img)
    } else {
        Err(PatchError::Catalog(format!(
            "graphic {} has no replacement texture payload",
            patch.asset
        )))
    }
}

/// Replace or sparsely patch inline image data inside a Unity `Texture2D` object, verifying
/// `source_sha256`, `source_data_sha256`, optional `reviewed.root_path_id`/`root_class`/`root_sha256`,
/// and final `reviewed.encoded_sha256`.
pub fn apply_bc3_graphic_patch(sf: &mut SerializedFile, patch: &GraphicPatch) -> Result<()> {
    let (idx, loc) = validate_texture_object_and_plan(sf, patch)?;
    match loc {
        TextureDataLocation::Inline { offset, len } => {
            let patched =
                compute_patched_texture_bytes(&sf.objects[idx].data[offset..offset + len], patch)?;
            sf.objects[idx].data[offset..offset + len].copy_from_slice(&patched);
            Ok(())
        }
        TextureDataLocation::Streamed { path, .. } => Err(PatchError::Format(format!(
            "Texture2D {} streams image data from '{path}'; patch through its UnityFsBundle",
            patch.asset
        ))),
    }
}

fn find_stream_resource_node(bundle: &UnityFsBundle, stream_path: &str) -> Result<usize> {
    let file_name = stream_path.rsplit('/').next().unwrap_or(stream_path);
    let exact: Vec<usize> = bundle
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.path == stream_path || n.path == file_name)
        .map(|(i, _)| i)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    if exact.len() > 1 {
        return Err(PatchError::Format(format!(
            "ambiguous stream resource '{stream_path}' in bundle ({} matches)",
            exact.len()
        )));
    }
    let ci: Vec<usize> = bundle
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            n.path.eq_ignore_ascii_case(stream_path) || n.path.eq_ignore_ascii_case(file_name)
        })
        .map(|(i, _)| i)
        .collect();
    if ci.len() == 1 {
        return Ok(ci[0]);
    }
    Err(PatchError::Format(format!(
        "stream resource '{stream_path}' not found uniquely in bundle (found {})",
        ci.len()
    )))
}

/// Apply a `GraphicPatch` to a `Texture2D` inside a `UnityFsBundle`, handling both inline
/// `image data` and sibling `.resS` streams referenced by `m_StreamData`.
/// Returns `Ok(true)` if the target `path_id` was found and patched, `Ok(false)` if absent.
pub fn apply_graphic_patch_in_bundle(
    bundle: &mut UnityFsBundle,
    patch: &GraphicPatch,
) -> Result<bool> {
    let mut matches: Vec<(usize, SerializedFile)> = Vec::new();
    for (node_idx, node) in bundle.nodes.iter().enumerate() {
        if let Ok(sf) = SerializedFile::parse(&node.data) {
            if sf.objects.iter().any(|o| o.path_id == patch.path_id) {
                matches.push((node_idx, sf));
            }
        }
    }
    if matches.is_empty() {
        return Ok(false);
    }
    if matches.len() > 1 {
        return Err(PatchError::Format(format!(
            "Texture2D path_id={} matched {} SerializedFile nodes in '{}'",
            patch.path_id,
            matches.len(),
            patch.asset
        )));
    }

    let (sf_node_idx, mut sf) = matches.pop().unwrap();
    let (obj_idx, loc) = validate_texture_object_and_plan(&sf, patch)?;
    match loc {
        TextureDataLocation::Inline { offset, len } => {
            let patched = compute_patched_texture_bytes(
                &sf.objects[obj_idx].data[offset..offset + len],
                patch,
            )?;
            sf.objects[obj_idx].data[offset..offset + len].copy_from_slice(&patched);
            bundle.nodes[sf_node_idx].data =
                sf.serialize_preserving_layout(&bundle.nodes[sf_node_idx].data);
            bundle.dirty = true;
        }
        TextureDataLocation::Streamed { offset, len, path } => {
            let res_idx = find_stream_resource_node(bundle, &path)?;
            let end = offset
                .checked_add(len)
                .ok_or_else(|| PatchError::Format("m_StreamData slice overflow".into()))?;
            if end > bundle.nodes[res_idx].data.len() {
                return Err(PatchError::Format(format!(
                    "m_StreamData slice {offset}..{end} exceeds '{path}' length {}",
                    bundle.nodes[res_idx].data.len()
                )));
            }
            let patched =
                compute_patched_texture_bytes(&bundle.nodes[res_idx].data[offset..end], patch)?;
            bundle.nodes[res_idx].data[offset..end].copy_from_slice(&patched);
            bundle.dirty = true;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ReviewedArtworkSpec, TextureUnitPatch};
    use crate::serialized::{
        write_unity_aligned_string, SerializedObject, SerializedType, TypeTreeNode,
        SERIALIZED_VERSION_22, TARGET_WIN64,
    };
    use crate::unityfs::UnityFsNode;

    #[test]
    fn test_apply_graphic_patch_in_bundle_streamed_ress_full_and_sparse() {
        let mut typeless = TypeTreeNode::synthetic(1, "TypelessData", "image data", -1, 0x4001);
        typeless.type_flags = 1;
        let tex_nodes = vec![
            TypeTreeNode::synthetic(0, "Texture2D", "Base", -1, 0),
            TypeTreeNode::synthetic(1, "int", "m_Width", 4, 0),
            TypeTreeNode::synthetic(1, "int", "m_Height", 4, 0),
            typeless,
            TypeTreeNode::synthetic(2, "int", "size", 4, 1),
            TypeTreeNode::synthetic(2, "UInt8", "data", 1, 1),
            TypeTreeNode::synthetic(1, "StreamingInfo", "m_StreamData", -1, 0),
            TypeTreeNode::synthetic(2, "UInt64", "offset", 8, 0),
            TypeTreeNode::synthetic(2, "unsigned int", "size", 4, 0),
            TypeTreeNode::synthetic(2, "string", "path", -1, 0),
        ];

        let stream_path = "archive:/CAB-shared/CAB-shared.resS";
        let make_streamed_tex = |w: i32, h: i32, off: u64, sz: u32| {
            let mut d = Vec::new();
            d.extend_from_slice(&w.to_le_bytes());
            d.extend_from_slice(&h.to_le_bytes());
            d.extend_from_slice(&0u32.to_le_bytes());
            d.extend_from_slice(&off.to_le_bytes());
            d.extend_from_slice(&sz.to_le_bytes());
            write_unity_aligned_string(&mut d, stream_path);
            d
        };

        let tex1_data = make_streamed_tex(4, 4, 0, 16);
        let tex2_data = make_streamed_tex(8, 4, 16, 32);
        let tex1_sha = sha256_hex(&tex1_data);
        let tex2_sha = sha256_hex(&tex2_data);

        let sf = SerializedFile {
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
                nodes: tex_nodes,
                raw_string_buffer: None,
                type_dependencies: vec![],
            }],
            objects: vec![
                SerializedObject {
                    path_id: 101,
                    type_index: 0,
                    data: tex1_data,
                },
                SerializedObject {
                    path_id: 202,
                    type_index: 0,
                    data: tex2_data,
                },
            ],
            trailing_metadata: vec![],
        };
        let sf_bytes = sf.serialize();

        let orig_tex1 = [0x11u8; 16];
        let patched_tex1 = [0xaau8; 16];
        let orig_tex2 = [0x22u8; 32];
        let mut expected_tex2 = orig_tex2;
        expected_tex2[16..32].fill(0xbb);

        let mut ress = Vec::new();
        ress.extend_from_slice(&orig_tex1);
        ress.extend_from_slice(&orig_tex2);

        let mut bundle = UnityFsBundle::new(
            7,
            "5.x.x".into(),
            "2022.3.0f1".into(),
            0x43,
            None,
            0x42,
            0x20000,
            vec![
                UnityFsNode {
                    path: "CAB-shared".into(),
                    flags: 4,
                    data: sf_bytes.clone(),
                },
                UnityFsNode {
                    path: "CAB-shared.resS".into(),
                    flags: 0,
                    data: ress,
                },
            ],
        );
        bundle.dirty = false;

        let full_patch = GraphicPatch {
            asset: "Assets/tex1.png".into(),
            package: "default_package".into(),
            path_id: 101,
            width: 4,
            height: 4,
            source_sha256: tex1_sha,
            source_data_sha256: sha256_hex(&orig_tex1),
            data_hex: hex::encode(patched_tex1),
            reviewed: None,
            bindings: vec![],
        };
        let sparse_patch = GraphicPatch {
            asset: "Assets/tex2.png".into(),
            package: "default_package".into(),
            path_id: 202,
            width: 8,
            height: 4,
            source_sha256: tex2_sha,
            source_data_sha256: sha256_hex(&orig_tex2),
            data_hex: String::new(),
            reviewed: Some(ReviewedArtworkSpec {
                encoded_sha256: sha256_hex(&expected_tex2),
                texture_format: Some(12),
                root_path_id: None,
                root_class: None,
                root_sha256: None,
                patches: vec![TextureUnitPatch {
                    first: 1,
                    data_hex: hex::encode([0xbbu8; 16]),
                }],
            }),
            bindings: vec![],
        };
        let absent_patch = GraphicPatch {
            path_id: 999,
            ..full_patch.clone()
        };

        assert!(!apply_graphic_patch_in_bundle(&mut bundle, &absent_patch).unwrap());
        assert!(!bundle.dirty);

        let mut sf_copy = SerializedFile::parse(&sf_bytes).unwrap();
        assert!(apply_bc3_graphic_patch(&mut sf_copy, &full_patch).is_err());

        assert!(apply_graphic_patch_in_bundle(&mut bundle, &full_patch).unwrap());
        assert!(apply_graphic_patch_in_bundle(&mut bundle, &sparse_patch).unwrap());
        assert!(bundle.dirty);
        assert_eq!(bundle.nodes[0].data, sf_bytes);
        assert_eq!(&bundle.nodes[1].data[0..16], &patched_tex1);
        assert_eq!(&bundle.nodes[1].data[16..48], &expected_tex2);

        let mut short_bundle = bundle.clone();
        short_bundle.nodes[1].data.truncate(20);
        assert!(apply_graphic_patch_in_bundle(&mut short_bundle, &sparse_patch).is_err());
    }
}
