//! ELF DWARF debug model for PolkaVM source-level tracing.
//!
//! Uses `polkavm_linker::LinkedDebugMetadata` (extracted from the relocated
//! RISC-V ELF DWARF sections during linking) to resolve:
//! - PolkaVM PC -> enclosing Rust function (name, decl file/line, return type)
//! - In-scope Rust parameters and local variables
//! - Live variable values by evaluating DWARF location expressions against
//!   `polkavm::RawInstance` registers and guest RAM.

use std::collections::HashMap;
use std::path::PathBuf;

use codetracer_trace_types::{
    FieldTypeRecord, TypeId, TypeKind, TypeRecord, TypeSpecificInfo, ValueRecord,
};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use polkavm::Reg;
use polkavm_linker::{DebugFunction, DebugType, DebugVariable, LinkedDebugMetadata};

use crate::source_map::debug_info_path;

/// Indexed DWARF debug info for an ELF-backed PolkaVM program.
pub struct ElfDebugInfo {
    pub functions: Vec<DebugFunction>,
    /// Map from PolkaVM ProgramCounter -> (ELF section index, offset within section).
    pub pc_to_source: HashMap<u32, (u32, u64)>,
}

impl ElfDebugInfo {
    pub fn from_metadata(meta: LinkedDebugMetadata) -> Option<Self> {
        if meta.functions.is_empty() || meta.pc_to_source.is_empty() {
            return None;
        }
        let pc_to_source = meta
            .pc_to_source
            .into_iter()
            .map(|(pc, sec, off)| (pc, (sec, off)))
            .collect();
        Some(Self {
            functions: meta.functions,
            pc_to_source,
        })
    }

    /// Look up the ELF `(section_index, offset)` for a PolkaVM PC.
    pub fn source_at_pc(&self, pc: u32) -> Option<(u32, u64)> {
        self.pc_to_source.get(&pc).copied()
    }

    /// Look up the `functions` index containing PolkaVM `pc`.
    pub fn function_at_pc(&self, pc: u32) -> Option<usize> {
        let (sec, off) = self.source_at_pc(pc)?;
        self.functions.iter().position(|f| {
            f.ranges
                .iter()
                .any(|&(r_sec, start, end)| r_sec == sec && off >= start && off < end)
        })
    }

    /// Resolve a function's declaration file path (expanding `~/` if present).
    pub fn function_decl_path(&self, func_idx: usize) -> Option<PathBuf> {
        self.functions
            .get(func_idx)?
            .decl_file
            .as_deref()
            .map(debug_info_path)
    }

    /// Check whether `var` is lexically in scope at `(sec, off)` and declared
    /// before (or on, when `inclusive`) `current_line`.
    pub fn is_var_in_scope(
        var: &DebugVariable,
        sec: u32,
        off: u64,
        current_line: u32,
        inclusive: bool,
    ) -> bool {
        if !var.is_parameter && current_line > 0 {
            if inclusive {
                if var.decl_line > current_line {
                    return false;
                }
            } else if var.decl_line >= current_line {
                return false;
            }
        }
        if var.scope_ranges.is_empty() {
            return true;
        }
        var.scope_ranges
            .iter()
            .any(|&(r_sec, start, end)| r_sec == sec && off >= start && off < end)
    }

    /// Evaluate a variable's DWARF location expression and read its raw bytes
    /// from the live PolkaVM instance.
    pub fn read_variable_bytes(
        func: &DebugFunction,
        var: &DebugVariable,
        instance: &mut polkavm::RawInstance,
        cfa: u64,
    ) -> Option<Vec<u8>> {
        let size = type_byte_size(&var.ty) as usize;
        if size == 0 || size > 256 {
            return None;
        }
        let frame_base = eval_frame_base(&func.frame_base_expr, instance, cfa).unwrap_or(cfa);
        let loc = eval_location(&var.location_expr, instance, frame_base, cfa)?;
        match loc {
            EvalLoc::Register(reg_num) => {
                let val = read_riscv_reg(instance, reg_num)?;
                let bytes = val.to_le_bytes();
                Some(bytes[..size.min(8)].to_vec())
            }
            EvalLoc::Address(addr) => {
                let addr32 = u32::try_from(addr).ok()?;
                instance.read_memory(addr32, size as u32).ok()
            }
            EvalLoc::Value(val) => {
                let bytes = val.to_le_bytes();
                Some(bytes[..size.min(8)].to_vec())
            }
        }
    }

