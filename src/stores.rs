//! What a program has stored on its stack.
//!
//! The debug info has a variable's place for the whole block it is declared
//! in. Before the program stores the variable there, the place holds what an
//! earlier call or an earlier round of a loop has left. So the stores are
//! followed, and a place counts only once each byte of the variable is stored:
//! by the function, by one it calls, or by a host function.

use std::collections::BTreeMap;

use polkavm::{RawInstance, Reg};
use polkavm_common::program::{Instruction, RawReg};
use polkavm_linker::DebugType;

use crate::arguments::Reason;
use crate::elf_debug::type_byte_size;

/// Why a value isn't known yet. What a host function writes isn't followed, so
/// they say what the program has done, not what is in the place.
pub const NOT_YET: Reason = "the program has stored nothing in its place yet";
pub const PARTLY: Reason = "the program has stored only a part of it";
pub const NOT_THIS_ROUND: Reason = "the program hasn't stored all of it in this round of the loop";
pub const OF_ANOTHER: Reason =
    "it shares its place with another variable, and what is stored there may be that one's";

/// A store: its number, and the instruction. `None` for a host function.
#[derive(Clone, Copy)]
struct Store {
    number: u64,
    pc: Option<u32>,
}

/// The last store to each byte of the stack.
#[derive(Default)]
pub struct Stores {
    last: BTreeMap<u32, Store>,
    number: u64,
}

impl Stores {
    /// A function is called: what is below the stack pointer is no longer
    /// anybody's.
    pub fn enter(&mut self, stack_pointer: u32) {
        self.last = self.last.split_off(&stack_pointer);
    }

    /// The number of the last store.
    pub fn now(&self) -> u64 {
        self.number
    }

    /// `length` bytes are stored at `address`. What isn't on the stack isn't
    /// followed.
    pub fn store(&mut self, address: u32, length: u32, stack_pointer: u32, pc: Option<u32>) {
        self.number += 1;
        let number = self.number;
        for at in address.max(stack_pointer)..address.saturating_add(length) {
            self.last.insert(at, Store { number, pc });
        }
    }

    /// The instruction at `pc` is about to run.
    pub fn follow(&mut self, instruction: &Instruction, pc: u32, instance: &RawInstance) {
        use Instruction as I;
        let at = |base: RawReg, offset: i32| {
            (instance.reg(base.get()) as u32).wrapping_add_signed(offset)
        };
        let (address, length) =
            match *instruction {
                I::store_indirect_u8(_, base, offset)
                | I::store_imm_indirect_u8(base, offset, _) => (at(base, offset), 1),
                I::store_indirect_u16(_, base, offset)
                | I::store_imm_indirect_u16(base, offset, _) => (at(base, offset), 2),
                I::store_indirect_u32(_, base, offset)
                | I::store_imm_indirect_u32(base, offset, _) => (at(base, offset), 4),
                I::store_indirect_u64(_, base, offset)
                | I::store_imm_indirect_u64(base, offset, _) => (at(base, offset), 8),
                I::store_u8(_, address) | I::store_imm_u8(address, _) => (address as u32, 1),
                I::store_u16(_, address) | I::store_imm_u16(address, _) => (address as u32, 2),
                I::store_u32(_, address) | I::store_imm_u32(address, _) => (address as u32, 4),
                I::store_u64(_, address) | I::store_imm_u64(address, _) => (address as u32, 8),
                I::memset => (instance.reg(Reg::A0) as u32, instance.reg(Reg::A2) as u32),
                _ => return,
            };
        self.store(address, length, instance.reg(Reg::SP) as u32, Some(pc));
    }

    /// Why a value of type `ty` at `address` doesn't count as stored: for that,
    /// all of it has to be, by stores after number `since` that `counts` takes
    /// by their instruction. `None` if it does. A place that isn't on the stack
    /// always does.
    pub fn missing(
        &self,
        address: u32,
        ty: &DebugType,
        stack_pointer: u32,
        since: u64,
        counts: &dyn Fn(Option<u32>) -> bool,
    ) -> Option<Reason> {
        if address < stack_pointer {
            return None;
        }
        let (mut stored, mut never, mut before, mut of_another) = (false, false, false, false);
        each_scalar(ty, 0, &mut |offset, size| {
            let start = address.saturating_add(offset);
            for at in start..start.saturating_add(size) {
                match self.last.get(&at) {
                    None => never = true,
                    Some(store) if store.number <= since => before = true,
                    Some(store) if !counts(store.pc) => of_another = true,
                    Some(_) => stored = true,
                }
            }
        });
        if before {
            Some(NOT_THIS_ROUND)
        } else if of_another {
            Some(OF_ANOTHER)
        } else if never {
            Some(if stored { PARTLY } else { NOT_YET })
        } else {
            None
        }
    }
}

