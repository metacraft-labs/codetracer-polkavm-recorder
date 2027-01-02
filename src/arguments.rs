//! The arguments of a call, where it is certain which ones they are.
//!
//! An ELF's debug info has a function's parameters, but not their registers.
//! Counting them off can go wrong: a parameter that the compiler removed can
//! still be listed, one that the source names `_` isn't, and nothing tells.
//! What the debug info does have is the place in the function's frame where
//! a parameter is kept. The function's first instructions store it there. They
//! are followed here, without running them, from the registers of the call. An
//! argument is what they store in its place: a whole register, or the part of
//! it that its type has, unchanged.

use std::collections::BTreeMap;

use polkavm::{RawInstance, Reg};
use polkavm_common::program::{Instruction, RawReg};
use polkavm_linker::DebugFunction;

use crate::elf_debug::{EvalLoc, Machine, eval_frame_base, eval_location, type_byte_size};

/// Why there is no value.
pub type Reason = &'static str;

pub const NO_PLACE: Reason = "the debug info gives no single place for it";
pub const OTHER_PLACE: Reason = "the function doesn't keep it in its frame";
pub const NOT_STORED: Reason = "the function's first instructions don't store it";
pub const NO_SIZE: Reason = "the size of its type isn't known";
pub const TOO_LARGE: Reason = "it is too large";

const MAX_BYTES: u32 = 4096;
const REGISTERS: usize = Reg::ALL.len();
const ARGUMENTS: [Reg; 6] = [Reg::A0, Reg::A1, Reg::A2, Reg::A3, Reg::A4, Reg::A5];

/// What a register holds after some of a function's first instructions.
#[derive(Clone, Copy)]
struct Held {
    value: u64,
    /// How many of its lower bytes are an argument's, unchanged. 0 for
    /// anything else, like an address.
    argument_bytes: u32,
}

/// The registers and the memory after a function's first instructions.
struct AfterPrologue<'a> {
    instance: &'a mut RawInstance,
    /// `None` when the value isn't known.
    registers: [Option<Held>; REGISTERS],
    /// What they stored, by address. `None` for a byte that is none of an
    /// argument.
    stored: BTreeMap<u32, Option<u8>>,
    /// The stack pointer at the call.
    frame_end: u32,
}

impl Machine for AfterPrologue<'_> {
    fn is_64_bit(&self) -> bool {
        self.instance.is_64_bit()
    }

    fn register(&self, register: Reg) -> Option<u64> {
        self.registers[register as usize].map(|held| held.value)
    }

    fn read(&mut self, address: u32, length: u32) -> Option<Vec<u8>> {
        let end = address.checked_add(length)?;
        let frame_start = self.register(Reg::SP)? as u32;
        if self.stored.range(address..end).next().is_none()
            && (end <= frame_start || address >= self.frame_end)
        {
            return self.instance.read_memory(address, length).ok();
        }
        // In the frame there is nothing but what was stored.
        (address..end)
            .map(|at| self.stored.get(&at).copied().flatten())
            .collect()
    }
}

impl<'a> AfterPrologue<'a> {
    /// `None` when `prologue` does something that isn't followed.
    fn of(prologue: &[Instruction], instance: &'a mut RawInstance) -> Option<Self> {
        let width = if instance.is_64_bit() { 8 } else { 4 };
        let mut after = Self {
            registers: Reg::ALL.map(|register| {
                Some(Held {
                    value: instance.reg(register),
                    argument_bytes: if ARGUMENTS.contains(&register) {
                        width
                    } else {
                        0
                    },
                })
            }),
            stored: BTreeMap::new(),
            frame_end: instance.reg(Reg::SP) as u32,
            instance,
        };
        prologue
            .iter()
            .all(|instruction| after.follow(instruction).is_some())
            .then_some(after)
    }

    /// `to` gets what `from` holds, changed by `change`. Of an argument, its
    /// lower `bytes` bytes are still the same.
    fn change(&mut self, to: RawReg, from: RawReg, bytes: u32, change: impl Fn(u64) -> u64) {
        let is_64_bit = self.is_64_bit();
        self.registers[to.get() as usize] = self.registers[from.get() as usize].map(|held| {
            let value = change(held.value);
            Held {
                value: if is_64_bit {
                    value
                } else {
                    value & 0xffff_ffff
                },
                argument_bytes: held.argument_bytes.min(bytes),
            }
        });
    }

    fn address(&self, base: RawReg, offset: i32) -> Option<u32> {
        Some((self.register(base.get())? as u32).wrapping_add_signed(offset))
    }

    fn store(&mut self, from: RawReg, base: RawReg, offset: i32, length: u32) -> Option<()> {
        let address = self.address(base, offset)?;
        let held = self.registers[from.get() as usize];
        for i in 0..length {
            let byte = held
                .filter(|held| i < held.argument_bytes)
                .map(|held| (held.value >> (8 * i)) as u8);
            self.stored.insert(address.checked_add(i)?, byte);
        }
        Some(())
    }

