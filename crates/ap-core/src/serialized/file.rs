use super::{
    align8, parse_unity_aligned_string, write_unity_aligned_string, CLASS_ASSET_BUNDLE,
    CLASS_MONO_BEHAVIOUR, SERIALIZED_VERSION_22,
};
use crate::error::{PatchError, Result};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct TypeTreeNode {
    pub version: u16,
    pub level: u8,
    pub type_flags: u8,
    /// Raw offset in the TypeTree string buffer (or `0x8000_0000 | common_idx`).
    pub type_str_offset: u32,
    /// Raw offset in the TypeTree string buffer (or `0x8000_0000 | common_idx`).
    pub name_str_offset: u32,
    pub type_name: String,
    pub name: String,
    pub byte_size: i32,
    pub index: i32,
    pub meta_flag: i32,
    pub ref_type_hash: u64,
}

impl TypeTreeNode {
    /// Construct a synthetic `TypeTreeNode` (used in tests and builders where `raw_string_buffer` is `None`).
    pub fn synthetic(
        level: u8,
        type_name: impl Into<String>,
        name: impl Into<String>,
        byte_size: i32,
        meta_flag: i32,
    ) -> Self {
        Self {
            version: 1,
            level,
            type_flags: 0,
            type_str_offset: 0,
            name_str_offset: 0,
            type_name: type_name.into(),
            name: name.into(),
            byte_size,
            index: 0,
            meta_flag,
            ref_type_hash: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SerializedType {
    pub class_id: i32,
    pub is_stripped: u8,
    pub script_type_index: i16,
    pub script_id: Option<[u8; 16]>,
    pub old_type_hash: [u8; 16],
    pub nodes: Vec<TypeTreeNode>,
    /// Original TypeTree string buffer from disk, preserved verbatim on serialize so `0x80000000`
    /// common-string references and untouched string tables never drift or emit invented names.
    pub raw_string_buffer: Option<Vec<u8>>,
    pub type_dependencies: Vec<i32>,
}

#[derive(Debug, Clone)]
pub struct SerializedObject {
    pub path_id: i64,
    pub type_index: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct SerializedFile {
    pub version: u32,
    pub unity_version: String,
    pub target_platform: u32,
    pub enable_type_tree: bool,
    pub types: Vec<SerializedType>,
    pub objects: Vec<SerializedObject>,
    /// Raw trailing metadata after the objects table (script_types, externals, ref_types, user_info).
    pub trailing_metadata: Vec<u8>,
}

fn read_u32_be(b: &[u8], off: usize) -> Result<u32> {
    if off + 4 > b.len() {
        return Err(PatchError::Format(format!("truncated u32 BE at 0x{off:x}")));
    }
    Ok(u32::from_be_bytes(b[off..off + 4].try_into().unwrap()))
}

fn read_u64_be(b: &[u8], off: usize) -> Result<u64> {
    if off + 8 > b.len() {
        return Err(PatchError::Format(format!("truncated u64 BE at 0x{off:x}")));
    }
    Ok(u64::from_be_bytes(b[off..off + 8].try_into().unwrap()))
}

struct LeReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> LeReader<'a> {
    fn new(buf: &'a [u8], pos: usize) -> Self {
        Self { buf, pos }
    }
    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(PatchError::Format(format!(
                "SerializedFile truncated at 0x{:x} (need {n} bytes)",
                self.pos
            )));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_bytes(1)?[0])
    }
    fn read_i16(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.read_bytes(2)?.try_into().unwrap()))
    }
    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }
    fn read_i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }
    fn read_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }
    fn read_i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }
    /// Read a `u32` element count and reject it unless `count * min_elem_size` bytes remain.
    fn read_count(&mut self, min_elem_size: usize, what: &str) -> Result<usize> {
        let count = self.read_u32()? as usize;
        let remaining = self.buf.len().saturating_sub(self.pos);
        if count.saturating_mul(min_elem_size) > remaining {
            return Err(PatchError::Format(format!(
                "SerializedFile {what} count {count} exceeds the remaining {remaining} bytes"
            )));
        }
        Ok(count)
    }
    fn read_cstr(&mut self) -> Result<String> {
        let start = self.pos;
        while self.pos < self.buf.len() && self.buf[self.pos] != 0 {
            self.pos += 1;
        }
        if self.pos >= self.buf.len() {
            return Err(PatchError::Format(
                "unterminated SerializedFile C-string".into(),
            ));
        }
        let s = String::from_utf8(self.buf[start..self.pos].to_vec())
            .map_err(|e| PatchError::Format(format!("invalid UTF-8: {e}")))?;
        self.pos += 1;
        Ok(s)
    }
    fn align(&mut self, a: usize) {
        let rem = self.pos % a;
        if rem != 0 {
            self.pos += a - rem;
        }
    }
}

