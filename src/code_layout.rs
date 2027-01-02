//! What has to be known of a program's code beyond its instructions.
//!
//! Since polkavm-linker 0.38 the code of the newest 64-bit instruction set,
//! `Latest64`, is laid out in blocks of 1024 bytes, without the bitmask that
//! marked where instructions start. Its version number in the file is the same
//! as before.

use std::collections::HashSet;

use eyre::{Result, bail, eyre};
use polkavm_common::program::{Instruction, InstructionSetKind, ParsedInstruction, ProgramParts};

const BLOCK_BYTES: u32 = 1024;

/// Refuse a `Latest64` program in the layout of polkavm-linker before 0.38,
/// which would be read as other instructions.
pub fn check(program: &[u8]) -> Result<()> {
    let parts = ProgramParts::from_bytes(program.to_vec().into())
        .map_err(|e| eyre!("failed to parse program blob: {e}"))?;
    if parts.isa == InstructionSetKind::Latest64 && is_old(&parts.code_and_jump_table) {
        bail!(
            "the program is in the old layout of the 64-bit instruction set, as linked by \
             polkavm-linker before 0.38, which can't be run any more: link it again with 0.38"
        );
    }
    Ok(())
}

/// Whether `section` is, to its last byte, a code section in the old layout:
/// the number and size of the jump table's entries, the length of the code,
/// the jump table, the code, and a bit for each byte of the code. In the new
/// layout there is neither the length nor the bits, so that both fit is no
/// accident in a program of any size.
fn is_old(section: &[u8]) -> bool {
    let sizes = || {
        let mut rest = section;
        let entries = take_varint(&mut rest)? as usize;
        let (&entry_bytes, after) = rest.split_first()?;
        rest = after;
        let code = take_varint(&mut rest)? as usize;
        let bits = rest
            .len()
            .checked_sub(entries.checked_mul(entry_bytes.into())?)?
            .checked_sub(code)?;
        (code > 0 && entry_bytes <= 4 && bits == code.div_ceil(8)).then_some((code, bits))
    };
    let Some((code, bits)) = sizes() else {
        return false;
    };
    let bitmask = &section[section.len() - bits..];
    let bit = |at: usize| bitmask[at / 8] >> (at % 8) & 1 == 1;
    bit(0) && (code..bits * 8).all(|at| !bit(at))
}

/// A number as the program format writes it: the first byte's leading ones
/// say how many bytes follow.
fn take_varint(from: &mut &[u8]) -> Option<u32> {
    let (&first, rest) = from.split_first()?;
    let more = first.leading_ones() as usize;
    if more > 4 {
        return None;
    }
    let (low, rest) = rest.split_at_checked(more)?;
    *from = rest;
    let low = low
        .iter()
        .rev()
        .fold(0, |n, byte| n << 8 | u64::from(*byte));
    let high = u64::from(first & (0xff_u32 >> (more + 1)) as u8) << (8 * more);
    u32::try_from(high | low).ok()
}

/// Where the linker filled a block up, because the next instruction or basic
/// block didn't fit: `unlikely`s and one `fallthrough` up to the block's end.
/// They do nothing and are no step. A program's own `fallthrough` at that
/// place can't be told apart, and does nothing either.
pub fn padding(instruction_set: InstructionSetKind, code: &[ParsedInstruction]) -> HashSet<u32> {
    let mut padding = HashSet::new();
    if instruction_set != InstructionSetKind::Latest64 {
        return padding;
    }
    for (i, last) in code.iter().enumerate() {
        if last.next_offset.0 % BLOCK_BYTES != 0 || last.kind != Instruction::fallthrough {
            continue;
        }
        let fill = code[..i].iter().rev();
        let fill = fill.take_while(|before| before.kind == Instruction::unlikely);
        padding.insert(last.offset.0);
        padding.extend(fill.map(|before| before.offset.0));
    }
    padding
}

#[cfg(test)]
mod tests {
    use super::*;
    use polkavm_common::program::{Reg, asm};
    use polkavm_common::varint::{MAX_VARINT_LENGTH, write_varint};
    use polkavm_common::writer::ProgramBlobBuilder;

    #[test]
    fn numbers_are_read_as_the_format_writes_them() {
        for number in [
            0,
            1,
            127,
            128,
            300,
            16383,
            16384,
            1 << 21,
            1 << 28,
            u32::MAX,
        ] {
            let mut buffer = [0; MAX_VARINT_LENGTH];
            let length = write_varint(number, &mut buffer);
            let mut rest = &buffer[..length];
            assert_eq!(take_varint(&mut rest), Some(number));
            assert!(rest.is_empty());
        }
    }

    /// Programs of every small size, and some larger ones.
    #[test]
    fn no_new_program_is_taken_for_an_old_one() {
        for length in (1..400).chain([1000, 5000]) {
            let mut builder = ProgramBlobBuilder::new(InstructionSetKind::Latest64);
            builder.add_export_by_basic_block(0, b"main");
            let mut code = vec![asm::add_imm_64(Reg::A0, Reg::A0, 1); length];
            code.push(asm::ret());
            builder.set_code(&code, &[]);
            check(&builder.into_vec().unwrap()).unwrap();
        }
    }
}
