//! ELF DWARF debug model for PolkaVM source-level tracing.
//!
//! Uses `polkavm_linker::LinkedDebugMetadata` (extracted from the relocated
//! RISC-V ELF DWARF sections during linking) to resolve:
//! - PolkaVM PC -> enclosing Rust function (name, decl file/line, return type)
//! - In-scope Rust parameters and local variables
//! - Live variable values by evaluating DWARF location expressions against
//!   `polkavm::RawInstance` registers and guest RAM.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use codetracer_trace_types::{
    FieldTypeRecord, TypeId, TypeKind, TypeRecord, TypeSpecificInfo, ValueRecord,
};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use polkavm::Reg;
use polkavm_linker::{DebugFunction, DebugLine, DebugType, DebugVariable, LinkedDebugMetadata};

use crate::arguments::{NO_PLACE, NO_SIZE, Reason, TOO_LARGE};
use crate::source_map::debug_info_path;
use crate::stores::Stores;

const NO_MEMORY: Reason = "its place can't be read";
pub const NO_KIND: Reason = "the recorder doesn't read values of its type";
/// An optimizing compiler can write a loop's body several times in a row, and
/// its code doesn't say where a round begins. It can also leave out a store.
const OPTIMIZED: Reason =
    "the program is optimized, and its place can hold the value of an earlier round of a loop";