/// Built-in Unity common TypeTree string table (high bit `0x80000000` set on string offset).
fn common_type_string(offset: u32) -> Option<&'static str> {
    match offset {
        0 => Some("AABB"),
        5 => Some("AnimationClip"),
        19 => Some("AnimationCurve"),
        34 => Some("AnimationState"),
        49 => Some("Array"),
        55 => Some("Base"),
        60 => Some("BitField"),
        69 => Some("bitset"),
        76 => Some("bool"),
        81 => Some("char"),
        86 => Some("ColorRGBA"),
        96 => Some("Component"),
        106 => Some("data"),
        111 => Some("deque"),
        117 => Some("double"),
        124 => Some("dynamic_array"),
        138 => Some("FastPropertyName"),
        155 => Some("first"),
        161 => Some("float"),
        167 => Some("Font"),
        172 => Some("GameObject"),
        183 => Some("Generic Mono"),
        196 => Some("GradientNEW"),
        208 => Some("GUID"),
        213 => Some("GUIStyle"),
        222 => Some("int"),
        226 => Some("list"),
        231 => Some("long long"),
        241 => Some("map"),
        245 => Some("Matrix4x4f"),
        256 => Some("MdFour"),
        263 => Some("MonoBehaviour"),
        277 => Some("MonoScript"),
        288 => Some("m_ByteSize"),
        299 => Some("m_Curve"),
        307 => Some("m_EditorClassIdentifier"),
        331 => Some("m_EditorHideFlags"),
        349 => Some("m_Enabled"),
        359 => Some("m_ExtensionPtr"),
        374 => Some("m_GameObject"),
        387 => Some("m_Index"),
        395 => Some("m_IsArray"),
        405 => Some("m_IsStatic"),
        416 => Some("m_MetaFlag"),
        427 => Some("m_Name"),
        434 => Some("m_ObjectHideFlags"),
        452 => Some("m_PrefabInternal"),
        469 => Some("m_PrefabParentObject"),
        490 => Some("m_Script"),
        499 => Some("m_StaticEditorFlags"),
        519 => Some("m_Type"),
        526 => Some("m_Version"),
        536 => Some("Object"),
        543 => Some("pair"),
        548 => Some("PPtr<Component>"),
        564 => Some("PPtr<GameObject>"),
        581 => Some("PPtr<Material>"),
        596 => Some("PPtr<MonoBehaviour>"),
        616 => Some("PPtr<MonoScript>"),
        633 => Some("PPtr<Object>"),
        646 => Some("PPtr<Prefab>"),
        659 => Some("PPtr<Sprite>"),
        672 => Some("PPtr<TextAsset>"),
        688 => Some("PPtr<Texture>"),
        702 => Some("PPtr<Texture2D>"),
        718 => Some("PPtr<Transform>"),
        734 => Some("Prefab"),
        741 => Some("Quaternionf"),
        753 => Some("Rectf"),
        759 => Some("RectInt"),
        767 => Some("RectOffset"),
        778 => Some("second"),
        785 => Some("set"),
        789 => Some("short"),
        795 => Some("size"),
        800 => Some("SInt16"),
        807 => Some("SInt32"),
        814 => Some("SInt64"),
        821 => Some("SInt8"),
        827 => Some("staticvector"),
        840 => Some("string"),
        847 => Some("TextAsset"),
        857 => Some("TextMesh"),
        866 => Some("Texture"),
        874 => Some("Texture2D"),
        884 => Some("Transform"),
        894 => Some("TypelessData"),
        907 => Some("UInt16"),
        914 => Some("UInt32"),
        921 => Some("UInt64"),
        928 => Some("UInt8"),
        934 => Some("unsigned int"),
        947 => Some("unsigned long long"),
        966 => Some("unsigned short"),
        981 => Some("vector"),
        988 => Some("Vector2f"),
        997 => Some("Vector3f"),
        1006 => Some("Vector4f"),
        1015 => Some("m_ScriptingClassIdentifier"),
        1042 => Some("Gradient"),
        1051 => Some("Type*"),
        1057 => Some("int2_storage"),
        1070 => Some("int3_storage"),
        1083 => Some("BoundsInt"),
        1093 => Some("m_CorrespondingSourceObject"),
        1121 => Some("m_PrefabInstance"),
        1138 => Some("m_PrefabAsset"),
        1152 => Some("FileSize"),
        1161 => Some("Hash128"),
        _ => None,
    }
}