/// Calls `visit` with the offset and size of each scalar in a type. Between
/// them can be bytes that are never stored.
fn each_scalar(ty: &DebugType, at: u32, visit: &mut dyn FnMut(u32, u32)) {
    match ty {
        DebugType::Struct { fields, .. } if !fields.is_empty() => {
            for (_, offset, ty) in fields {
                each_scalar(ty, at.saturating_add(*offset), visit);
            }
        }
        DebugType::Array { element, count, .. } => {
            let size = type_byte_size(element);
            for i in 0..count.unwrap_or(0) {
                let offset = i.saturating_mul(size);
                each_scalar(element, at.saturating_add(offset), visit);
            }
        }
        _ => visit(at, type_byte_size(ty)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(size: u8) -> DebugType {
        DebugType::UnsignedInt {
            name: "u".to_string(),
            size,
        }
    }

    const TOP: u32 = 0x1000;

    fn have(stores: &Stores, ty: &DebugType, since: u64) -> bool {
        stores.missing(TOP, ty, TOP, since, &|_| true).is_none()
    }

    #[test]
    fn a_value_is_there_once_all_its_scalars_are_stored() {
        let mut stores = Stores::default();
        assert!(!have(&stores, &number(8), 0));
        stores.store(TOP, 4, TOP, None);
        assert!(have(&stores, &number(4), 0) && !have(&stores, &number(8), 0));
        stores.store(TOP + 4, 4, TOP, None);
        assert!(have(&stores, &number(8), 0));

        // A byte and a word, with three bytes between them.
        let pair = DebugType::Struct {
            name: "S".to_string(),
            size: 8,
            fields: vec![
                ("a".to_string(), 0, number(1)),
                ("b".to_string(), 4, number(4)),
            ],
        };
        let mut stores = Stores::default();
        stores.store(TOP, 1, TOP, None);
        assert!(!have(&stores, &pair, 0));
        stores.store(TOP + 4, 4, TOP, None);
        assert!(have(&stores, &pair, 0));

        let array = DebugType::Array {
            name: "A".to_string(),
            element: Box::new(number(2)),
            count: Some(3),
        };
        let mut stores = Stores::default();
        stores.store(TOP, 4, TOP, None);
        assert!(!have(&stores, &array, 0));
        stores.store(TOP + 4, 2, TOP, None);
        assert!(have(&stores, &array, 0));
    }

    #[test]
    fn earlier_stores_and_those_of_others_do_not_count() {
        let mut stores = Stores::default();
        stores.store(TOP, 4, TOP, Some(7));
        let since = stores.now();
        assert!(have(&stores, &number(4), since - 1) && !have(&stores, &number(4), since));
        let by = |pc| stores.missing(TOP, &number(4), TOP, 0, &|store| store == Some(pc));
        assert_eq!((by(7), by(8)), (None, Some(OF_ANOTHER)));

        // A call's frame lies where an earlier call's was.
        stores.store(TOP - 4, 4, TOP - 4, Some(7));
        let mine = |stores: &Stores| stores.missing(TOP - 4, &number(4), TOP - 4, 0, &|_| true);
        assert_eq!(mine(&stores), None);
        stores.enter(TOP);
        assert_eq!(mine(&stores), Some(NOT_YET));
        assert!(have(&stores, &number(4), 0));
    }

    #[test]
    fn the_reason_says_what_the_program_has_stored() {
        let mut stores = Stores::default();
        let why = |stores: &Stores, since| stores.missing(TOP, &number(8), TOP, since, &|_| true);
        assert_eq!(why(&stores, 0), Some(NOT_YET));
        stores.store(TOP, 4, TOP, None);
        assert_eq!(why(&stores, 0), Some(PARTLY));
        stores.store(TOP + 4, 4, TOP, None);
        assert_eq!(why(&stores, 0), None);
        // The first half is of an earlier round, then both are.
        assert_eq!(why(&stores, 1), Some(NOT_THIS_ROUND));
        assert_eq!(why(&stores, 2), Some(NOT_THIS_ROUND));
    }

    #[test]
    fn what_is_not_on_the_stack_is_not_followed() {
        let mut stores = Stores::default();
        stores.store(TOP - 2, 4, TOP, None);
        assert_eq!(
            stores.last.keys().copied().collect::<Vec<_>>(),
            [TOP, TOP + 1]
        );
        assert_eq!(stores.missing(8, &number(4), TOP, 0, &|_| false), None);
    }
}