/// Indexed DWARF debug info for an ELF-backed PolkaVM program.
pub struct ElfDebugInfo {
    pub functions: Vec<DebugFunction>,
    /// Map from PolkaVM ProgramCounter -> (ELF section index, offset within section).
    pub pc_to_source: HashMap<u32, (u32, u64)>,
    /// The source position of each instruction that has one.
    pub lines: Vec<DebugLine>,
    /// The source files with a function that looks optimized. One function can
    /// look as if it weren't.
    optimized_files: HashSet<Option<String>>,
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
        let optimized_files = (meta.functions.iter())
            .filter(|func| {
                func.has_other_signature || has_places(func, is_led_to_by_frame) == Some(false)
            })
            .map(|func| func.decl_file.clone())
            .collect();
        Some(Self {
            functions: meta.functions,
            pc_to_source,
            lines: meta.lines,
            optimized_files,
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
    /// from the live PolkaVM instance. `index` is the variable's in `func`, and
    /// `since` the number of the store before which none counts for it.
    /// An error says why there is no value, or none yet. `None` is for a type
    /// without bytes.
    pub(crate) fn read_variable_bytes(
        &self,
        func: &DebugFunction,
        index: usize,
        instance: &mut polkavm::RawInstance,
        cfa: u64,
        stores: &Stores,
        since: u64,
    ) -> Result<Option<Vec<u8>>, Reason> {
        let var = &func.variables[index];
        if has_no_bytes(&var.ty) {
            return Ok(None);
        }
        let place = self.stored_place(func, index, instance, cfa, stores, since)?;
        let size = type_byte_size(&var.ty) as usize;
        match Self::bytes_at(place, size, instance) {
            Some(bytes) if bytes.len() == size => Ok(Some(bytes)),
            _ => Err(NO_MEMORY),
        }
    }

    /// The place of a variable, if all of it is stored there.
    pub(crate) fn stored_place(
        &self,
        func: &DebugFunction,
        index: usize,
        instance: &mut polkavm::RawInstance,
        cfa: u64,
        stores: &Stores,
        since: u64,
    ) -> Result<EvalLoc, Reason> {
        let var = &func.variables[index];
        let size = type_byte_size(&var.ty) as usize;
        if size == 0 {
            return Err(NO_SIZE);
        }
        if size > 256 {
            return Err(TOO_LARGE);
        }
        if self.optimized_files.contains(&func.decl_file) {
            return Err(OPTIMIZED);
        }
        let stack_pointer = instance.reg(Reg::SP) as u32;
        let place = |var: &DebugVariable, instance: &mut polkavm::RawInstance| {
            let mut frame = Followed {
                instance,
                stores,
                since,
                missing: None,
            };
            let frame_base = eval_frame_base(&func.frame_base_expr, &mut frame, cfa);
            let place = eval_location(&var.location_expr, &mut frame, frame_base, cfa);
            (place, frame.missing)
        };
        let (at, missing) = place(var, instance);
        if let Some(reason) = missing {
            // A pointer in the frame says where it is.
            return Err(reason);
        }
        let at = at.ok_or(NO_PLACE)?;
        if let EvalLoc::Address(at) = at {
            let at = at as u32;
            // Another variable of the function can have the same place, in a
            // block of its own. Then only the stores in this one's block count.
            let is_shared = (func.variables.iter().enumerate()).any(|(other, variable)| {
                other != index
                    && variable.scope_ranges != var.scope_ranges
                    && matches!(place(variable, instance).0, Some(EvalLoc::Address(start))
                        if (start as u32) < at.saturating_add(size as u32)
                            && at < (start as u32).saturating_add(type_byte_size(&variable.ty)))
            });
            let counts = |pc: Option<u32>| {
                !is_shared || {
                    let store = pc.and_then(|pc| self.source_at_pc(pc));
                    store.is_some_and(|store| Self::is_in_block(var, store))
                }
            };
            if let Some(reason) = stores.missing(at, &var.ty, stack_pointer, since, &counts) {
                return Err(reason);
            }
        }
        Ok(at)
    }

    /// Whether the instruction at `offset` of `section` in the ELF is in the
    /// block `var` is declared in.
    pub(crate) fn is_in_block(var: &DebugVariable, (section, offset): (u32, u64)) -> bool {
        var.scope_ranges.is_empty()
            || (var.scope_ranges.iter())
                .any(|&(of, start, end)| of == section && (start..end).contains(&offset))
    }

    fn bytes_at(
        place: EvalLoc,
        size: usize,
        instance: &mut polkavm::RawInstance,
    ) -> Option<Vec<u8>> {
        match place {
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

    /// What a function returns, as it does so: a scalar, from `Reg::A0` (and
    /// `Reg::A1` for 64 bits in a 32-bit program), or a struct around one.
    /// `None` for nothing.
    pub fn decode_return_value(
        &self,
        func_idx: usize,
        instance: &polkavm::RawInstance,
        writer: &mut dyn TraceWriter,
        type_cache: &mut HashMap<String, TypeId>,
    ) -> Option<ValueRecord> {
        let func = self.functions.get(func_idx)?;
        let ty = func.return_type.as_ref()?;
        if has_no_bytes(ty) {
            return None;
        }
        let size = type_byte_size(ty) as usize;
        let refusal = if size == 0 {
            Some(NO_SIZE)
        } else if matches!(ty, DebugType::Opaque { .. }) {
            Some(NO_KIND)
        } else if !is_one_scalar(ty) {
            Some("it isn't one scalar, and the debug info doesn't say how others are returned")
        } else if matches!(ty, DebugType::Struct { .. }) && size > register_bytes(instance) {
            Some("a struct larger than a register can be returned in memory")
        } else if size > 8 {
            Some("it is larger than 8 bytes")
        } else if !self.returns_as_declared(func) {
            Some("the compiler may have changed what the function returns")
        } else {
            None
        };
        if let Some(reason) = refusal {
            return Some(not_available(reason, writer, type_cache));
        }
        let (a0, a1) = (instance.reg(Reg::A0), instance.reg(Reg::A1));
        let bytes = if instance.is_64_bit() {
            a0
        } else {
            a0 & 0xffff_ffff | a1 << 32
        };
        let value = decode_value(ty, &bytes.to_le_bytes()[..size], writer, type_cache);
        Some(value.unwrap_or_else(|| not_available(NO_KIND, writer, type_cache)))
    }

    /// Whether a function returns what its source says. A compiler that
    /// optimizes can leave out a value nobody uses, and not every version
    /// marks the function then. So a function counts only if it looks like one
    /// that wasn't optimized: each of its small variables has one place in its
    /// frame. A function without any is judged by the others in its file.
    ///
    /// An optimized function can look like that too. If the compiler left out
    /// what it returns, only the compiler's own mark (`DW_CC_nocall`) says so,
    /// and with a compiler that doesn't set it a wrong value would be shown.
    fn returns_as_declared(&self, func: &DebugFunction) -> bool {
        if func.has_other_signature {
            return false;
        }
        has_places(func, is_in_frame).unwrap_or_else(|| {
            self.functions
                .iter()
                .filter(|other| other.decl_file == func.decl_file)
                .all(|other| {
                    !other.has_other_signature && has_places(other, is_in_frame) != Some(false)
                })
        })
    }
}

/// Whether the place of each of a function's small variables is such a one.
/// `None` if it has no small ones: a large one that is passed can have several
/// places in any program.
fn has_places(func: &DebugFunction, is_such: impl Fn(&[u8]) -> bool) -> Option<bool> {
    let mut small = (func.variables.iter())
        .filter(|variable| (1..=8).contains(&type_byte_size(&variable.ty)))
        .peekable();
    small.peek()?;
    Some(small.all(|variable| is_such(&variable.location_expr)))
}

/// Whether a variable's place is in its function's frame, or is reached from
/// there by pointers, each at a distance from where the last one points to.
/// A closure has such a way to what it uses from outside: its frame has the
/// closure's address, and the closure has addresses, or the values themselves.
/// Without optimization the compiler describes the place of each small
/// variable of a function like this.
fn is_led_to_by_frame(place: &[u8]) -> bool {
    const DEREF: u8 = 0x06;
    const PLUS_UCONST: u8 = 0x23;
    let Some(mut rest) = after_frame_place(place) else {
        return false;
    };
    loop {
        rest = match rest {
            [] => return true,
            [DEREF, rest @ ..] => rest,
            [PLUS_UCONST, rest @ ..] => match after_number(rest) {
                Some(rest) => rest,
                None => return false,
            },
            _ => return false,
        };
    }
}

/// Whether a variable's place is at a fixed distance from its function's
/// frame base, stack pointer or frame pointer, and nothing else. With another
/// operation behind it, it can be a value that is worked out.
fn is_in_frame(place: &[u8]) -> bool {
    after_frame_place(place).is_some_and(<[u8]>::is_empty)
}

/// What follows `DW_OP_fbreg`, `DW_OP_breg2` or `DW_OP_breg8` and its distance
/// at the beginning of a place.
fn after_frame_place(place: &[u8]) -> Option<&[u8]> {
    match place {
        [0x91 | 0x72 | 0x78, distance @ ..] => after_number(distance),
        _ => None,
    }
}

/// What follows a number: each of its bytes but the last has the highest bit.
fn after_number(bytes: &[u8]) -> Option<&[u8]> {
    let last = bytes.iter().position(|byte| byte & 0x80 == 0)?;
    Some(&bytes[last + 1..])
}

/// Whether a type is known to have no bytes.
fn has_no_bytes(ty: &DebugType) -> bool {
    match ty {
        DebugType::UnsignedInt { size, .. } | DebugType::SignedInt { size, .. } => *size == 0,
        DebugType::Struct { size, .. } => *size == 0,
        DebugType::Array { element, count, .. } => *count == Some(0) || has_no_bytes(element),
        DebugType::Bool | DebugType::Pointer { .. } | DebugType::Opaque { .. } => false,
    }
}

fn register_bytes(instance: &polkavm::RawInstance) -> usize {
    if instance.is_64_bit() { 8 } else { 4 }
}

/// Whether a value is one scalar, or a struct around one. Rust's own functions
/// and `extern "C"` ones return such a value in the same registers, unless it
/// is a struct larger than a register: a packed one is returned in memory by
/// Rust's own functions, and its alignment isn't read here. They also differ
/// for a struct of two, a tuple, a slice, an array or an enum with a value in
/// it, and the debug info doesn't say which kind a function is.
fn is_one_scalar(ty: &DebugType) -> bool {
    match ty {
        DebugType::UnsignedInt { .. }
        | DebugType::SignedInt { .. }
        | DebugType::Bool
        | DebugType::Pointer { .. } => true,
        // An enum's variants aren't read: it has no field here.
        DebugType::Struct { size, fields, .. } => {
            let mut parts = fields.iter().filter(|(_, _, ty)| !has_no_bytes(ty));
            match (parts.next(), parts.next()) {
                (Some((_, 0, ty)), None) => type_byte_size(ty) == *size && is_one_scalar(ty),
                _ => false,
            }
        }
        DebugType::Array { .. } | DebugType::Opaque { .. } => false,
    }
}

/// The registers and the memory a place in the debug info is about.
pub(crate) trait Machine {
    fn is_64_bit(&self) -> bool;
    /// `None` when the value isn't known.
    fn register(&self, register: Reg) -> Option<u64>;
    fn read(&mut self, address: u32, length: u32) -> Option<Vec<u8>>;
}

impl Machine for polkavm::RawInstance {
    fn is_64_bit(&self) -> bool {
        polkavm::RawInstance::is_64_bit(self)
    }

    fn register(&self, register: Reg) -> Option<u64> {
        Some(self.reg(register))
    }

    fn read(&mut self, address: u32, length: u32) -> Option<Vec<u8>> {
        self.read_memory(address, length).ok()
    }
}

/// The registers and the memory now. Notes why, when it reads something from
/// the stack that doesn't count as stored.
struct Followed<'a> {
    instance: &'a mut polkavm::RawInstance,
    stores: &'a Stores,
    since: u64,
    missing: Option<Reason>,
}

impl Machine for Followed<'_> {
    fn is_64_bit(&self) -> bool {
        self.instance.is_64_bit()
    }

    fn register(&self, register: Reg) -> Option<u64> {
        Some(self.instance.reg(register))
    }

    fn read(&mut self, address: u32, length: u32) -> Option<Vec<u8>> {
        let word = DebugType::Pointer {
            name: String::new(),
            size: length,
        };
        let stack_pointer = self.instance.reg(Reg::SP) as u32;
        let missing = (self.stores).missing(address, &word, stack_pointer, self.since, &|_| true);
        if missing.is_some() {
            self.missing = missing;
            return None;
        }
        self.instance.read_memory(address, length).ok()
    }
}

/// RISC-V DWARF register number -> PolkaVM `Reg`.
fn read_riscv_reg(machine: &impl Machine, dwarf_reg: u16) -> Option<u64> {
    let register = match dwarf_reg {
        0 => return Some(0), // x0 / zero
        1 => Reg::RA,
        2 => Reg::SP,
        5 => Reg::T0,
        6 => Reg::T1,
        7 => Reg::T2,
        8 => Reg::S0,
        9 => Reg::S1,
        10 => Reg::A0,
        11 => Reg::A1,
        12 => Reg::A2,
        13 => Reg::A3,
        14 => Reg::A4,
        15 => Reg::A5,
        _ => return None,
    };
    machine.register(register)
}

pub(crate) enum EvalLoc {
    Register(u16),
    Address(u64),
    Value(u64),
}

pub(crate) fn eval_frame_base(expr: &[u8], machine: &mut impl Machine, cfa: u64) -> Option<u64> {
    match eval_location(expr, machine, None, cfa)? {
        EvalLoc::Register(r) => read_riscv_reg(machine, r),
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

pub(crate) fn eval_location(
    expr: &[u8],
    machine: &mut impl Machine,
    frame_base: Option<u64>,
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
                let base = read_riscv_reg(machine, r)?;
                stack.push(base.wrapping_add_signed(off));
            }
            // DW_OP_fbreg
            0x91 => {
                let off = read_sleb128(expr, &mut pos)?;
                stack.push(frame_base?.wrapping_add_signed(off));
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
                let length = if machine.is_64_bit() { 8 } else { 4 };
                let bytes = machine.read(addr, length)?;
                let word = |word, byte: &u8| word << 8 | u64::from(*byte);
                stack.push(bytes.iter().rev().fold(0, word));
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

/// A record that says why there is no value.
pub(crate) fn not_available(
    reason: &str,
    writer: &mut dyn TraceWriter,
    cache: &mut HashMap<String, TypeId>,
) -> ValueRecord {
    ValueRecord::Raw {
        r: format!("not available: {reason}"),
        type_id: ensure_scalar_type(writer, cache, TypeKind::Raw, "not available"),
    }
}

pub fn type_byte_size(ty: &DebugType) -> u32 {
    match ty {
        DebugType::UnsignedInt { size, .. } | DebugType::SignedInt { size, .. } => *size as u32,
        DebugType::Bool => 1,
        DebugType::Pointer { size, .. } => *size,
        DebugType::Struct { size, .. } => *size,
        DebugType::Array { element, count, .. } => {
            type_byte_size(element).saturating_mul(count.unwrap_or(0))
        }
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
        DebugType::Pointer { name, size } => {
            let tid = ensure_scalar_type(writer, cache, TypeKind::Int, name);
            let bytes = bytes.get(..*size as usize)?.iter().rev();
            let val = bytes.fold(0, |word, byte| word << 8 | u64::from(*byte));
            Some(ValueRecord::Int {
                i: val as i64,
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
            let count = &(*count)?;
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
    use crate::stores::OF_ANOTHER;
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
                has_other_signature: false,
            }],
            pc_to_source: vec![(42, 3, 0x110)],
            lines: vec![],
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

    /// An optimizing compiler gives one place to two variables whose blocks don't
    /// overlap. Each one's value is what is stored in its own block.
    #[test]
    fn a_shared_place_holds_the_variable_of_the_block_that_stored_it() {
        let variable = |name: &str, at: u8, start: u64, end: u64| DebugVariable {
            name: name.to_string(),
            is_parameter: false,
            decl_line: 1,
            ty: DebugType::UnsignedInt {
                name: "u32".to_string(),
                size: 4,
            },
            location_expr: vec![0x91, at],
            scope_ranges: vec![(1, start, end)],
        };
        let info = ElfDebugInfo::from_metadata(LinkedDebugMetadata {
            functions: vec![DebugFunction {
                name: "f".to_string(),
                decl_file: None,
                decl_line: 1,
                return_type: None,
                // DW_OP_reg2, the stack pointer
                frame_base_expr: vec![0x52],
                ranges: vec![(1, 0, 0x40)],
                variables: vec![
                    variable("first", 8, 0x10, 0x20),
                    variable("second", 8, 0x20, 0x40),
                    variable("alone", 16, 0x10, 0x20),
                ],
                has_other_signature: false,
            }],
            // An instruction before the blocks, one in each.
            pc_to_source: vec![(1, 1, 0x0c), (2, 1, 0x14), (3, 1, 0x28)],
            lines: vec![],
        })
        .unwrap();
        let mut instance = crate::arguments::tests::instance();
        let sp = instance.reg(Reg::SP) as u32;
        let mut stores = Stores::default();
        let mut shown = |stores: &Stores, index: usize| {
            let func = &info.functions[0];
            let value = info.read_variable_bytes(func, index, &mut instance, 0, stores, 0);
            value.map(|bytes| bytes.is_some())
        };
        // Stored outside their blocks: that says nothing for a shared place.
        for pc in [Some(1), None] {
            stores.store(sp + 8, 4, sp, pc);
            stores.store(sp + 16, 4, sp, pc);
            assert_eq!(shown(&stores, 0), Err(OF_ANOTHER));
            assert_eq!(shown(&stores, 1), Err(OF_ANOTHER));
            assert_eq!(shown(&stores, 2), Ok(true));
        }
        stores.store(sp + 8, 4, sp, Some(2));
        assert_eq!(shown(&stores, 0), Ok(true));
        assert_eq!(shown(&stores, 1), Err(OF_ANOTHER));
        stores.store(sp + 8, 4, sp, Some(3));
        assert_eq!(shown(&stores, 0), Err(OF_ANOTHER));
        assert_eq!(shown(&stores, 1), Ok(true));
    }

    /// One function of an optimized file can have all its variables in its frame.
    #[test]
    fn no_variable_of_an_optimized_file_is_shown() {
        let function = |file: &str, place: &[u8], has_other_signature| DebugFunction {
            name: "f".to_string(),
            decl_file: Some(file.to_string()),
            decl_line: 1,
            return_type: None,
            // DW_OP_reg2, the stack pointer
            frame_base_expr: vec![0x52],
            ranges: vec![],
            variables: vec![DebugVariable {
                name: "a".to_string(),
                is_parameter: false,
                decl_line: 1,
                ty: DebugType::Bool,
                location_expr: place.to_vec(),
                scope_ranges: vec![],
            }],
            has_other_signature,
        };
        let in_frame = &[0x91, 8][..];
        let info = ElfDebugInfo::from_metadata(LinkedDebugMetadata {
            functions: vec![
                function("plain.rs", in_frame, false),
                // DW_OP_deref
                function("plain.rs", &[0x91, 6, 6, 6], false),
                function("optimized.rs", in_frame, false),
                // A list of places, for which the linker gives none.
                function("optimized.rs", &[], false),
                function("marked.rs", in_frame, true),
            ],
            pc_to_source: vec![(0, 0, 0)],
            lines: vec![],
        })
        .unwrap();
        let mut instance = crate::arguments::tests::instance();
        let sp = instance.reg(Reg::SP) as u32;
        let mut stores = Stores::default();
        stores.store(sp + 8, 1, sp, None);
        let shown = [0, 2, 3, 4]
            .map(|index| &info.functions[index])
            .map(|func| {
                let value = info.read_variable_bytes(func, 0, &mut instance, 0, &stores, 0);
                value.map(|bytes| bytes.is_some())
            });
        let optimized = Err(OPTIMIZED);
        assert_eq!(shown, [Ok(true), optimized, optimized, optimized]);
    }

    /// The places of variables that an unoptimized closure uses from outside. The
    /// second of two that it has the addresses of is at 91 04 06 23 04 06.
    #[test]
    fn a_place_that_pointers_lead_to_from_the_frame_is_not_optimized() {
        for place in [
            &[0x91, 0x04][..],
            // DW_OP_deref
            &[0x91, 0x04, 0x06],
            &[0x91, 0x04, 0x06, 0x06],
            // DW_OP_plus_uconst
            &[0x91, 0x04, 0x23, 0x04],
            &[0x91, 0x04, 0x06, 0x23, 0x04],
            &[0x91, 0x04, 0x06, 0x23, 0x04, 0x06],
            &[0x91, 0x04, 0x06, 0x23, 0xa0, 0x01, 0x06],
            &[0x72, 0x04, 0x06, 0x23, 0x04, 0x06, 0x06, 0x23, 0x08, 0x06],
        ] {
            assert!(is_led_to_by_frame(place), "{place:x?}");
        }
        for place in [
            &[][..],
            &[0x91],
            &[0x06],
            // DW_OP_reg10 and DW_OP_breg10
            &[0x5a],
            &[0x7a, 0x04, 0x06],
            // DW_OP_stack_value: the variable is the sum.
            &[0x91, 0x08, 0x9f],
            &[0x91, 0x04, 0x06, 0x23, 0x04, 0x9f],
            // DW_OP_plus, DW_OP_piece, and a distance without its end
            &[0x91, 0x04, 0x06, 0x22],
            &[0x91, 0x04, 0x93, 0x04],
            &[0x91, 0x04, 0x06, 0x23],
            &[0x91, 0x04, 0x06, 0x23, 0x84],
        ] {
            assert!(!is_led_to_by_frame(place), "{place:x?}");
        }
    }

    #[test]
    fn a_function_returns_as_declared_when_its_variables_are_in_its_frame() {
        let function = |name: &str, place: Option<&[u8]>| DebugFunction {
            name: name.to_string(),
            decl_file: Some("lib.rs".to_string()),
            decl_line: 1,
            return_type: None,
            frame_base_expr: vec![],
            ranges: vec![],
            variables: place
                .into_iter()
                .map(|place| DebugVariable {
                    name: "a".to_string(),
                    is_parameter: false,
                    decl_line: 1,
                    ty: DebugType::Bool,
                    location_expr: place.to_vec(),
                    scope_ranges: vec![],
                })
                .collect(),
            has_other_signature: false,
        };
        for (place, expected) in [
            (&[0x91, 0x08][..], true),
            (&[0x72, 0xc0, 0x00], true),
            (&[0x78, 0x70], true),
            // DW_OP_stack_value: the variable is the sum. DW_OP_deref: it is
            // where the frame points to.
            (&[0x78, 0x10, 0x9f], false),
            (&[0x91, 0xc0, 0x00, 0x9f], false),
            (&[0x91, 0x08, 0x06], false),
            (&[0x5a], false),
            (&[0x91], false),
            (&[0x91, 0xc0], false),
            (&[], false),
        ] {
            let meta = LinkedDebugMetadata {
                functions: vec![function("one", Some(place)), function("other", None)],
                pc_to_source: vec![(0, 0, 0)],
                lines: vec![],
            };
            let info = ElfDebugInfo::from_metadata(meta).unwrap();
            for function in &info.functions {
                let name = &function.name;
                assert_eq!(
                    info.returns_as_declared(function),
                    expected,
                    "{name} {place:x?}"
                );
            }
        }
    }

    #[test]
    fn a_struct_around_one_scalar_is_one() {
        let number = |size| DebugType::UnsignedInt {
            name: format!("u{}", 8 * u32::from(size)),
            size,
        };
        let of = |size, fields: &[(u32, DebugType)]| DebugType::Struct {
            name: "S".to_string(),
            size,
            fields: fields
                .iter()
                .map(|(offset, ty)| ("f".to_string(), *offset, ty.clone()))
                .collect(),
        };
        let array = |count| DebugType::Array {
            name: "A".to_string(),
            element: Box::new(number(4)),
            count,
        };
        let pointer = || DebugType::Pointer {
            name: "&u8".to_string(),
            size: 4,
        };
        let unknown = || DebugType::Opaque {
            name: "?".to_string(),
            size: 0,
        };
        for one in [
            number(8),
            DebugType::Bool,
            pointer(),
            of(4, &[(0, number(4))]),
            of(4, &[(0, of(4, &[(0, pointer())]))]),
            // Beside something without bytes, like `PhantomData`. It is
            // returned like the scalar, but `decode_value` doesn't read it.
            of(4, &[(0, of(0, &[])), (0, number(4))]),
        ] {
            assert!(is_one_scalar(&one), "{one:?}");
        }
        for other in [
            of(8, &[(0, number(4)), (4, number(4))]),
            of(8, &[(0, pointer()), (4, number(4))]),
            of(4, &[(0, of(4, &[(0, number(2)), (2, number(2))]))]),
            // An enum, one with a field of its own, and a field with a gap.
            of(8, &[]),
            of(4, &[(0, unknown()), (0, number(4))]),
            of(8, &[(0, number(4))]),
            of(8, &[(4, number(4))]),
            array(Some(1)),
            array(Some(2)),
            array(None),
            of(4, &[(0, array(Some(1)))]),
            unknown(),
        ] {
            assert!(!is_one_scalar(&other), "{other:?}");
        }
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
            count: Some(2),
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