fn read_type_string(str_buf: &[u8], offset: u32) -> Result<String> {
    if (offset & 0x8000_0000) != 0 {
        let idx = offset & 0x7fff_ffff;
        return Ok(common_type_string(idx)
            .map(str::to_string)
            .unwrap_or_else(|| format!("common_{idx}")));
    }
    let off = offset as usize;
    if off >= str_buf.len() {
        return Err(PatchError::Format(format!(
            "TypeTree string offset 0x{off:x} out of bounds"
        )));
    }
    let mut end = off;
    while end < str_buf.len() && str_buf[end] != 0 {
        end += 1;
    }
    String::from_utf8(str_buf[off..end].to_vec())
        .map_err(|e| PatchError::Format(format!("invalid UTF-8 in TypeTree string: {e}")))
}

/// Bytes in one object-table entry: path_id, byte_start, byte_size, type_index.
const OBJECT_ENTRY_SIZE: usize = 8 + 8 + 4 + 4;

impl SerializedFile {
    /// Parse a Unity SerializedFile v22 (little-endian body, big-endian 48-byte header).
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < 0x30 {
            return Err(PatchError::Format(
                "SerializedFile shorter than 48 bytes".into(),
            ));
        }
        let version = read_u32_be(buf, 8)?;
        if version != SERIALIZED_VERSION_22 {
            return Err(PatchError::Unsupported(format!(
                "unsupported SerializedFile version {version} (expected 22)"
            )));
        }
        let endian = buf[0x10];
        if endian != 0 {
            return Err(PatchError::Unsupported(
                "big-endian SerializedFile unsupported".into(),
            ));
        }
        let metadata_size = read_u32_be(buf, 0x14)? as usize;
        let file_size = read_u64_be(buf, 0x18)? as usize;
        let data_offset = read_u64_be(buf, 0x20)? as usize;
        if file_size != buf.len() || data_offset < 0x30 + metadata_size || data_offset > file_size {
            return Err(PatchError::Format(format!(
                "invalid SerializedFile bounds: meta=0x{metadata_size:x} data=0x{data_offset:x} size=0x{file_size:x}"
            )));
        }

        let meta_end = 0x30 + metadata_size;
        let mut r = LeReader::new(&buf[..meta_end], 0x30);
        let unity_version = r.read_cstr()?;
        let target_platform = r.read_u32()?;
        let enable_type_tree = r.read_u8()? != 0;

        let type_count = r.read_u32()? as usize;
        if type_count > 10_000 {
            return Err(PatchError::Format(format!(
                "excessive type count {type_count}"
            )));
        }
        let mut types = Vec::with_capacity(type_count);
        for _ in 0..type_count {
            let class_id = r.read_i32()?;
            let is_stripped = r.read_u8()?;
            let script_type_index = r.read_i16()?;
            let script_id = if class_id == CLASS_MONO_BEHAVIOUR {
                let mut h = [0u8; 16];
                h.copy_from_slice(r.read_bytes(16)?);
                Some(h)
            } else {
                None
            };
            let mut old_type_hash = [0u8; 16];
            old_type_hash.copy_from_slice(r.read_bytes(16)?);

            let mut nodes = Vec::new();
            let mut raw_string_buffer = None;
            let mut type_dependencies = Vec::new();
            if enable_type_tree {
                let node_count = r.read_u32()? as usize;
                let str_buf_size = r.read_u32()? as usize;
                let node_bytes = r.read_bytes(node_count.saturating_mul(32))?;
                let str_buf = r.read_bytes(str_buf_size)?;
                raw_string_buffer = Some(str_buf.to_vec());

                nodes.reserve(node_count);
                for chunk in node_bytes.as_chunks::<32>().0 {
                    let version = u16::from_le_bytes(chunk[0..2].try_into().unwrap());
                    let level = chunk[2];
                    let type_flags = chunk[3];
                    let type_str_offset = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
                    let name_str_offset = u32::from_le_bytes(chunk[8..12].try_into().unwrap());
                    let byte_size = i32::from_le_bytes(chunk[12..16].try_into().unwrap());
                    let index = i32::from_le_bytes(chunk[16..20].try_into().unwrap());
                    let meta_flag = i32::from_le_bytes(chunk[20..24].try_into().unwrap());
                    let ref_type_hash = u64::from_le_bytes(chunk[24..32].try_into().unwrap());
                    nodes.push(TypeTreeNode {
                        version,
                        level,
                        type_flags,
                        type_str_offset,
                        name_str_offset,
                        type_name: read_type_string(str_buf, type_str_offset)?,
                        name: read_type_string(str_buf, name_str_offset)?,
                        byte_size,
                        index,
                        meta_flag,
                        ref_type_hash,
                    });
                }

                let dep_count = r.read_count(4, "type dependency")?;
                type_dependencies.reserve(dep_count);
                for _ in 0..dep_count {
                    type_dependencies.push(r.read_i32()?);
                }
            }

            types.push(SerializedType {
                class_id,
                is_stripped,
                script_type_index,
                script_id,
                old_type_hash,
                nodes,
                raw_string_buffer,
                type_dependencies,
            });
        }

