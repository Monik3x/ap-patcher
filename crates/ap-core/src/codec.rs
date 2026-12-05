use crate::catalog::BinaryProfile;
use crate::error::{PatchError, Result};
use aes::cipher::{
    block_padding::Pkcs7, BlockDecryptMut, BlockEncrypt, BlockEncryptMut, KeyInit, KeyIvInit,
};
use aes::{Aes128, Aes256};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, OpKind, Register};
use std::collections::HashMap;

type Aes256CbcDec = cbc::Decryptor<Aes256>;
type Aes256CbcEnc = cbc::Encryptor<Aes256>;

pub const PROTECTED_METADATA_MAGIC: u32 = 0x1357_FEDA;
pub const CODEPHIL_MAGIC: &[u8; 8] = b"CODEPHIL";
pub const IL2CPP_METADATA_SANITY: u32 = 0xFAB1_1BAF;
pub const IL2CPP_METADATA_VERSION: u32 = 31; // 0x1f
pub const UNITYCN_SIGNATURE: &[u8; 16] = b"#$manjuuunity*!@";
pub const MMAP_HEADER_SIZE: usize = 0x1018;
pub const DECODER_MAX_STEPS_PER_ROUND: usize = 50;

/// All cryptographic keys extracted dynamically from the game's `GameAssembly.dll` + `global-metadata.dat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameKeys {
    pub mmap_aes_key: [u8; 32],
    pub mmap_aes_iv: [u8; 16],
    pub bundle_aes128_key: [u8; 16],
    pub prefs_xor_key: [u8; 16],
}

// ---------------------------------------------------------------------------
// 1. PE RVA slicing (for GameAssembly.dll dispatch extraction)
// ---------------------------------------------------------------------------

/// Slice `len` bytes starting at `rva` inside a PE32+ image buffer.
pub fn pe_rva_slice(pe_bytes: &[u8], rva: u32, len: usize) -> Result<&[u8]> {
    if pe_bytes.len() < 0x40 || &pe_bytes[0..2] != b"MZ" {
        return Err(PatchError::Format("invalid PE DOS signature".into()));
    }
    let pe_off = u32::from_le_bytes(pe_bytes[0x3c..0x40].try_into().unwrap()) as usize;
    if pe_off + 24 > pe_bytes.len() || &pe_bytes[pe_off..pe_off + 4] != b"PE\0\0" {
        return Err(PatchError::Format("invalid PE header signature".into()));
    }
    let num_sections =
        u16::from_le_bytes(pe_bytes[pe_off + 6..pe_off + 8].try_into().unwrap()) as usize;
    let opt_hdr_size =
        u16::from_le_bytes(pe_bytes[pe_off + 20..pe_off + 22].try_into().unwrap()) as usize;
    let sec_table = pe_off + 24 + opt_hdr_size;

    for i in 0..num_sections {
        let s = sec_table + i * 40;
        if s + 40 > pe_bytes.len() {
            break;
        }
        let virt_size = u32::from_le_bytes(pe_bytes[s + 8..s + 12].try_into().unwrap());
        let virt_addr = u32::from_le_bytes(pe_bytes[s + 12..s + 16].try_into().unwrap());
        let raw_size = u32::from_le_bytes(pe_bytes[s + 16..s + 20].try_into().unwrap());
        let raw_ptr = u32::from_le_bytes(pe_bytes[s + 20..s + 24].try_into().unwrap());
        let span = virt_size.max(raw_size);
        if rva >= virt_addr && (rva - virt_addr) < span {
            let delta = (rva - virt_addr) as usize;
            let file_off = raw_ptr as usize + delta;
            if file_off + len <= pe_bytes.len() && delta + len <= raw_size as usize {
                return Ok(&pe_bytes[file_off..file_off + len]);
            }
            return Err(PatchError::Format(format!(
                "PE RVA 0x{rva:x}+{len} exceeds raw section bounds"
            )));
        }
    }
    Err(PatchError::Format(format!(
        "PE RVA 0x{rva:x} not mapped in any section"
    )))
}

// ---------------------------------------------------------------------------
// 2. Protected IL2CPP global-metadata.dat x86-64 decoder (iced-x86 emulator)
// ---------------------------------------------------------------------------