    /// Decode a scalar return value from `Reg::A0` (and `Reg::A1` for 64-bit)
    /// using `func.return_type`.
    pub fn decode_return_value(
        &self,
        func_idx: usize,
        instance: &polkavm::RawInstance,
        writer: &mut dyn TraceWriter,
        type_cache: &mut HashMap<String, TypeId>,
    ) -> Option<ValueRecord> {
        let ret_ty = self.functions.get(func_idx)?.return_type.as_ref()?;
        let size = type_byte_size(ret_ty) as usize;
        if size == 0 || size > 8 {
            return None;
        }
        let a0 = instance.reg(Reg::A0);
        let a1 = instance.reg(Reg::A1);
        let mut bytes = [0u8; 8];
        bytes[0..4].copy_from_slice(&(a0 as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&(a1 as u32).to_le_bytes());
        decode_value(ret_ty, &bytes[..size], writer, type_cache)
    }
}

/// RISC-V DWARF register number -> PolkaVM `Reg`.
fn read_riscv_reg(instance: &polkavm::RawInstance, dwarf_reg: u16) -> Option<u64> {
    match dwarf_reg {
        0 => Some(0), // x0 / zero
        1 => Some(instance.reg(Reg::RA)),
        2 => Some(instance.reg(Reg::SP)),
        5 => Some(instance.reg(Reg::T0)),
        6 => Some(instance.reg(Reg::T1)),
        7 => Some(instance.reg(Reg::T2)),
        8 => Some(instance.reg(Reg::S0)),
        9 => Some(instance.reg(Reg::S1)),
        10 => Some(instance.reg(Reg::A0)),
        11 => Some(instance.reg(Reg::A1)),
        12 => Some(instance.reg(Reg::A2)),
        13 => Some(instance.reg(Reg::A3)),
        14 => Some(instance.reg(Reg::A4)),
        15 => Some(instance.reg(Reg::A5)),
        _ => None,
    }
}

enum EvalLoc {
    Register(u16),
    Address(u64),
    Value(u64),
}

fn eval_frame_base(expr: &[u8], instance: &mut polkavm::RawInstance, cfa: u64) -> Option<u64> {
    if expr.is_empty() {
        return Some(cfa);
    }
    match eval_location(expr, instance, cfa, cfa)? {
        EvalLoc::Register(r) => read_riscv_reg(instance, r),
        EvalLoc::Address(a) | EvalLoc::Value(a) => Some(a),
    }
}

fn read_uleb128(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while *pos < bytes.len() {
        let byte = bytes[*pos];
        *pos += 1;
        result |= ((byte & 0x7f) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn read_sleb128(bytes: &[u8], pos: &mut usize) -> Option<i64> {
    let mut result = 0i64;
    let mut shift = 0u32;
    let mut byte = 0u8;
    while *pos < bytes.len() {
        byte = bytes[*pos];
        *pos += 1;
        result |= ((byte & 0x7f) as i64) << shift;
        shift += 7;
        if (byte & 0x80) == 0 {
            break;
        }
        if shift >= 64 {
            return None;
        }
    }
    if shift < 64 && (byte & 0x40) != 0 {
        result |= !0i64 << shift;
    }
    Some(result)
}

fn eval_location(
    expr: &[u8],
    instance: &mut polkavm::RawInstance,
    frame_base: u64,
    cfa: u64,
) -> Option<EvalLoc> {
    if expr.is_empty() {
        return None;
    }
    let mut pos = 0usize;
    let mut stack: Vec<u64> = Vec::new();
    let mut is_stack_value = false;
    let mut direct_reg: Option<u16> = None;

    while pos < expr.len() {
        let op = expr[pos];
        pos += 1;
        match op {
            // DW_OP_reg0 .. DW_OP_reg31
            0x50..=0x6f => {
                direct_reg = Some((op - 0x50) as u16);
            }
            // DW_OP_regx
            0x90 => {
                let r = read_uleb128(expr, &mut pos)? as u16;
                direct_reg = Some(r);
            }
            // DW_OP_breg0 .. DW_OP_breg31
            0x70..=0x8f => {
                let r = (op - 0x70) as u16;
                let off = read_sleb128(expr, &mut pos)?;
                let base = read_riscv_reg(instance, r)?;
                stack.push(base.wrapping_add_signed(off));
            }
            // DW_OP_fbreg
            0x91 => {
                let off = read_sleb128(expr, &mut pos)?;
                stack.push(frame_base.wrapping_add_signed(off));
            }
            // DW_OP_call_frame_cfa
            0x9c => {
                stack.push(cfa);
            }
            // DW_OP_lit0 .. DW_OP_lit31
            0x30..=0x4f => {
                stack.push((op - 0x30) as u64);
            }
            // DW_OP_const1u
            0x08 => {
                let v = *expr.get(pos)? as u64;
                pos += 1;
                stack.push(v);
            }
            // DW_OP_const2u
            0x0a => {
                let v = u16::from_le_bytes(expr.get(pos..pos + 2)?.try_into().ok()?) as u64;
                pos += 2;
                stack.push(v);
            }
            // DW_OP_const4u
            0x0c => {
                let v = u32::from_le_bytes(expr.get(pos..pos + 4)?.try_into().ok()?) as u64;
                pos += 4;
                stack.push(v);
            }
            // DW_OP_constu
            0x10 => {
                stack.push(read_uleb128(expr, &mut pos)?);
            }
            // DW_OP_consts
            0x11 => {
                stack.push(read_sleb128(expr, &mut pos)? as u64);
            }
            // DW_OP_plus_uconst
            0x23 => {
                let off = read_uleb128(expr, &mut pos)?;
                let top = stack.last_mut()?;
                *top = top.wrapping_add(off);
            }
            // DW_OP_plus
            0x22 => {
                let b = stack.pop()?;
                let a = stack.pop()?;
                stack.push(a.wrapping_add(b));
            }
            // DW_OP_minus
            0x1c => {
                let b = stack.pop()?;
                let a = stack.pop()?;
                stack.push(a.wrapping_sub(b));
            }
            // DW_OP_deref
            0x06 => {
                let addr = u32::try_from(stack.pop()?).ok()?;
                let mem = instance.read_memory(addr, 4).ok()?;
                let val = u32::from_le_bytes(mem.try_into().ok()?) as u64;
                stack.push(val);
            }
            // DW_OP_stack_value
            0x9f => {
                is_stack_value = true;
            }
            _ => return None,
        }
    }

    if let Some(r) = direct_reg {
        return Some(EvalLoc::Register(r));
    }
    let top = *stack.last()?;
    if is_stack_value {
        Some(EvalLoc::Value(top))
    } else {
        Some(EvalLoc::Address(top))
    }
}

pub fn type_byte_size(ty: &DebugType) -> u32 {
    match ty {
        DebugType::UnsignedInt { size, .. } | DebugType::SignedInt { size, .. } => *size as u32,
        DebugType::Bool => 1,
        DebugType::Pointer { .. } => 4,
        DebugType::Struct { size, .. } => *size,
        DebugType::Array { element, count, .. } => type_byte_size(element).saturating_mul(*count),
        DebugType::Opaque { size, .. } => *size,
    }
}

fn ensure_scalar_type(
    writer: &mut dyn TraceWriter,
    cache: &mut HashMap<String, TypeId>,
    kind: TypeKind,
    name: &str,
) -> TypeId {
    if let Some(&id) = cache.get(name) {
        return id;
    }
    let id = TraceWriter::ensure_type_id(writer, kind, name);
    cache.insert(name.to_string(), id);
    id
}

pub fn decode_value(
    ty: &DebugType,
    bytes: &[u8],
    writer: &mut dyn TraceWriter,
    cache: &mut HashMap<String, TypeId>,
) -> Option<ValueRecord> {
    match ty {
        DebugType::Bool => {
            let tid = ensure_scalar_type(writer, cache, TypeKind::Bool, "bool");
            Some(ValueRecord::Bool {
                b: *bytes.first()? != 0,
                type_id: tid,
            })
        }
        DebugType::UnsignedInt { name, size } => {
            let tid = ensure_scalar_type(writer, cache, TypeKind::Int, name);
            let val: i64 = match *size {
                1 => *bytes.first()? as i64,
                2 => u16::from_le_bytes(bytes.get(..2)?.try_into().ok()?) as i64,
                4 => u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as i64,
                8 => u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?) as i64,
                _ => return None,
            };
            Some(ValueRecord::Int {
                i: val,
                type_id: tid,
            })
        }
        DebugType::SignedInt { name, size } => {
            let tid = ensure_scalar_type(writer, cache, TypeKind::Int, name);
            let val: i64 = match *size {
                1 => (*bytes.first()? as i8) as i64,
                2 => i16::from_le_bytes(bytes.get(..2)?.try_into().ok()?) as i64,
                4 => i32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as i64,
                8 => i64::from_le_bytes(bytes.get(..8)?.try_into().ok()?),
                _ => return None,
            };
            Some(ValueRecord::Int {
                i: val,
                type_id: tid,
            })
        }
        DebugType::Pointer { name } => {
            let tid = ensure_scalar_type(writer, cache, TypeKind::Int, name);
            let val = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as i64;
            Some(ValueRecord::Int {
                i: val,
                type_id: tid,
            })
        }
        DebugType::Struct { name, fields, .. } => {
            if fields.is_empty() {
                return None;
            }
            let mut field_vals = Vec::with_capacity(fields.len());
            let mut field_types = Vec::with_capacity(fields.len());
            for (fname, foff, fty) in fields {
                let fsz = type_byte_size(fty) as usize;
                let start = *foff as usize;
                if start + fsz > bytes.len() {
                    return None;
                }
                let fval = decode_value(fty, &bytes[start..start + fsz], writer, cache)?;
                let ftid = match &fval {
                    ValueRecord::Int { type_id, .. }
                    | ValueRecord::Bool { type_id, .. }
                    | ValueRecord::Struct { type_id, .. }
                    | ValueRecord::Sequence { type_id, .. }
                    | ValueRecord::Raw { type_id, .. } => *type_id,
                    _ => ensure_scalar_type(writer, cache, TypeKind::Raw, "?"),
                };
                field_vals.push(fval);
                field_types.push(FieldTypeRecord {
                    name: fname.clone(),
                    type_id: ftid,
                });
            }
            let struct_key = format!("struct:{name}");
            let tid = if let Some(&id) = cache.get(&struct_key) {
                id
            } else {
                let id = TraceWriter::ensure_raw_type_id(
                    writer,
                    TypeRecord {
                        kind: TypeKind::Struct,
                        lang_type: name.clone(),
                        specific_info: TypeSpecificInfo::Struct {
                            fields: field_types,
                        },
                    },
                );
                cache.insert(struct_key, id);
                id
            };
            Some(ValueRecord::Struct {
                field_values: field_vals,
                type_id: tid,
            })
        }
        DebugType::Array {
            name,
            element,
            count,
        } => {
            let esz = type_byte_size(element) as usize;
            if esz == 0 || *count > 32 {
                return None;
            }
            let mut elems = Vec::with_capacity(*count as usize);
            for idx in 0..(*count as usize) {
                let start = idx * esz;
                if start + esz > bytes.len() {
                    break;
                }
                elems.push(decode_value(
                    element,
                    &bytes[start..start + esz],
                    writer,
                    cache,
                )?);
            }
            let tid = ensure_scalar_type(writer, cache, TypeKind::Seq, name);
            Some(ValueRecord::Sequence {
                elements: elems,
                is_slice: false,
                type_id: tid,
            })
        }
        DebugType::Opaque { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codetracer_trace_writer_nim::{TraceEventsFileFormat, create_trace_writer};

    #[test]
    fn from_metadata_rejects_empty_and_indexes_functions() {
        assert!(ElfDebugInfo::from_metadata(LinkedDebugMetadata::default()).is_none());

        let meta = LinkedDebugMetadata {
            functions: vec![DebugFunction {
                name: "compute".to_string(),
                decl_file: Some("src/main.rs".to_string()),
                decl_line: 15,
                return_type: Some(DebugType::UnsignedInt {
                    name: "u32".to_string(),
                    size: 4,
                }),
                frame_base_expr: vec![0x9c],
                ranges: vec![(3, 0x100, 0x140)],
                variables: vec![],
            }],
            pc_to_source: vec![(42, 3, 0x110)],
        };
        let info = ElfDebugInfo::from_metadata(meta).expect("indexed metadata");
        assert_eq!(info.source_at_pc(42), Some((3, 0x110)));
        assert_eq!(info.function_at_pc(42), Some(0));
        assert_eq!(info.function_at_pc(99), None);
    }

    #[test]
    fn is_var_in_scope_respects_decl_line_and_scope_ranges() {
        let local = DebugVariable {
            name: "sum_val".to_string(),
            is_parameter: false,
            decl_line: 18,
            ty: DebugType::UnsignedInt {
                name: "u32".to_string(),
                size: 4,
            },
            location_expr: vec![0x91, 0x78],
            scope_ranges: vec![(3, 0x100, 0x140)],
        };
        assert!(!ElfDebugInfo::is_var_in_scope(&local, 3, 0x110, 17, false));
        assert!(!ElfDebugInfo::is_var_in_scope(&local, 3, 0x110, 18, false));
        assert!(ElfDebugInfo::is_var_in_scope(&local, 3, 0x110, 18, true));
        assert!(ElfDebugInfo::is_var_in_scope(&local, 3, 0x110, 19, false));
        assert!(!ElfDebugInfo::is_var_in_scope(&local, 3, 0x140, 19, false));

        let param = DebugVariable {
            is_parameter: true,
            ..local
        };
        assert!(ElfDebugInfo::is_var_in_scope(&param, 3, 0x110, 15, false));
    }

    #[test]
    fn leb128_decoders_handle_signed_and_unsigned() {
        let mut pos = 0;
        assert_eq!(read_uleb128(&[0xe5, 0x8e, 0x26], &mut pos), Some(624485));
        assert_eq!(pos, 3);

        let mut pos = 0;
        assert_eq!(read_sleb128(&[0x78], &mut pos), Some(-8));
        assert_eq!(pos, 1);

        let mut pos = 0;
        assert_eq!(read_sleb128(&[0xc0, 0xbb, 0x78], &mut pos), Some(-123456));
        assert_eq!(pos, 3);
    }

    #[test]
    fn decode_value_decodes_scalars_structs_and_arrays() {
        let mut writer = create_trace_writer("test.rs", &[], TraceEventsFileFormat::Ctfs);
        let mut cache = HashMap::new();

        let b_val = decode_value(&DebugType::Bool, &[1], &mut *writer, &mut cache).unwrap();
        assert!(matches!(b_val, ValueRecord::Bool { b: true, .. }));

        let u32_ty = DebugType::UnsignedInt {
            name: "u32".to_string(),
            size: 4,
        };
        let u_val = decode_value(&u32_ty, &42u32.to_le_bytes(), &mut *writer, &mut cache).unwrap();
        assert!(matches!(u_val, ValueRecord::Int { i: 42, .. }));

        let i32_ty = DebugType::SignedInt {
            name: "i32".to_string(),
            size: 4,
        };
        let s_val =
            decode_value(&i32_ty, &(-7i32).to_le_bytes(), &mut *writer, &mut cache).unwrap();
        assert!(matches!(s_val, ValueRecord::Int { i: -7, .. }));

        let struct_ty = DebugType::Struct {
            name: "Pair".to_string(),
            size: 8,
            fields: vec![
                ("a".to_string(), 0, u32_ty.clone()),
                ("b".to_string(), 4, u32_ty.clone()),
            ],
        };
        assert_eq!(type_byte_size(&struct_ty), 8);
        let mut raw = Vec::new();
        raw.extend_from_slice(&10u32.to_le_bytes());
        raw.extend_from_slice(&32u32.to_le_bytes());
        let st_val = decode_value(&struct_ty, &raw, &mut *writer, &mut cache).unwrap();
        match st_val {
            ValueRecord::Struct { field_values, .. } => {
                assert_eq!(field_values.len(), 2);
                assert!(matches!(field_values[0], ValueRecord::Int { i: 10, .. }));
                assert!(matches!(field_values[1], ValueRecord::Int { i: 32, .. }));
            }
            other => panic!("expected Struct, got {other:?}"),
        }

        let arr_ty = DebugType::Array {
            name: "[u32; 2]".to_string(),
            element: Box::new(u32_ty),
            count: 2,
        };
        let arr_val = decode_value(&arr_ty, &raw, &mut *writer, &mut cache).unwrap();
        match arr_val {
            ValueRecord::Sequence { elements, .. } => {
                assert_eq!(elements.len(), 2);
                assert!(matches!(elements[0], ValueRecord::Int { i: 10, .. }));
                assert!(matches!(elements[1], ValueRecord::Int { i: 32, .. }));
            }
            other => panic!("expected Sequence, got {other:?}"),
        }
    }
}