        let obj_count = r.read_count(OBJECT_ENTRY_SIZE, "object")?;
        let mut slots = Vec::with_capacity(obj_count);
        for _ in 0..obj_count {
            r.align(4);
            let path_id = r.read_i64()?;
            let byte_start = r.read_u64()? as usize;
            let byte_size = r.read_u32()? as usize;
            let type_index = r.read_i32()?;
            if usize::try_from(type_index).map_or(true, |i| i >= types.len()) {
                return Err(PatchError::Format(format!(
                    "object path_id={path_id} type_index {type_index} outside {} types",
                    types.len()
                )));
            }
            let abs_start = data_offset
                .checked_add(byte_start)
                .ok_or_else(|| PatchError::Format("object byte_start overflow".into()))?;
            let abs_end = abs_start
                .checked_add(byte_size)
                .ok_or_else(|| PatchError::Format("object byte_size overflow".into()))?;
            if abs_end > buf.len() {
                return Err(PatchError::Format(format!(
                    "object path_id={path_id} exceeds SerializedFile length"
                )));
            }
            slots.push((abs_start, abs_end, path_id, type_index));
        }
        // In-place serialization rewrites each object's slot; aliased slots would let one edit
        // change another object. Checking before copying also bounds the total copied payload by
        // the file length, so N aliased slots cannot force N copies of the data region.
        let mut sorted: Vec<_> = slots.iter().filter(|s| s.0 < s.1).collect();
        sorted.sort_unstable();
        if let Some(pair) = sorted.windows(2).find(|w| w[1].0 < w[0].1) {
            return Err(PatchError::Format(format!(
                "objects path_id={} and path_id={} overlap",
                pair[0].2, pair[1].2
            )));
        }
        let objects = slots
            .into_iter()
            .map(|(start, end, path_id, type_index)| SerializedObject {
                path_id,
                type_index,
                data: buf[start..end].to_vec(),
            })
            .collect();

        let trailing_metadata = if r.pos <= meta_end {
            buf[r.pos..meta_end].to_vec()
        } else {
            return Err(PatchError::Format(
                "objects table overran metadata_size".into(),
            ));
        };

