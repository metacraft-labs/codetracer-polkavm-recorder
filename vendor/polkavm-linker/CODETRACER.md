# What is ours in this folder

This is `polkavm-linker` 0.38.0 as published on crates.io (without its
`Cargo.lock`), plus the lines below. They are marked `codetracer` in the
source.

The published package names its licenses, MIT or Apache-2.0, and doesn't have
their texts. `LICENSE-MIT` and `LICENSE-APACHE` are those of its repository,
https://github.com/paritytech/polkavm, at the tag `v0.38.0` (commit
471a5b68f9dfa41e49b5d2fe80c394c1a8d68a3d).

The published linker writes a program and its line table. A recorder needs
more: the functions, parameters and local variables of the ELF's debug info,
and for each instruction of the program the place in the ELF it came from.

* `program_from_elf_with_debug` returns the program and that information
  (`LinkedDebugMetadata`), both from one run over one ELF.
* The program is the one `program_from_elf` makes, byte for byte, its line
  table included. So it can be compared with a program that was linked with
  the published 0.38.0 and the same settings. The information is collected
  after the program is finished. When that fails, there is an error that says
  so, and no program.
* A type is found in every unit of the debug info, not only in the one that
  names it: with link-time optimization (`lto = "fat"`) they are different. A
  type that can't be read is an unknown one, and never "no type".
* A function or a block can have a list of address ranges. The published linker
  takes the first one, if it has a relocation. `all_ranges` takes them all, for
  the recorder's information only.
* `DebugLine::is_inlined` is true only for a line of an inlined call.
* `LinkedDebugMetadata::lines` is a line table of its own. The published
  linker leaves out a function whose `DW_AT_low_pc` has no relocation, as in
  an ELF that keeps none against `.debug_info`. Here such a function is found
  by its address, and its lines are in this table. They are not in the
  program's table, as with the published linker.

The correction of the line rows that the folder had with 0.32.0 is gone:
0.38.0 has one.

To move to another version: put the published files here as one commit, and
these lines on top as the next.