    /// An argument the caller left on the stack.
    fn load(&mut self, to: RawReg, base: RawReg, offset: i32, length: u32) -> Option<()> {
        let address = self.address(base, offset)?;
        self.registers[to.get() as usize] = self.read(address, length).map(|bytes| Held {
            value: bytes
                .iter()
                .rev()
                .fold(0, |word, byte| word << 8 | u64::from(*byte)),
            argument_bytes: length,
        });
        Some(())
    }

    fn follow(&mut self, instruction: &Instruction) -> Option<()> {
        use Instruction as I;
        // An immediate is a signed number, of a register's width.
        let wide = |immediate: i32| i64::from(immediate) as u64;
        let word = |value: u64| i64::from(value as i32) as u64;
        match *instruction {
            I::fallthrough | I::unlikely => {}
            I::load_imm(to, value) => self.change(to, to, 0, |_| wide(value)),
            I::move_reg(to, from) => self.change(to, from, 8, |a| a),
            // Of 0: a copy.
            I::add_imm_32(to, from, value) => {
                let bytes = if value == 0 { 4 } else { 0 };
                self.change(to, from, bytes, |a| word(a.wrapping_add(wide(value))));
            }
            I::add_imm_64(to, from, value) => {
                let bytes = if value == 0 { 8 } else { 0 };
                self.change(to, from, bytes, |a| a.wrapping_add(wide(value)));
            }
            // A narrow argument, cut to its size. A bool has one bit.
            I::and_imm(to, from, value) => {
                let bytes = match value {
                    1 | 0xff => 1,
                    0xffff => 2,
                    _ => 0,
                };
                self.change(to, from, bytes, |a| a & wide(value));
            }
            I::zero_extend_16(to, from) => self.change(to, from, 2, |a| a & 0xffff),
            I::sign_extend_8(to, from) => {
                self.change(to, from, 1, |a| i64::from(a as i8) as u64);
            }
            I::sign_extend_16(to, from) => {
                self.change(to, from, 2, |a| i64::from(a as i16) as u64);
            }
            I::store_indirect_u8(from, base, offset) => self.store(from, base, offset, 1)?,
            I::store_indirect_u16(from, base, offset) => self.store(from, base, offset, 2)?,
            I::store_indirect_u32(from, base, offset) => self.store(from, base, offset, 4)?,
            I::store_indirect_u64(from, base, offset) => self.store(from, base, offset, 8)?,
            I::load_indirect_u32(to, base, offset) | I::load_indirect_i32(to, base, offset) => {
                self.load(to, base, offset, 4)?;
            }
            I::load_indirect_u64(to, base, offset) => self.load(to, base, offset, 8)?,
            // A jump or a call among them.
            _ => return None,
        }
        Some(())
    }
}