        Ok(Self {
            version,
            unity_version,
            target_platform,
            enable_type_tree,
            types,
            objects,
            trailing_metadata,
        })
    }

    /// Serialize back to a valid Unity SerializedFile v22 binary blob (8-byte aligned object payloads).
    /// Preserves raw TypeTree string offsets and `raw_string_buffer` verbatim when parsed from disk.
    pub fn serialize(&self) -> Vec<u8> {
        self.serialize_with_min_data_offset(0x1000)
    }

    fn serialize_with_min_data_offset(&self, min_data_offset: usize) -> Vec<u8> {
        let mut meta = Vec::new();
        meta.extend_from_slice(self.unity_version.as_bytes());
        meta.push(0);
        meta.extend_from_slice(&self.target_platform.to_le_bytes());
        meta.push(u8::from(self.enable_type_tree));

        meta.extend_from_slice(&(self.types.len() as u32).to_le_bytes());
        for t in &self.types {
            meta.extend_from_slice(&t.class_id.to_le_bytes());
            meta.push(t.is_stripped);
            meta.extend_from_slice(&t.script_type_index.to_le_bytes());
            if t.class_id == CLASS_MONO_BEHAVIOUR {
                meta.extend_from_slice(&t.script_id.unwrap_or([0u8; 16]));
            }
            meta.extend_from_slice(&t.old_type_hash);

            if self.enable_type_tree {
                let (encoded_nodes, str_buf) = if let Some(raw_buf) = &t.raw_string_buffer {
                    let mut encoded = Vec::with_capacity(t.nodes.len() * 32);
                    for n in &t.nodes {
                        encoded.extend_from_slice(&n.version.to_le_bytes());
                        encoded.push(n.level);
                        encoded.push(n.type_flags);
                        encoded.extend_from_slice(&n.type_str_offset.to_le_bytes());
                        encoded.extend_from_slice(&n.name_str_offset.to_le_bytes());
                        encoded.extend_from_slice(&n.byte_size.to_le_bytes());
                        encoded.extend_from_slice(&n.index.to_le_bytes());
                        encoded.extend_from_slice(&n.meta_flag.to_le_bytes());
                        encoded.extend_from_slice(&n.ref_type_hash.to_le_bytes());
                    }
                    (encoded, raw_buf.clone())
                } else {
                    let mut str_buf = Vec::new();
                    let mut str_offsets: HashMap<String, u32> = HashMap::new();
                    let mut intern_str = |s: &str| -> u32 {
                        if let Some(&off) = str_offsets.get(s) {
                            return off;
                        }
                        let off = str_buf.len() as u32;
                        str_buf.extend_from_slice(s.as_bytes());
                        str_buf.push(0);
                        str_offsets.insert(s.to_string(), off);
                        off
                    };

                    let mut encoded = Vec::with_capacity(t.nodes.len() * 32);
                    for n in &t.nodes {
                        let t_off = if (n.type_str_offset & 0x8000_0000) != 0 {
                            n.type_str_offset
                        } else {
                            intern_str(&n.type_name)
                        };
                        let n_off = if (n.name_str_offset & 0x8000_0000) != 0 {
                            n.name_str_offset
                        } else {
                            intern_str(&n.name)
                        };
                        encoded.extend_from_slice(&n.version.to_le_bytes());
                        encoded.push(n.level);
                        encoded.push(n.type_flags);
                        encoded.extend_from_slice(&t_off.to_le_bytes());
                        encoded.extend_from_slice(&n_off.to_le_bytes());
                        encoded.extend_from_slice(&n.byte_size.to_le_bytes());
                        encoded.extend_from_slice(&n.index.to_le_bytes());
                        encoded.extend_from_slice(&n.meta_flag.to_le_bytes());
                        encoded.extend_from_slice(&n.ref_type_hash.to_le_bytes());
                    }
                    (encoded, str_buf)
                };

                meta.extend_from_slice(&(t.nodes.len() as u32).to_le_bytes());
                meta.extend_from_slice(&(str_buf.len() as u32).to_le_bytes());
                meta.extend_from_slice(&encoded_nodes);
                meta.extend_from_slice(&str_buf);
                meta.extend_from_slice(&(t.type_dependencies.len() as u32).to_le_bytes());
                for d in &t.type_dependencies {
                    meta.extend_from_slice(&d.to_le_bytes());
                }
            }
        }

        // Build object payload block first to know exact byte_start offsets
        let mut obj_data = Vec::new();
        let mut obj_starts = Vec::with_capacity(self.objects.len());
        for obj in &self.objects {
            while obj_data.len() % 8 != 0 {
                obj_data.push(0);
            }
            obj_starts.push(obj_data.len() as u64);
            obj_data.extend_from_slice(&obj.data);
        }

        meta.extend_from_slice(&(self.objects.len() as u32).to_le_bytes());
        for (obj, start) in self.objects.iter().zip(obj_starts.iter()) {
            while (0x30 + meta.len()) % 4 != 0 {
                meta.push(0);
            }
            meta.extend_from_slice(&obj.path_id.to_le_bytes());
            meta.extend_from_slice(&start.to_le_bytes());
            meta.extend_from_slice(&(obj.data.len() as u32).to_le_bytes());
            meta.extend_from_slice(&obj.type_index.to_le_bytes());
        }

        if self.trailing_metadata.is_empty() {
            // Empty script_types (0), externals (0), ref_types (0), user_info ("")
            meta.extend_from_slice(&0u32.to_le_bytes());
            meta.extend_from_slice(&0u32.to_le_bytes());
            meta.extend_from_slice(&0u32.to_le_bytes());
            meta.push(0);
        } else {
            meta.extend_from_slice(&self.trailing_metadata);
        }

        let metadata_size = meta.len() as u32;
        let data_offset = align8(0x30 + meta.len()).max(min_data_offset);
        let file_size = data_offset + obj_data.len();

        let mut out = Vec::with_capacity(file_size);
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&self.version.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes()); // endian = 0 + 3 reserved
        out.extend_from_slice(&metadata_size.to_be_bytes());
        out.extend_from_slice(&(file_size as u64).to_be_bytes());
        out.extend_from_slice(&(data_offset as u64).to_be_bytes());
        out.extend_from_slice(&0u64.to_be_bytes());
        out.extend_from_slice(&meta);
        while out.len() < data_offset {
            out.push(0);
        }
        out.extend_from_slice(&obj_data);
        out
    }

    /// Attempt an in-place patch against `original_raw` so untouched objects, `data_offset`, and
    /// total file size remain byte-identical. Returns `Some(patched)` when every modified object
    /// fits within its original byte span, or `None` if any object grew past its original slot.
    fn try_serialize_in_place(&self, original_raw: &[u8]) -> Option<Vec<u8>> {
        if original_raw.len() < 0x30 {
            return None;
        }
        let version = read_u32_be(original_raw, 8).ok()?;
        if version != self.version || original_raw[0x10] != 0 {
            return None;
        }
        let file_size = read_u64_be(original_raw, 0x18).ok()? as usize;
        let data_offset = read_u64_be(original_raw, 0x20).ok()? as usize;
        if file_size != original_raw.len() || data_offset > file_size {
            return None;
        }

        let mut r = LeReader::new(original_raw, 0x30);
        let _u_ver = r.read_cstr().ok()?;
        let _platform = r.read_u32().ok()?;
        let enable_tt = r.read_u8().ok()? != 0;
        let type_count = r.read_u32().ok()? as usize;
        for _ in 0..type_count {
            let class_id = r.read_i32().ok()?;
            let _ = r.read_bytes(3).ok()?;
            if class_id == CLASS_MONO_BEHAVIOUR {
                let _ = r.read_bytes(16).ok()?;
            }
            let _ = r.read_bytes(16).ok()?;
            if enable_tt {
                let nc = r.read_u32().ok()? as usize;
                let ss = r.read_u32().ok()? as usize;
                let _ = r.read_bytes(nc.checked_mul(32)?).ok()?;
                let _ = r.read_bytes(ss).ok()?;
                let dc = r.read_u32().ok()? as usize;
                let _ = r.read_bytes(dc.checked_mul(4)?).ok()?;
            }
        }

        let obj_count = r.read_u32().ok()? as usize;
        if obj_count != self.objects.len() {
            return None;
        }

        let mut updates: Vec<(usize, usize, usize, &[u8])> = Vec::new();
        for obj in &self.objects {
            r.align(4);
            let entry_pos = r.pos;
            let orig_pid = r.read_i64().ok()?;
            let orig_start = r.read_u64().ok()? as usize;
            let orig_size = r.read_u32().ok()? as usize;
            let orig_tidx = r.read_i32().ok()?;
            if orig_pid != obj.path_id || orig_tidx != obj.type_index {
                return None;
            }
            let abs_start = data_offset.checked_add(orig_start)?;
            let abs_end = abs_start.checked_add(orig_size)?;
            if abs_end > original_raw.len() {
                return None;
            }
            if obj.data.as_slice() != &original_raw[abs_start..abs_end] {
                if obj.data.len() > orig_size {
                    return None;
                }
                updates.push((entry_pos, abs_start, orig_size, obj.data.as_slice()));
            }
        }

        let mut out = original_raw.to_vec();
        for (entry_pos, abs_start, orig_size, new_data) in updates {
            out[abs_start..abs_start + new_data.len()].copy_from_slice(new_data);
            out[abs_start + new_data.len()..abs_start + orig_size].fill(0);
            out[entry_pos + 16..entry_pos + 20]
                .copy_from_slice(&(new_data.len() as u32).to_le_bytes());
        }
        Some(out)
    }

    /// Serialize preserving the original layout in-place whenever all modified objects fit in
    /// their original slots (keeping untouched UnityFS blocks byte-identical), falling back to a
    /// full rebuild otherwise.
    pub fn serialize_preserving_layout(&self, original_raw: &[u8]) -> Vec<u8> {
        if let Some(in_place) = self.try_serialize_in_place(original_raw) {
            return in_place;
        }
        let orig_data_off = read_u64_be(original_raw, 0x20)
            .map(|v| v as usize)
            .unwrap_or(0x1000)
            .max(0x1000);
        self.serialize_with_min_data_offset(orig_data_off)
    }

    /// Serialize preserving the exact original byte length of `original_raw` (required for
    /// launcher-checked files such as `resources.assets`). Patches in-place when possible, or
    /// repacks and zero-pads trailing bytes to `original_raw.len()`.
    pub fn serialize_exact_size(&self, original_raw: &[u8]) -> Result<Vec<u8>> {
        if let Some(in_place) = self.try_serialize_in_place(original_raw) {
            return Ok(in_place);
        }
        let orig_len = original_raw.len();
        let orig_data_off = read_u64_be(original_raw, 0x20)
            .map(|v| v as usize)
            .unwrap_or(0x1000);
        let mut out = self.serialize_with_min_data_offset(orig_data_off.max(0x1000));
        if out.len() > orig_len {
            out = self.serialize_with_min_data_offset(0x1000);
        }
        if out.len() > orig_len {
            return Err(PatchError::Format(format!(
                "rebuilt SerializedFile ({} B) exceeds required exact size ({orig_len} B)",
                out.len()
            )));
        }
        if out.len() < orig_len {
            out.resize(orig_len, 0);
            out[0x18..0x20].copy_from_slice(&(orig_len as u64).to_be_bytes());
        }
        Ok(out)
    }

    pub fn object_class_id(&self, obj: &SerializedObject) -> Option<i32> {
        self.types.get(obj.type_index as usize).map(|t| t.class_id)
    }

    pub fn object_type(&self, obj: &SerializedObject) -> Option<&SerializedType> {
        self.types.get(obj.type_index as usize)
    }
}