/// Decode a protected `global-metadata.dat` (`0x1357feda` + `CODEPHIL`) by emulating
/// the x86-64 dispatch handlers from `GameAssembly.dll`.
/// Enforces IL2CPP metadata magic `0xFAB11BAF` and version `31` (`0x1f`).
pub fn decode_protected_metadata(
    assembly_pe: &[u8],
    metadata_bytes: &[u8],
    dispatch: [u32; 3],
) -> Result<Vec<u8>> {
    if metadata_bytes.len() < 8 {
        return Err(PatchError::Format("metadata file too small".into()));
    }
    let magic = u32::from_le_bytes(metadata_bytes[0..4].try_into().unwrap());
    if magic == IL2CPP_METADATA_SANITY {
        let ver = u32::from_le_bytes(metadata_bytes[4..8].try_into().unwrap());
        if ver != IL2CPP_METADATA_VERSION {
            return Err(PatchError::Unsupported(format!(
                "unsupported IL2CPP metadata version {ver} (expected {IL2CPP_METADATA_VERSION})"
            )));
        }
        return Ok(metadata_bytes.to_vec());
    }
    if magic != PROTECTED_METADATA_MAGIC {
        return Err(PatchError::Crypto(format!(
            "unsupported metadata magic 0x{magic:08x}"
        )));
    }
    let payload_len = u32::from_le_bytes(metadata_bytes[4..8].try_into().unwrap()) as usize;
    if payload_len + 0x148 != metadata_bytes.len() {
        return Err(PatchError::Format(format!(
            "protected metadata length mismatch: header {payload_len} + 0x148 != {}",
            metadata_bytes.len()
        )));
    }

    let table256 = &metadata_bytes[0x08..0x108];
    let round_ops = &metadata_bytes[0x108..0x148];
    let enc_payload = &metadata_bytes[0x148..];

    let [start_rva, end_rva, table_rva] = dispatch;
    if end_rva <= start_rva {
        return Err(PatchError::Format("invalid dispatch RVA range".into()));
    }
    let code_bytes = pe_rva_slice(assembly_pe, start_rva, (end_rva - start_rva) as usize)?;
    let table_bytes = pe_rva_slice(assembly_pe, table_rva, 256 * 4)?;

    let mut insns: HashMap<u64, Instruction> = HashMap::new();
    let mut decoder = Decoder::with_ip(64, code_bytes, start_rva as u64, DecoderOptions::NONE);
    while decoder.can_decode() {
        let insn = decoder.decode();
        if insn.is_invalid() {
            return Err(PatchError::Crypto(
                "invalid x86 instruction in metadata decoder".into(),
            ));
        }
        insns.insert(insn.ip(), insn);
    }

    let mut dispatch_table = [0u32; 256];
    for (i, slot) in dispatch_table.iter_mut().enumerate() {
        *slot = u32::from_le_bytes(table_bytes[i * 4..i * 4 + 4].try_into().unwrap());
    }

    // Handlers branch only through direct `jmp`, so each round's instructions are fixed.
    let rounds = round_ops
        .iter()
        .map(|&op| handler_path(&insns, dispatch_table[op as usize] as u64, end_rva as u64))
        .collect::<Result<Vec<_>>>()?;

    // Blocks are independent, so decode contiguous runs of them on every core.
    let mut decoded = enc_payload.to_vec();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let run_len = decoded.len().div_ceil(64).div_ceil(threads).max(1) * 64;
    let rounds = &rounds;
    std::thread::scope(|s| {
        let workers: Vec<_> = decoded
            .chunks_mut(run_len)
            .map(|run| {
                s.spawn(move || {
                    run.chunks_mut(64)
                        .try_for_each(|block| emulate_metadata_block(rounds, table256, block))
                })
            })
            .collect();
        workers
            .into_iter()
            .try_for_each(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
    })?;

    if decoded.len() < 16 || &decoded[0..8] != CODEPHIL_MAGIC {
        return Err(PatchError::Crypto(
            "decoded metadata missing CODEPHIL header".into(),
        ));
    }
    let inner_magic = u32::from_le_bytes(decoded[8..12].try_into().unwrap());
    if inner_magic != IL2CPP_METADATA_SANITY {
        return Err(PatchError::Crypto(format!(
            "decoded metadata sanity mismatch: 0x{inner_magic:08x}"
        )));
    }
    let inner_ver = u32::from_le_bytes(decoded[12..16].try_into().unwrap());
    if inner_ver != IL2CPP_METADATA_VERSION {
        return Err(PatchError::Crypto(format!(
            "decoded metadata version mismatch: {inner_ver} (expected {IL2CPP_METADATA_VERSION})"
        )));
    }
    Ok(decoded[8..].to_vec())
}

const REG_COUNT: usize = 16;

fn reg_index(r: Register) -> Result<(usize, u8)> {
    let (idx, w) = match r {
        Register::RAX => (0, 8),
        Register::EAX => (0, 4),
        Register::AX => (0, 2),
        Register::AL => (0, 1),
        Register::RCX => (1, 8),
        Register::ECX => (1, 4),
        Register::CX => (1, 2),
        Register::CL => (1, 1),
        Register::RDX => (2, 8),
        Register::EDX => (2, 4),
        Register::DX => (2, 2),
        Register::DL => (2, 1),
        Register::RBX => (3, 8),
        Register::EBX => (3, 4),
        Register::BX => (3, 2),
        Register::BL => (3, 1),
        Register::RSP => (4, 8),
        Register::ESP => (4, 4),
        Register::SP => (4, 2),
        Register::SPL => (4, 1),
        Register::RBP => (5, 8),
        Register::EBP => (5, 4),
        Register::BP => (5, 2),
        Register::BPL => (5, 1),
        Register::RSI => (6, 8),
        Register::ESI => (6, 4),
        Register::SI => (6, 2),
        Register::SIL => (6, 1),
        Register::RDI => (7, 8),
        Register::EDI => (7, 4),
        Register::DI => (7, 2),
        Register::DIL => (7, 1),
        Register::R8 => (8, 8),
        Register::R8D => (8, 4),
        Register::R8W => (8, 2),
        Register::R8L => (8, 1),
        Register::R9 => (9, 8),
        Register::R9D => (9, 4),
        Register::R9W => (9, 2),
        Register::R9L => (9, 1),
        Register::R10 => (10, 8),
        Register::R10D => (10, 4),
        Register::R10W => (10, 2),
        Register::R10L => (10, 1),
        Register::R11 => (11, 8),
        Register::R11D => (11, 4),
        Register::R11W => (11, 2),
        Register::R11L => (11, 1),
        Register::R12 => (12, 8),
        Register::R12D => (12, 4),
        Register::R12W => (12, 2),
        Register::R12L => (12, 1),
        Register::R13 => (13, 8),
        Register::R13D => (13, 4),
        Register::R13W => (13, 2),
        Register::R13L => (13, 1),
        Register::R14 => (14, 8),
        Register::R14D => (14, 4),
        Register::R14W => (14, 2),
        Register::R14L => (14, 1),
        Register::R15 => (15, 8),
        Register::R15D => (15, 4),
        Register::R15W => (15, 2),
        Register::R15L => (15, 1),
        _ => {
            return Err(PatchError::Crypto(format!(
                "unsupported x86 register: {r:?}"
            )))
        }
    };
    Ok((idx, w))
}

fn read_reg(regs: &[u64; REG_COUNT], r: Register) -> Result<u64> {
    let (idx, w) = reg_index(r)?;
    let mask = match w {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        8 => u64::MAX,
        _ => unreachable!(),
    };
    Ok(regs[idx] & mask)
}

fn write_reg(regs: &mut [u64; REG_COUNT], r: Register, val: u64) -> Result<()> {
    let (idx, w) = reg_index(r)?;
    match w {
        1 => regs[idx] = (regs[idx] & !0xff) | (val & 0xff),
        2 => regs[idx] = (regs[idx] & !0xffff) | (val & 0xffff),
        4 => regs[idx] = val & 0xffff_ffff,
        8 => regs[idx] = val,
        _ => unreachable!(),
    }
    Ok(())
}

fn eval_mem_addr(regs: &[u64; REG_COUNT], insn: &Instruction) -> Result<u64> {
    let mut addr = insn.memory_displacement64();
    if insn.memory_base() != Register::None {
        addr = addr.wrapping_add(read_reg(regs, insn.memory_base())?);
    }
    if insn.memory_index() != Register::None {
        let idx = read_reg(regs, insn.memory_index())?;
        addr = addr.wrapping_add(idx.wrapping_mul(insn.memory_index_scale() as u64));
    }
    Ok(addr)
}

fn read_operand(
    regs: &[u64; REG_COUNT],
    table256: &[u8],
    block: &[u8],
    insn: &Instruction,
    op_idx: u32,
) -> Result<(u64, u8)> {
    match insn.op_kind(op_idx) {
        OpKind::Register => {
            let r = insn.op_register(op_idx);
            let (_, w) = reg_index(r)?;
            Ok((read_reg(regs, r)?, w))
        }
        OpKind::Immediate8 => Ok((insn.immediate8() as u64, 1)),
        OpKind::Immediate16 => Ok((insn.immediate16() as u64, 2)),
        OpKind::Immediate32 => Ok((insn.immediate32() as u64, 4)),
        OpKind::Immediate64 => Ok((insn.immediate64(), 8)),
        OpKind::Immediate8to16 => Ok((insn.immediate8to16() as u16 as u64, 2)),
        OpKind::Immediate8to32 => Ok((insn.immediate8to32() as u32 as u64, 4)),
        OpKind::Immediate8to64 => Ok((insn.immediate8to64() as u64, 8)),
        OpKind::Immediate32to64 => Ok((insn.immediate32to64() as u64, 8)),
        OpKind::Memory => {
            let addr = eval_mem_addr(regs, insn)?;
            if (0x10000..0x10100).contains(&addr) {
                Ok((table256[(addr - 0x10000) as usize] as u64, 1))
            } else if addr >= 0x20000 && (addr - 0x20000) < block.len() as u64 {
                Ok((block[(addr - 0x20000) as usize] as u64, 1))
            } else {
                Err(PatchError::Crypto(format!(
                    "decoder read outside allowed address range: 0x{addr:x}"
                )))
            }
        }
        other => Err(PatchError::Crypto(format!(
            "unsupported operand kind: {other:?}"
        ))),
    }
}

fn write_operand(
    regs: &mut [u64; REG_COUNT],
    block: &mut [u8],
    insn: &Instruction,
    op_idx: u32,
    val: u64,
) -> Result<()> {
    match insn.op_kind(op_idx) {
        OpKind::Register => write_reg(regs, insn.op_register(op_idx), val),
        OpKind::Memory => {
            let addr = eval_mem_addr(regs, insn)?;
            if addr >= 0x20000 && (addr - 0x20000) < block.len() as u64 {
                block[(addr - 0x20000) as usize] = (val & 0xff) as u8;
                Ok(())
            } else {
                Err(PatchError::Crypto(format!(
                    "decoder write outside allowed address range: 0x{addr:x}"
                )))
            }
        }
        other => Err(PatchError::Crypto(format!(
            "unsupported write operand: {other:?}"
        ))),
    }
}

/// Follow one dispatch handler from `start` to `end_rva`, dropping its direct `jmp`s.
fn handler_path(
    insns: &HashMap<u64, Instruction>,
    start: u64,
    end_rva: u64,
) -> Result<Vec<Instruction>> {
    let mut path = Vec::new();
    let mut rip = start;
    let mut steps = 0usize;
    while rip != end_rva {
        steps += 1;
        if steps > DECODER_MAX_STEPS_PER_ROUND {
            return Err(PatchError::Crypto(
                "metadata decoder exceeded 50-instruction round limit".into(),
            ));
        }
        let insn = insns.get(&rip).ok_or_else(|| {
            PatchError::Crypto(format!("metadata decoder jumped to unmapped RVA 0x{rip:x}"))
        })?;
        if insn.mnemonic() == Mnemonic::Jmp {
            if insn.op_kind(0) != OpKind::NearBranch64 && insn.op_kind(0) != OpKind::NearBranch32 {
                return Err(PatchError::Crypto(
                    "indirect branch in metadata decoder".into(),
                ));
            }
            rip = insn.near_branch_target();
        } else {
            path.push(*insn);
            rip = insn.next_ip();
        }
    }
    Ok(path)
}

fn emulate_metadata_block(
    rounds: &[Vec<Instruction>],
    table256: &[u8],
    block: &mut [u8],
) -> Result<()> {
    let mut regs = [0u64; REG_COUNT];
    regs[3] = 0x10000; // RBX -> table256
    regs[10] = 0x20000; // R10 -> payload block
    regs[11] = block.len() as u64; // R11 -> block len (<= 64; supports partial tail blocks)

    // Always execute all 64 schedule rounds even for partial tail blocks (`block.len() < 64`);
    // handlers use `R11` (`block.len()`) directly.
    for insn in rounds.iter().flatten() {
        match insn.mnemonic() {
            Mnemonic::Mov | Mnemonic::Movzx => {
                let (v, _) = read_operand(&regs, table256, block, insn, 1)?;
                write_operand(&mut regs, block, insn, 0, v)?;
            }
            Mnemonic::Lea => {
                let addr = eval_mem_addr(&regs, insn)?;
                write_operand(&mut regs, block, insn, 0, addr)?;
            }
            Mnemonic::Xor => {
                if insn.op_kind(0) == OpKind::Register
                    && insn.op_kind(1) == OpKind::Register
                    && insn.op_register(0) == insn.op_register(1)
                {
                    write_operand(&mut regs, block, insn, 0, 0)?;
                } else {
                    let (a, _) = read_operand(&regs, table256, block, insn, 0)?;
                    let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                    write_operand(&mut regs, block, insn, 0, a ^ b)?;
                }
            }
            Mnemonic::Add => {
                let (a, _) = read_operand(&regs, table256, block, insn, 0)?;
                let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                write_operand(&mut regs, block, insn, 0, a.wrapping_add(b))?;
            }
            Mnemonic::Sub => {
                let (a, _) = read_operand(&regs, table256, block, insn, 0)?;
                let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                write_operand(&mut regs, block, insn, 0, a.wrapping_sub(b))?;
            }
            Mnemonic::And => {
                let (a, _) = read_operand(&regs, table256, block, insn, 0)?;
                let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                write_operand(&mut regs, block, insn, 0, a & b)?;
            }
            Mnemonic::Or => {
                let (a, _) = read_operand(&regs, table256, block, insn, 0)?;
                let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                write_operand(&mut regs, block, insn, 0, a | b)?;
            }
            Mnemonic::Shl => {
                let (a, w) = read_operand(&regs, table256, block, insn, 0)?;
                let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                let bits = (w as u32) * 8;
                let shift = (b as u32) & if bits == 64 { 63 } else { 31 };
                let res = if shift >= bits {
                    0
                } else {
                    a.wrapping_shl(shift)
                };
                write_operand(&mut regs, block, insn, 0, res)?;
            }
            Mnemonic::Shr => {
                let (a, w) = read_operand(&regs, table256, block, insn, 0)?;
                let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                let bits = (w as u32) * 8;
                let shift = (b as u32) & if bits == 64 { 63 } else { 31 };
                let res = if shift >= bits {
                    0
                } else {
                    a.wrapping_shr(shift)
                };
                write_operand(&mut regs, block, insn, 0, res)?;
            }
            Mnemonic::Rol => {
                let (a, w) = read_operand(&regs, table256, block, insn, 0)?;
                let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                let res = match w {
                    1 => (a as u8).rotate_left(b as u32) as u64,
                    2 => (a as u16).rotate_left(b as u32) as u64,
                    4 => (a as u32).rotate_left(b as u32) as u64,
                    8 => a.rotate_left(b as u32),
                    _ => unreachable!(),
                };
                write_operand(&mut regs, block, insn, 0, res)?;
            }
            Mnemonic::Ror => {
                let (a, w) = read_operand(&regs, table256, block, insn, 0)?;
                let (b, _) = read_operand(&regs, table256, block, insn, 1)?;
                let res = match w {
                    1 => (a as u8).rotate_right(b as u32) as u64,
                    2 => (a as u16).rotate_right(b as u32) as u64,
                    4 => (a as u32).rotate_right(b as u32) as u64,
                    8 => a.rotate_right(b as u32),
                    _ => unreachable!(),
                };
                write_operand(&mut regs, block, insn, 0, res)?;
            }
            Mnemonic::Inc => {
                let (a, _) = read_operand(&regs, table256, block, insn, 0)?;
                write_operand(&mut regs, block, insn, 0, a.wrapping_add(1))?;
            }
            Mnemonic::Dec => {
                let (a, _) = read_operand(&regs, table256, block, insn, 0)?;
                write_operand(&mut regs, block, insn, 0, a.wrapping_sub(1))?;
            }
            Mnemonic::Div => {
                let (divisor, w) = read_operand(&regs, table256, block, insn, 0)?;
                if divisor == 0 {
                    return Err(PatchError::Crypto(
                        "division by zero in metadata decoder".into(),
                    ));
                }
                match w {
                    1 => {
                        let dividend = regs[0] & 0xffff;
                        let q = (dividend / divisor) & 0xff;
                        let r = (dividend % divisor) & 0xff;
                        regs[0] = (regs[0] & !0xffff) | (r << 8) | q;
                    }
                    2 => {
                        let dividend = ((regs[2] & 0xffff) << 16) | (regs[0] & 0xffff);
                        regs[0] = (regs[0] & !0xffff) | ((dividend / divisor) & 0xffff);
                        regs[2] = (regs[2] & !0xffff) | ((dividend % divisor) & 0xffff);
                    }
                    4 => {
                        let dividend = ((regs[2] & 0xffff_ffff) << 32) | (regs[0] & 0xffff_ffff);
                        regs[0] = (dividend / divisor) & 0xffff_ffff;
                        regs[2] = (dividend % divisor) & 0xffff_ffff;
                    }
                    8 => {
                        let dividend = ((regs[2] as u128) << 64) | (regs[0] as u128);
                        regs[0] = (dividend / (divisor as u128)) as u64;
                        regs[2] = (dividend % (divisor as u128)) as u64;
                    }
                    _ => unreachable!(),
                }
            }
            Mnemonic::Nop => {}
            other => {
                return Err(PatchError::Crypto(format!(
                    "unsupported x86 mnemonic in metadata decoder: {other:?}"
                )));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. IL2CPP global-metadata.dat key extraction
// ---------------------------------------------------------------------------

fn read_u32_at(buf: &[u8], off: usize) -> Result<u32> {
    if off + 4 > buf.len() {
        return Err(PatchError::Format(format!("truncated u32 at 0x{off:x}")));
    }
    Ok(u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()))
}

/// Read an IL2CPP metadata table using its 32-bit header word index (`word_index * 4`).
fn il2cpp_table(meta: &[u8], word_index: usize, entry_size: usize) -> Result<&[u8]> {
    let hdr_off = word_index * 4;
    let off = read_u32_at(meta, hdr_off)? as usize;
    let size = read_u32_at(meta, hdr_off + 4)? as usize;
    if entry_size > 1 && !size.is_multiple_of(entry_size) {
        return Err(PatchError::Format(format!(
            "IL2CPP metadata table at word 0x{word_index:x} size {size} not divisible by {entry_size}"
        )));
    }
    if off.checked_add(size).is_none_or(|end| end > meta.len()) {
        return Err(PatchError::Format(format!(
            "IL2CPP metadata table at word 0x{word_index:x} out of bounds"
        )));
    }
    Ok(&meta[off..off + size])
}

/// Extract default value bytes for an IL2CPP `field_ref` token using the exact header word offsets:
/// - `fieldRefs`: word `0x2e` -> byte offset `0xb8` (8 B/entry)
/// - `typeDefinitions`: word `0x28` -> byte offset `0xa0` (`0x58` B/entry)
/// - `fieldDefaultValues`: word `0x10` -> byte offset `0x40` (12 B/entry)
/// - `fieldAndParameterDefaultValueData`: word `0x12` -> byte offset `0x48`
pub fn extract_field_default_bytes(meta: &[u8], field_ref_token: u32, len: usize) -> Result<&[u8]> {
    if meta.len() < 0x100
        || read_u32_at(meta, 0)? != IL2CPP_METADATA_SANITY
        || read_u32_at(meta, 4)? != IL2CPP_METADATA_VERSION
    {
        return Err(PatchError::Format(
            "invalid IL2CPP v31 global-metadata.dat header".into(),
        ));
    }
    let ref_idx = ((field_ref_token & 0x1fff_fffe) >> 1) as usize;
    let field_refs = il2cpp_table(meta, 0x2e, 8)?;
    let fr_off = ref_idx * 8;
    if fr_off + 8 > field_refs.len() {
        return Err(PatchError::Format("field_ref index out of bounds".into()));
    }
    let type_index = read_u32_at(field_refs, fr_off)?;
    let field_offset = read_u32_at(field_refs, fr_off + 4)?;

    let type_defs = il2cpp_table(meta, 0x28, 0x58)?;
    let mut field_start = None;
    for chunk in type_defs.as_chunks::<0x58>().0 {
        let byval_type_index = read_u32_at(chunk, 8)?;
        if byval_type_index == type_index {
            field_start = Some(read_u32_at(chunk, 0x20)?);
            break;
        }
    }
    let global_field_index = field_start
        .ok_or_else(|| {
            PatchError::Format(format!(
                "type index {type_index} not found in typeDefinitions"
            ))
        })?
        .checked_add(field_offset)
        .ok_or_else(|| PatchError::Format("global field index overflow".into()))?;

    let defaults = il2cpp_table(meta, 0x10, 12)?;
    let mut data_index = None;
    for chunk in defaults.as_chunks::<12>().0 {
        if read_u32_at(chunk, 0)? == global_field_index {
            data_index = Some(read_u32_at(chunk, 8)? as usize);
            break;
        }
    }
    let data_idx = data_index.ok_or_else(|| {
        PatchError::Format(format!(
            "default value for field {global_field_index} not found"
        ))
    })?;

    let default_data = il2cpp_table(meta, 0x12, 1)?;
    if data_idx + len > default_data.len() {
        return Err(PatchError::Format(
            "field default value slice out of bounds".into(),
        ));
    }
    Ok(&default_data[data_idx..data_idx + len])
}

/// Extract a string literal by index from IL2CPP v31 `global-metadata.dat`:
/// `stringLiteral` (word `0x02` -> `+0x08`, 8B `(length, dataIndex)`) +
/// `stringLiteralData` (word `0x04` -> `+0x10`).
pub fn extract_string_literal(meta: &[u8], literal_index: u32) -> Result<&[u8]> {
    let lit_table = il2cpp_table(meta, 2, 8)?;
    let lit_data = il2cpp_table(meta, 4, 1)?;
    let entry_off = (literal_index as usize) * 8;
    if entry_off + 8 > lit_table.len() {
        return Err(PatchError::Format(format!(
            "string literal index {literal_index} out of bounds"
        )));
    }
    let length = read_u32_at(lit_table, entry_off)? as usize;
    let data_idx = read_u32_at(lit_table, entry_off + 4)? as usize;
    if data_idx
        .checked_add(length)
        .is_none_or(|end| end > lit_data.len())
    {
        return Err(PatchError::Format(format!(
            "string literal {literal_index} slice ({data_idx}+{length}) out of bounds"
        )));
    }
    Ok(&lit_data[data_idx..data_idx + length])
}

/// Extract all 4 runtime keys from decoded IL2CPP metadata using a `BinaryProfile`.
pub fn extract_game_keys(decoded_meta: &[u8], profile: &BinaryProfile) -> Result<GameKeys> {
    let key_slice =
        extract_field_default_bytes(decoded_meta, profile.codec_field_references[0], 32)?;
    let iv_slice =
        extract_field_default_bytes(decoded_meta, profile.codec_field_references[1], 16)?;
    let prefs_slice = extract_field_default_bytes(decoded_meta, profile.prefs_key_reference, 16)?;
    let bundle_slice = extract_string_literal(decoded_meta, profile.bundle_key_literal)?;
    if bundle_slice.len() != 16 {
        return Err(PatchError::Crypto(format!(
            "expected 16-byte UnityCN bundle key, got {}",
            bundle_slice.len()
        )));
    }
    Ok(GameKeys {
        mmap_aes_key: key_slice.try_into().unwrap(),
        mmap_aes_iv: iv_slice.try_into().unwrap(),
        bundle_aes128_key: bundle_slice.try_into().unwrap(),
        prefs_xor_key: prefs_slice.try_into().unwrap(),
    })
}

// ---------------------------------------------------------------------------
// 4. MMap Archive Encryption (`vstring.bytes` & `table_data.bytes`)
// ---------------------------------------------------------------------------

/// Decrypt or encrypt the body `[0x1018..]` of an MMap file in-place using the 4,096-byte `key_table`.
pub fn mmap_xor_body_in_place(buf: &mut [u8], key_table: &[u8; 4096]) {
    for (pos, byte) in buf.iter_mut().enumerate().skip(MMAP_HEADER_SIZE) {
        let page = (pos >> 12) & 0xff;
        let key_idx = (key_table[page] as usize + pos) & 0xfff;
        *byte ^= key_table[key_idx];
    }
}

/// Decrypt an MMap archive (`vstring.bytes` or `table_data.bytes`), returning `(plaintext_full_buffer, key_table)`.
pub fn mmap_decrypt(
    encrypted: &[u8],
    aes_key: &[u8; 32],
    aes_iv: &[u8; 16],
) -> Result<(Vec<u8>, [u8; 4096])> {
    if encrypted.len() < MMAP_HEADER_SIZE {
        return Err(PatchError::Format(
            "MMap archive shorter than 0x1018 header".into(),
        ));
    }
    let ver = u32::from_le_bytes(encrypted[0..4].try_into().unwrap());
    let ct_len = u32::from_le_bytes(encrypted[4..8].try_into().unwrap());
    if ver != 1 || ct_len != 0x1010 {
        return Err(PatchError::Crypto(format!(
            "unsupported MMap header: version={ver}, key_table_ct_len=0x{ct_len:x}"
        )));
    }

    let mut ct = encrypted[8..MMAP_HEADER_SIZE].to_vec();
    let pt = Aes256CbcDec::new(aes_key.into(), aes_iv.into())
        .decrypt_padded_mut::<Pkcs7>(&mut ct)
        .map_err(|_| PatchError::Crypto("MMap AES-256-CBC key table decryption failed".into()))?;
    if pt.len() != 4096 {
        return Err(PatchError::Crypto(format!(
            "expected 4096-byte MMap key table, got {}",
            pt.len()
        )));
    }
    let mut key_table = [0u8; 4096];
    key_table.copy_from_slice(pt);

    let mut out = encrypted.to_vec();
    mmap_xor_body_in_place(&mut out, &key_table);
    Ok((out, key_table))
}

/// Build an encrypted MMap header from a 4,096-byte `key_table` and encrypt `[0x1018..]` in place.
pub fn mmap_encrypt_with_key_table(
    plaintext_with_header: &[u8],
    key_table: &[u8; 4096],
    aes_key: &[u8; 32],
    aes_iv: &[u8; 16],
) -> Result<Vec<u8>> {
    if plaintext_with_header.len() < MMAP_HEADER_SIZE {
        return Err(PatchError::Format(
            "MMap plaintext shorter than 0x1018 header".into(),
        ));
    }
    let mut ct_buf = [0u8; 0x1010];
    ct_buf[..4096].copy_from_slice(key_table);
    let ct = Aes256CbcEnc::new(aes_key.into(), aes_iv.into())
        .encrypt_padded_mut::<Pkcs7>(&mut ct_buf, 4096)
        .map_err(|_| PatchError::Crypto("MMap AES-256-CBC key table encryption failed".into()))?;
    if ct.len() != 0x1010 {
        return Err(PatchError::Crypto(
            "unexpected MMap ciphertext length".into(),
        ));
    }

    let mut out = plaintext_with_header.to_vec();
    out[0..4].copy_from_slice(&1u32.to_le_bytes());
    out[4..8].copy_from_slice(&0x1010u32.to_le_bytes());
    out[8..MMAP_HEADER_SIZE].copy_from_slice(ct);
    mmap_xor_body_in_place(&mut out, key_table);
    Ok(out)
}

// ---------------------------------------------------------------------------
// 5. UnityCN 70-byte Header & LZ4 Control-Byte Nibble Cipher
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UnityCnCipher {
    pub raw_header: [u8; 70],
    dec_sbox: [u8; 16],
    enc_sbox: [u8; 16],
    k: [[u8; 4]; 4],
}

fn aes128_ecb_xor(aes_key: &[u8; 16], data: &[u8], mask: &[u8]) -> [u8; 16] {
    let cipher = Aes128::new(aes_key.into());
    let mut block = aes::Block::clone_from_slice(mask);
    cipher.encrypt_block(&mut block);
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = block[i] ^ data[i];
    }
    out
}

impl UnityCnCipher {
    /// Parse and validate a 70-byte (`0x46`) UnityCN bundle header.
    pub fn from_header(aes128_key: &[u8; 16], hdr: &[u8]) -> Result<Self> {
        if hdr.len() != 70 {
            return Err(PatchError::Format(format!(
                "UnityCN header must be 70 bytes, got {}",
                hdr.len()
            )));
        }
        let sig = aes128_ecb_xor(aes128_key, &hdr[0x25..0x35], &hdr[0x35..0x45]);
        if &sig != UNITYCN_SIGNATURE {
            return Err(PatchError::Crypto(
                "UnityCN signature verification failed".into(),
            ));
        }
        let key_material = aes128_ecb_xor(aes128_key, &hdr[0x04..0x14], &hdr[0x14..0x24]);
        let mut nibbles = [0u8; 32];
        for i in 0..16 {
            nibbles[i * 2] = key_material[i] >> 4;
            nibbles[i * 2 + 1] = key_material[i] & 0x0f;
        }

        let mut dec_sbox = [0u8; 16];
        let mut enc_sbox = [0u8; 16];
        let mut seen = [false; 16];
        for i in 0..16 {
            let v = nibbles[i];
            if seen[v as usize] {
                return Err(PatchError::Crypto(
                    "UnityCN S-box is not a permutation".into(),
                ));
            }
            seen[v as usize] = true;
            dec_sbox[i] = v;
            enc_sbox[v as usize] = i as u8;
        }

        // 4x4 transpose of nibbles[16..32]: k[col][row] = nibbles[16 + row*4 + col]
        let mut k = [[0u8; 4]; 4];
        for row in 0..4 {
            for col in 0..4 {
                k[col][row] = nibbles[16 + row * 4 + col];
            }
        }

        let mut raw_header = [0u8; 70];
        raw_header.copy_from_slice(hdr);
        Ok(Self {
            raw_header,
            dec_sbox,
            enc_sbox,
            k,
        })
    }

    /// Construct a valid 70-byte UnityCN header from an explicit S-box permutation, 4x4 key matrix, and masks.
    pub fn build_header(
        aes128_key: &[u8; 16],
        dec_sbox: [u8; 16],
        k: [[u8; 4]; 4],
        mask_key: [u8; 16],
        mask_sig: [u8; 16],
    ) -> Result<Self> {
        let mut nibbles = [0u8; 32];
        nibbles[..16].copy_from_slice(&dec_sbox);
        for row in 0..4 {
            for col in 0..4 {
                nibbles[16 + row * 4 + col] = k[col][row];
            }
        }
        let mut key_material = [0u8; 16];
        for i in 0..16 {
            key_material[i] = (nibbles[i * 2] << 4) | (nibbles[i * 2 + 1] & 0x0f);
        }
        let enc_key_data = aes128_ecb_xor(aes128_key, &key_material, &mask_key);
        let enc_sig_data = aes128_ecb_xor(aes128_key, UNITYCN_SIGNATURE, &mask_sig);

        let mut hdr = [0u8; 70];
        hdr[0x04..0x14].copy_from_slice(&enc_key_data);
        hdr[0x14..0x24].copy_from_slice(&mask_key);
        hdr[0x25..0x35].copy_from_slice(&enc_sig_data);
        hdr[0x35..0x45].copy_from_slice(&mask_sig);
        Self::from_header(aes128_key, &hdr)
    }

    #[inline]
    fn shift(&self, counter: usize) -> u8 {
        self.k[0][counter & 3]
            .wrapping_add(self.k[1][(counter >> 2) & 3])
            .wrapping_add(self.k[2][(counter >> 4) & 3])
            .wrapping_add(self.k[3][(counter >> 6) & 3])
    }

    #[inline]
    fn dec_byte(&self, b: u8, counter: usize) -> u8 {
        let s = self.shift(counter);
        let hi = self.dec_sbox[(b >> 4) as usize].wrapping_sub(s) & 0x0f;
        let lo = self.dec_sbox[(b & 0x0f) as usize].wrapping_sub(s) & 0x0f;
        (hi << 4) | lo
    }

    #[inline]
    fn enc_byte(&self, b: u8, counter: usize) -> u8 {
        let s = self.shift(counter);
        let hi = self.enc_sbox[((b >> 4).wrapping_add(s) & 0x0f) as usize];
        let lo = self.enc_sbox[((b & 0x0f).wrapping_add(s) & 0x0f) as usize];
        (hi << 4) | lo
    }

    /// Decrypt a UnityCN-encrypted LZ4 block in-place.
    pub fn decrypt_lz4_block(&self, buf: &mut [u8], block_index: usize) -> Result<()> {
        self.transform_lz4_block(buf, block_index, false)
    }

    /// Encrypt a standard LZ4 block in-place for UnityCN.
    pub fn encrypt_lz4_block(&self, buf: &mut [u8], block_index: usize) -> Result<()> {
        self.transform_lz4_block(buf, block_index, true)
    }

    /// UnityCN LZ4 block transform counter discipline:
    /// `token_idx` advances by 1 per LZ4 sequence token, while `sub_idx` starts at the updated
    /// `token_idx` and advances locally across that sequence's literal-length extension bytes,
    /// 2-byte match offset, and match-length extension bytes without feeding back into `token_idx`.
    fn transform_lz4_block(&self, buf: &mut [u8], block_index: usize, encrypt: bool) -> Result<()> {
        let len = buf.len();
        let mut pos = 0usize;
        let mut token_idx = block_index;

        while pos < len {
            let plain_token = if encrypt {
                let pt = buf[pos];
                buf[pos] = self.enc_byte(pt, token_idx);
                pt
            } else {
                let pt = self.dec_byte(buf[pos], token_idx);
                buf[pos] = pt;
                pt
            };
            pos += 1;
            token_idx = token_idx.wrapping_add(1);
            let mut sub_idx = token_idx;

            let mut lit_len = (plain_token >> 4) as usize;
            if lit_len == 15 {
                loop {
                    if pos >= len {
                        return Err(PatchError::Format("truncated LZ4 literal length".into()));
                    }
                    let ext = if encrypt {
                        let pt = buf[pos];
                        buf[pos] = self.enc_byte(pt, sub_idx);
                        pt
                    } else {
                        let pt = self.dec_byte(buf[pos], sub_idx);
                        buf[pos] = pt;
                        pt
                    };
                    pos += 1;
                    sub_idx = sub_idx.wrapping_add(1);
                    lit_len += ext as usize;
                    if ext != 255 {
                        break;
                    }
                }
            }

            if pos + lit_len > len {
                return Err(PatchError::Format("truncated LZ4 literal payload".into()));
            }
            // Raw literal bytes are untouched.
            pos += lit_len;
            if pos >= len {
                break;
            }

            // 2-byte match offset uses `sub_idx` and `sub_idx + 1`.
            if pos + 2 > len {
                return Err(PatchError::Format("truncated LZ4 match offset".into()));
            }
            buf[pos] = if encrypt {
                self.enc_byte(buf[pos], sub_idx)
            } else {
                self.dec_byte(buf[pos], sub_idx)
            };
            buf[pos + 1] = if encrypt {
                self.enc_byte(buf[pos + 1], sub_idx.wrapping_add(1))
            } else {
                self.dec_byte(buf[pos + 1], sub_idx.wrapping_add(1))
            };
            pos += 2;

            // Optional match-length extension bytes start at `sub_idx + 2`.
            if (plain_token & 0x0f) == 0x0f {
                sub_idx = sub_idx.wrapping_add(2);
                loop {
                    if pos >= len {
                        return Err(PatchError::Format("truncated LZ4 match length".into()));
                    }
                    let ext = if encrypt {
                        let pt = buf[pos];
                        buf[pos] = self.enc_byte(pt, sub_idx);
                        pt
                    } else {
                        let pt = self.dec_byte(buf[pos], sub_idx);
                        buf[pos] = pt;
                        pt
                    };
                    pos += 1;
                    sub_idx = sub_idx.wrapping_add(1);
                    if ext != 255 {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 6. PlayerPrefs Base64 + XOR Cipher (used for `lastUid` & Disable TAA)
// ---------------------------------------------------------------------------

pub fn playerprefs_encode(plaintext: &str, xor_key: &[u8; 16]) -> String {
    let xored: Vec<u8> = plaintext
        .as_bytes()
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ xor_key[i % xor_key.len()])
        .collect();
    BASE64.encode(xored)
}

pub fn playerprefs_decode(encoded_b64: &str, xor_key: &[u8; 16]) -> Result<String> {
    let trimmed = encoded_b64.trim_end_matches('\0');
    let raw = BASE64
        .decode(trimmed)
        .map_err(|e| PatchError::Crypto(format!("invalid PlayerPrefs base64: {e}")))?;
    let plain: Vec<u8> = raw
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ xor_key[i % xor_key.len()])
        .collect();
    String::from_utf8(plain)
        .map_err(|e| PatchError::Crypto(format!("invalid PlayerPrefs UTF-8: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mmap_encrypt_decrypt_roundtrip() {
        let key = [0x42u8; 32];
        let iv = [0x13u8; 16];
        let mut kt = [0u8; 4096];
        for (i, b) in kt.iter_mut().enumerate() {
            *b = ((i * 37 + 11) & 0xff) as u8;
        }
        let mut plain = vec![0u8; MMAP_HEADER_SIZE + 12345];
        for (i, b) in plain[MMAP_HEADER_SIZE..].iter_mut().enumerate() {
            *b = (i & 0xff) as u8;
        }
        let enc = mmap_encrypt_with_key_table(&plain, &kt, &key, &iv).unwrap();
        assert_ne!(&enc[MMAP_HEADER_SIZE..], &plain[MMAP_HEADER_SIZE..]);
        let (dec, kt_out) = mmap_decrypt(&enc, &key, &iv).unwrap();
        assert_eq!(kt_out, kt);
        assert_eq!(&dec[MMAP_HEADER_SIZE..], &plain[MMAP_HEADER_SIZE..]);
    }

    #[test]
    fn test_unitycn_multi_token_independent_vector() {
        // Identity S-box (dec_sbox[i] = i, enc_sbox[i] = i) and k0 = [0,1,2,3], k1=k2=k3=0
        // so shift(c) = c & 3. That lets us hand-compute every ciphertext byte independently!
        let aes_key = *b"0123456789abcdef";
        let sbox = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let k = [[0, 1, 2, 3], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]];
        let cipher =
            UnityCnCipher::build_header(&aes_key, sbox, k, [0xaa; 16], [0x55; 16]).unwrap();

        // Plaintext 2-sequence LZ4 block (block_index = 0):
        // Seq 1: token=0x20 (lit=2, match=0), lits=[0xAA, 0xBB], offset=[0x02, 0x00]
        //   - token_idx=0 -> shift(0)=0 -> enc(0x20)=0x20
        //   - token_idx becomes 1, sub_idx=1
        //   - raw literals [0xAA, 0xBB] untouched
        //   - offset[0]=0x02 at sub_idx=1 -> shift(1)=1 -> nibbles (0+1, 2+1) = 0x13
        //   - offset[1]=0x00 at sub_idx=2 -> shift(2)=2 -> nibbles (0+2, 0+2) = 0x22
        // Seq 2 (final literals): token=0x10 (lit=1), lit=[0xCC]
        //   - Outer token_idx is 1 (NOT 3!) -> shift(1)=1 -> enc(0x10)=0x21!
        //   - raw literal [0xCC] untouched
        let plain_lz4 = vec![0x20, 0xAA, 0xBB, 0x02, 0x00, 0x10, 0xCC];
        let expected_ct = vec![0x20, 0xAA, 0xBB, 0x13, 0x22, 0x21, 0xCC];

        let mut enc = plain_lz4.clone();
        cipher.encrypt_lz4_block(&mut enc, 0).unwrap();
        assert_eq!(enc, expected_ct);

        let mut dec = expected_ct.clone();
        cipher.decrypt_lz4_block(&mut dec, 0).unwrap();
        assert_eq!(dec, plain_lz4);
    }

    #[test]
    fn test_playerprefs_roundtrip() {
        let key = *b"yostar_prefs_key";
        let enc = playerprefs_encode("100042891", &key);
        let dec = playerprefs_decode(&enc, &key).unwrap();
        assert_eq!(dec, "100042891");
    }
}