/// The bytes of each of `func`'s parameters, as it is called. `prologue` has
/// its first instructions, those of the line it is declared on; none of them
/// has run.
pub fn read_arguments(
    func: &DebugFunction,
    prologue: &[Instruction],
    instance: &mut RawInstance,
) -> Vec<Result<Vec<u8>, Reason>> {
    let cfa = instance.reg(Reg::SP);
    let mut after = AfterPrologue::of(prologue, instance);
    func.variables
        .iter()
        .filter(|variable| variable.is_parameter)
        .map(|parameter| {
            let size = type_byte_size(&parameter.ty);
            if size == 0 {
                return Err(NO_SIZE);
            }
            if size > MAX_BYTES {
                return Err(TOO_LARGE);
            }
            if parameter.location_expr.is_empty() {
                return Err(NO_PLACE);
            }
            let after = after.as_mut().ok_or(NOT_STORED)?;
            let frame_base = eval_frame_base(&func.frame_base_expr, after, cfa);
            match eval_location(&parameter.location_expr, after, frame_base, cfa) {
                Some(EvalLoc::Address(at)) => {
                    let at = u32::try_from(at).map_err(|_| OTHER_PLACE)?;
                    after.read(at, size).ok_or(NOT_STORED)
                }
                // A register can have another value at the call.
                Some(EvalLoc::Register(_) | EvalLoc::Value(_)) => Err(OTHER_PLACE),
                None => Err(NOT_STORED),
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use polkavm::{BackendKind, Config, Engine, Module, ModuleConfig};
    use polkavm_common::program::{InstructionSetKind, asm};
    use polkavm_common::writer::ProgramBlobBuilder;
    use polkavm_linker::{DebugType, DebugVariable};

    /// A program before its first instruction. A0 and A1 hold
    /// 0x0102030405060708 and 0x1112131415161718, and the stack pointer is 64
    /// below the top, at a 9.
    pub(crate) fn instance() -> RawInstance {
        let mut builder = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
        builder.set_stack_size(4096);
        builder.add_export_by_basic_block(0, b"main");
        builder.set_code(&[asm::ret()], &[]);
        let mut config = Config::new();
        config.set_backend(Some(BackendKind::Interpreter));
        let engine = Engine::new(&config).unwrap();
        let program = builder.into_vec().unwrap().into();
        let module = Module::new(&engine, &ModuleConfig::new(), program).unwrap();
        let mut instance = module.instantiate().unwrap();
        let entry = module.exports().next().unwrap().program_counter();
        instance.prepare_call_untyped(entry, &[0x0102_0304_0506_0708, 0x1112_1314_1516_1718]);
        let top = module.memory_map().stack_address_high();
        instance.set_reg(Reg::SP, u64::from(top) - 64);
        instance
            .write_memory(top - 64, &[9, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        instance
    }

    /// The one parameter of a function, `size` bytes at 8 above the stack
    /// pointer. The caller's stack pointer is 32 higher.
    fn argument(size: u8, place: &[u8], prologue: &[Instruction]) -> Result<Vec<u8>, Reason> {
        let mut instance = instance();
        let func = DebugFunction {
            name: "f".to_string(),
            decl_file: None,
            decl_line: 1,
            return_type: None,
            // DW_OP_reg2, the stack pointer
            frame_base_expr: vec![0x52],
            ranges: vec![],
            variables: vec![DebugVariable {
                name: "x".to_string(),
                is_parameter: true,
                decl_line: 1,
                ty: DebugType::UnsignedInt {
                    name: format!("u{size}"),
                    size,
                },
                location_expr: place.to_vec(),
                scope_ranges: vec![],
            }],
            has_other_signature: false,
        };
        let grow = asm::add_imm_64(Reg::SP, Reg::SP, -32);
        let prologue = [&[grow], prologue].concat();
        read_arguments(&func, &prologue, &mut instance).remove(0)
    }

    /// DW_OP_fbreg 8
    const IN_FRAME: &[u8] = &[0x91, 8];

    #[test]
    fn an_argument_is_what_is_stored_in_its_place() {
        let first = 0x0102_0304_0506_0708_u64.to_le_bytes();
        let second = 0x1112_1314_1516_1718_u64.to_le_bytes();
        let store = asm::store_indirect_u64(Reg::A0, Reg::SP, 8);
        assert_eq!(argument(8, IN_FRAME, &[store]), Ok(first.to_vec()));
        // The second register's, whatever number the parameter has.
        let store = asm::store_indirect_u64(Reg::A1, Reg::SP, 8);
        assert_eq!(argument(8, IN_FRAME, &[store]), Ok(second.to_vec()));
        // Copied, and cut to its size.
        let copied = [
            asm::move_reg(Reg::A5, Reg::A1),
            asm::add_imm_64(Reg::A4, Reg::A5, 0),
            asm::store_indirect_u64(Reg::A4, Reg::SP, 8),
        ];
        assert_eq!(argument(8, IN_FRAME, &copied), Ok(second.to_vec()));
        let narrow = [
            asm::and_imm(Reg::A0, Reg::A0, 0xff),
            asm::store_indirect_u8(Reg::A0, Reg::SP, 8),
        ];
        assert_eq!(argument(1, IN_FRAME, &narrow), Ok(vec![8]));
        // Left on the stack by the caller: DW_OP_fbreg 32
        assert_eq!(argument(1, &[0x91, 32], &[]), Ok(vec![9]));
    }

    #[test]
    fn what_is_not_certain_is_no_argument() {
        let store = asm::store_indirect_u64(Reg::A0, Reg::SP, 8);
        for (size, place, prologue, expected) in [
            (8, &[][..], vec![store], NO_PLACE),
            // DW_OP_reg10 is A0, DW_OP_breg10 0 + DW_OP_stack_value its value.
            (8, &[0x5a][..], vec![store], OTHER_PLACE),
            (8, &[0x7a, 0, 0x9f][..], vec![store], OTHER_PLACE),
            (0, IN_FRAME, vec![store], NO_SIZE),
            (8, IN_FRAME, vec![], NOT_STORED),
            // Half of it, by the store or by a copy.
            (
                8,
                IN_FRAME,
                vec![asm::store_indirect_u32(Reg::A0, Reg::SP, 8)],
                NOT_STORED,
            ),
            (
                8,
                IN_FRAME,
                vec![asm::add_imm_32(Reg::A0, Reg::A0, 0), store],
                NOT_STORED,
            ),
            // Something else in the register.
            (
                8,
                IN_FRAME,
                vec![asm::add_imm_64(Reg::A0, Reg::A0, 1), store],
                NOT_STORED,
            ),
            (
                8,
                IN_FRAME,
                vec![asm::load_imm(Reg::A0, 5), store],
                NOT_STORED,
            ),
            (
                8,
                IN_FRAME,
                vec![asm::store_indirect_u64(Reg::RA, Reg::SP, 8)],
                NOT_STORED,
            ),
            // After a jump, or an instruction that isn't followed.
            (8, IN_FRAME, vec![asm::jump(0), store], NOT_STORED),
            (
                8,
                IN_FRAME,
                vec![asm::mul_64(Reg::A0, Reg::A0, Reg::A0), store],
                NOT_STORED,
            ),
        ] {
            assert_eq!(
                argument(size, place, &prologue),
                Err(expected),
                "{prologue:?}"
            );
        }
    }
}