/// Parse all `AssetBundle` (class 142) objects in `sf` and return the local `path_id`s
/// (`m_FileID == 0`) mapped to `asset_path` (case-insensitive) inside `m_Container`.
pub fn resolve_assetbundle_container_path_ids(
    sf: &SerializedFile,
    asset_path: &str,
) -> Result<Vec<i64>> {
    let mut matches = Vec::new();
    for obj in &sf.objects {
        if sf.object_class_id(obj) != Some(CLASS_ASSET_BUNDLE) {
            continue;
        }
        let buf = &obj.data;
        let mut pos = 0usize;
        let _m_name = parse_unity_aligned_string(buf, &mut pos)?;
        if pos + 4 > buf.len() {
            return Err(PatchError::Format(
                "AssetBundle truncated at m_PreloadTable".into(),
            ));
        }
        let preload_count = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let preload_bytes = preload_count
            .checked_mul(12)
            .ok_or_else(|| PatchError::Format("AssetBundle m_PreloadTable overflow".into()))?;
        if pos + preload_bytes > buf.len() {
            return Err(PatchError::Format(
                "AssetBundle m_PreloadTable out of bounds".into(),
            ));
        }
        pos += preload_bytes;

        if pos + 4 > buf.len() {
            return Err(PatchError::Format(
                "AssetBundle truncated at m_Container".into(),
            ));
        }
        let container_count = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if container_count > 1_000_000 {
            return Err(PatchError::Format(format!(
                "AssetBundle m_Container excessive count {container_count}"
            )));
        }
        for _ in 0..container_count {
            let key = parse_unity_aligned_string(buf, &mut pos)?;
            if pos + 20 > buf.len() {
                return Err(PatchError::Format(
                    "AssetBundle m_Container AssetInfo truncated".into(),
                ));
            }
            let _preload_index = i32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
            let _preload_size = i32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap());
            let file_id = i32::from_le_bytes(buf[pos + 8..pos + 12].try_into().unwrap());
            let path_id = i64::from_le_bytes(buf[pos + 12..pos + 20].try_into().unwrap());
            pos += 20;
            if file_id == 0 && key.eq_ignore_ascii_case(asset_path) && !matches.contains(&path_id) {
                matches.push(path_id);
            }
        }
    }
    Ok(matches)
}

/// Encode a minimal valid Unity `AssetBundle` (class 142) object payload mapping asset paths to
/// local `path_id`s (`m_FileID = 0`).
pub fn encode_assetbundle_object(name: &str, container_entries: &[(&str, i64)]) -> Vec<u8> {
    let mut out = Vec::new();
    write_unity_aligned_string(&mut out, name);
    out.extend_from_slice(&0u32.to_le_bytes()); // m_PreloadTable.size = 0
    out.extend_from_slice(&(container_entries.len() as u32).to_le_bytes());
    for &(path, path_id) in container_entries {
        write_unity_aligned_string(&mut out, path);
        out.extend_from_slice(&0i32.to_le_bytes()); // preloadIndex
        out.extend_from_slice(&0i32.to_le_bytes()); // preloadSize
        out.extend_from_slice(&0i32.to_le_bytes()); // fileID = 0 (local)
        out.extend_from_slice(&path_id.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serialized::{decode_text_asset, encode_text_asset, CLASS_TEXT_ASSET, TARGET_WIN64};

    #[test]
    fn test_serialized_file_preserves_common_string_refs_verbatim() {
        let nodes = vec![
            TypeTreeNode {
                version: 1,
                level: 0,
                type_flags: 0,
                type_str_offset: 0x8000_0000 | 263, // "MonoBehaviour"
                name_str_offset: 0x8000_0000 | 55,  // "Base"
                type_name: "MonoBehaviour".into(),
                name: "Base".into(),
                byte_size: -1,
                index: 0,
                meta_flag: 0,
                ref_type_hash: 0,
            },
            TypeTreeNode {
                version: 1,
                level: 1,
                type_flags: 0,
                type_str_offset: 0x8000_0000 | 840,
                name_str_offset: 0x8000_0000 | 0x777, // unmapped common string index
                type_name: "string".into(),
                name: "common_1911".into(),
                byte_size: -1,
                index: 1,
                meta_flag: 0x4000,
                ref_type_hash: 0,
            },
        ];

        let sf = SerializedFile {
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
                path_id: 1,
                type_index: 0,
                data: vec![0, 0, 0, 0],
            }],
            trailing_metadata: vec![],
        };

        let raw1 = sf.serialize();
        assert!(!raw1.windows(11).any(|w| w == b"common_1911"));

        let parsed = SerializedFile::parse(&raw1).unwrap();
        assert_eq!(parsed.types[0].nodes[0].type_str_offset, 0x8000_0000 | 263);
        assert_eq!(parsed.types[0].nodes[1].type_name, "string");
        assert_eq!(
            parsed.types[0].nodes[1].name_str_offset,
            0x8000_0000 | 0x777
        );
        assert_eq!(parsed.types[0].raw_string_buffer.as_deref(), Some(&[][..]));

        let raw2 = parsed.serialize();
        assert_eq!(raw1, raw2);
    }

    #[test]
    fn test_assetbundle_container_resolution() {
        let ab_blob = encode_assetbundle_object(
            "ui_home.bundle",
            &[
                ("assets/resourceslang/jp/ui/statictext/ui_home.asset", 777),
                ("assets/other.asset", 888),
            ],
        );
        let sf = SerializedFile {
            version: SERIALIZED_VERSION_22,
            unity_version: "0.0.0".into(),
            target_platform: TARGET_WIN64,
            enable_type_tree: false,
            types: vec![SerializedType {
                class_id: CLASS_ASSET_BUNDLE,
                is_stripped: 0,
                script_type_index: -1,
                script_id: None,
                old_type_hash: [0; 16],
                nodes: vec![],
                raw_string_buffer: None,
                type_dependencies: vec![],
            }],
            objects: vec![SerializedObject {
                path_id: 1,
                type_index: 0,
                data: ab_blob,
            }],
            trailing_metadata: vec![],
        };
        let ids = resolve_assetbundle_container_path_ids(
            &sf,
            "Assets/ResourcesLang/jp/UI/StaticText/ui_home.asset",
        )
        .unwrap();
        assert_eq!(ids, vec![777]);
    }

    #[test]
    fn test_serialize_preserving_layout_and_exact_size() {
        let orig_sf = SerializedFile {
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
                    path_id: 1,
                    type_index: 0,
                    data: encode_text_asset("first", &"A".repeat(200)),
                },
                SerializedObject {
                    path_id: 2,
                    type_index: 0,
                    data: encode_text_asset("second", &"B".repeat(120)),
                },
            ],
            trailing_metadata: vec![],
        };
        let orig_raw = orig_sf.serialize();

        let mut shrunk = SerializedFile::parse(&orig_raw).unwrap();
        shrunk.objects[0].data = encode_text_asset("first", &"X".repeat(80));
        let in_place = shrunk.serialize_preserving_layout(&orig_raw);
        assert_eq!(in_place.len(), orig_raw.len());
        let reparsed = SerializedFile::parse(&in_place).unwrap();
        assert_eq!(
            decode_text_asset(&reparsed.objects[0].data).unwrap().1,
            "X".repeat(80)
        );
        assert_eq!(
            decode_text_asset(&reparsed.objects[1].data).unwrap().1,
            "B".repeat(120)
        );

        let mut mixed = SerializedFile::parse(&orig_raw).unwrap();
        mixed.objects[0].data = encode_text_asset("first", &"Y".repeat(40));
        mixed.objects[1].data = encode_text_asset("second", &"Z".repeat(200));
        let exact = mixed.serialize_exact_size(&orig_raw).unwrap();
        assert_eq!(exact.len(), orig_raw.len());
        let reparsed2 = SerializedFile::parse(&exact).unwrap();
        assert_eq!(
            decode_text_asset(&reparsed2.objects[0].data).unwrap().1,
            "Y".repeat(40)
        );
        assert_eq!(
            decode_text_asset(&reparsed2.objects[1].data).unwrap().1,
            "Z".repeat(200)
        );

        let mut oversized = SerializedFile::parse(&orig_raw).unwrap();
        oversized.objects[0].data = encode_text_asset("first", &"Q".repeat(600));
        assert!(oversized.serialize_exact_size(&orig_raw).is_err());
    }
}
