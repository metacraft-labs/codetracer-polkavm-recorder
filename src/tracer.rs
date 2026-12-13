//! Tracer implementation for PolkaVM.
//!
//! Steps through a PolkaVM program using step tracing and emits
//! CodeTracer trace events (steps, calls, returns, variables).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use codetracer_trace_types::{EventLogKind, Line, NONE_VALUE, TypeKind, ValueRecord};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use codetracer_trace_writer_nim::{TraceEventsFileFormat, create_trace_writer};
use eyre::{Context, Result, eyre};
use polkavm::{
    Config, Engine, GasMeteringKind, InterruptKind, Module, ModuleConfig, ProgramBlob, Reg,
};
use polkavm_common::program::Instruction;

/// Name of the environment variable that opts the recorder into gas
/// metering with a caller-supplied budget.  When set to a positive
/// integer, the recorder enables synchronous gas metering on the module
/// and primes the instance gas counter to the supplied value, so a
/// program that exceeds the budget surfaces an `InterruptKind::NotEnoughGas`
/// interrupt.  The `not_enough_gas_test` fixture pins this on; pre-fix
/// the recorder never enabled gas metering, so the NotEnoughGas arm of
/// `run_step_loop` was dead code.
const GAS_LIMIT_ENV: &str = "POLKAVM_RECORDER_GAS_LIMIT";

thread_local! {
    /// Per-thread override of the gas budget used by `trace_program`.
    /// When `Some(n)`, the recorder enables synchronous gas metering
    /// with budget `n` regardless of the `POLKAVM_RECORDER_GAS_LIMIT`
    /// env var.  Tests use this to drive the NotEnoughGas termination
    /// arm without affecting sibling tests running in parallel on
    /// other threads.  See `set_thread_local_gas_limit`.
    static THREAD_GAS_LIMIT: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };

}

/// Override the gas limit for recordings on the current thread.
///
/// Pass `Some(n)` to opt into synchronous gas metering with budget
/// `n`; pass `None` to clear the override (falling back to the
/// `POLKAVM_RECORDER_GAS_LIMIT` env var if set).
///
/// This is exposed for test-side use: cargo runs tests on multiple
/// threads in parallel within a single test binary, so a process-wide
/// env var would leak state into sibling tests.  Setting the budget
/// via a thread-local keeps the configuration isolated.
pub fn set_thread_local_gas_limit(limit: Option<i64>) {
    THREAD_GAS_LIMIT.with(|cell| cell.set(limit));
}

// The recorder is CTFS-only per `Recorder-CLI-Conventions.md` §4 (see
// `codetracer-specs`).  We pin every `create_trace_writer` call site to
// this constant so the tracer surface no longer carries a `format`
// parameter and the writer cannot accidentally drift away from the
// canonical multi-stream container.
const CTFS_FORMAT: TraceEventsFileFormat = TraceEventsFileFormat::Ctfs;

use crate::dwarf_variables::DwarfVariableInfo;
use crate::elf_debug::{ElfDebugInfo, decode_value, type_byte_size};
use crate::host_functions::{self, HostFunctionHandler, NoOpHostFunctionHandler};
use crate::solidity;
use crate::source_map::SourceMapper;

fn is_user_source_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if s.is_empty() || s.starts_with('<') {
        return false;
    }
    if s.starts_with("/nix/store/") || s.contains("/.cargo/registry/") || s.contains("/rustc/") {
        return false;
    }
    true
}

fn read_guest_utf8(instance: &mut polkavm::RawInstance, ptr: u64, len: u64) -> Option<String> {
    if len == 0 || len > 4096 {
        return None;
    }
    let addr = u32::try_from(ptr).ok()?;
    let bytes = instance.read_memory(addr, len as u32).ok()?;
    String::from_utf8(bytes).ok()
}

/// Shadow call stack for in-program subroutine calls, shared by the
/// bytecode and ELF step loops (through `FrameTracker`).
///
/// PolkaVM has no call or return opcode. A call links a return address
/// into RA and jumps (`load_imm_and_jump`, `load_imm_and_jump_indirect`,
/// or, when polkavm-linker left the call split, `load_imm(RA, ret)` and
/// the jump that ends its block: see `unfused_call`); a return is an
/// indirect jump through RA to that address (`jump_indirect(RA, 0)`,
/// spelt `ret`). Return addresses are jump-table addresses, the same
/// values `jump_indirect` computes, so a jump through RA is a return
/// exactly when its target is the return address of a frame that is
/// still open. Any other jump through RA is computed dispatch: a call
/// whose return address the recorder cannot know. An indirect jump
/// through any other register changes no frame (see `transition`).
struct ShadowCallStack {
    /// Return address of each open frame, outermost first. `None` marks
    /// a frame entered by computed dispatch; it closes when control
    /// returns to a frame below it.
    frames: Vec<Option<u32>>,
    /// Program counter of each jump-table entry, by index.
    jump_table: Vec<u32>,
    /// Return addresses linked by un-fused calls (see
    /// `unfused_call_returns`). A jump through RA to one of them that no
    /// open frame returns to is the return of such a call that opened no
    /// frame (see `unfused_call`), not dispatch.
    unfused_returns: HashSet<u32>,
    /// The return address an un-fused call linked into RA, until the
    /// last instruction of the link's basic block runs (see
    /// `unfused_call`).
    unfused_link: Option<u32>,
}

impl ShadowCallStack {
    /// The program counter a dynamic jump to `address` lands on, if the
    /// address names a jump-table entry.
    fn resolve(&self, address: u32) -> Option<u32> {
        use polkavm_common::abi::VM_CODE_ADDRESS_ALIGNMENT;
        if address == 0 || address & (VM_CODE_ADDRESS_ALIGNMENT - 1) != 0 {
            return None;
        }
        let index = (address / VM_CODE_ADDRESS_ALIGNMENT - 1) as usize;
        self.jump_table.get(index).copied()
    }

    /// The trace name of a function entered by a dynamic jump to
    /// `address`: the same `fn_at_pc_<pc>` a direct call to that code
    /// gets, or `fn_at_addr_<address>` when no code lives there.
    fn callee_name(&self, address: u32) -> String {
        match self.resolve(address) {
            Some(pc) => format!("fn_at_pc_{pc}"),
            None => format!("fn_at_addr_{address:#x}"),
        }
    }

    /// A call by a dynamic jump to `address`.
    fn call_to(&self, address: u32) -> FrameTransition {
        FrameTransition::Call {
            name: self.callee_name(address),
            pc: self.resolve(address),
        }
    }

    /// How many open frames a jump to `target` closes: every frame above
    /// and including the innermost one whose return address is `target`.
    fn frames_closed_by(&self, target: u32) -> Option<usize> {
        self.frames
            .iter()
            .rposition(|frame| *frame == Some(target))
            .map(|index| self.frames.len() - index)
    }

    /// The frame change `instruction` makes when it runs with the register
    /// values `reg` reads (its inputs: step tracing stops before an
    /// instruction runs), applied to the stack. Only RA carries return
    /// addresses, as in the RISC-V calling convention PolkaVM code follows:
    ///
    ///   * `load_imm_and_jump(RA, ret, callee)` and
    ///     `load_imm_and_jump_indirect(RA, base, ret, off)` link `ret` into
    ///     RA and jump: a call returning to `ret`. The indirect form's
    ///     target is computed from `base` before the link is written.
    ///     Linking into another register is a load and a jump, no call.
    ///   * `jump_indirect(RA, _)` to the return address of an open frame
    ///     returns from that frame and every frame above it; to the return
    ///     address of an un-fused call that opened no frame (see
    ///     `unfused_call`) it changes no frame; to any other address it is
    ///     computed dispatch: a call.
    ///   * an indirect jump through any other register (a jump table, a
    ///     computed goto) changes no frame, even when it lands on an open
    ///     frame's return address: in recursive code that address is also
    ///     ordinary code of the callee.
    fn transition(
        &mut self,
        instruction: &Instruction,
        reg: impl Fn(Reg) -> u64,
    ) -> FrameTransition {
        match *instruction {
            Instruction::load_imm_and_jump(link, value, target) if link.get() == Reg::RA => {
                self.frames.push(Some(value));
                FrameTransition::Call {
                    name: format!("fn_at_pc_{target}"),
                    pc: Some(target),
                }
            }
            Instruction::load_imm_and_jump_indirect(link, base, value, offset)
                if link.get() == Reg::RA =>
            {
                let target = (reg(base.get()) as u32).wrapping_add(offset);
                self.frames.push(Some(value));
                self.call_to(target)
            }
            Instruction::jump_indirect(base, offset) if base.get() == Reg::RA => {
                let target = (reg(Reg::RA) as u32).wrapping_add(offset);
                if let Some(closed) = self.frames_closed_by(target) {
                    self.frames.truncate(self.frames.len() - closed);
                    FrameTransition::Return(closed)
                } else if self.unfused_returns.contains(&target) {
                    // The return of an un-fused call that opened no frame
                    // (its callee was inlined whole, or RA no longer held
                    // the link at the jump: see `unfused_call`), so it
                    // closes none. Treating it as dispatch would open a
                    // frame on every such call, one nested in the other,
                    // for the rest of the run.
                    FrameTransition::None
                } else {
                    self.frames.push(None);
                    self.call_to(target)
                }
            }
            _ => FrameTransition::None,
        }
    }

    /// The frame change a step makes: the call of an un-fused call when
    /// `instruction` is its jump (see `unfused_call`), else `transition`.
    /// `landing` is the program counter control reached when the
    /// instruction ran, if it reached code.
    fn step(
        &mut self,
        instruction: &Instruction,
        reg: impl Fn(Reg) -> u64,
        landing: Option<u32>,
    ) -> FrameTransition {
        match self.unfused_call(instruction, &reg, landing) {
            Some(call) => call,
            None => self.transition(instruction, reg),
        }
    }

    /// The call an un-fused call makes, when `instruction` is its jump.
    ///
    /// polkavm-linker leaves a call split when it cannot fuse it (see
    /// `unfused_call_returns`): `load_imm(RA, ret)` links the return
    /// address, and the last instruction of the link's basic block enters
    /// the callee: a `jump`, a `fallthrough` into a callee laid out next,
    /// or, when the linker inlined the callee's first block into the call
    /// site, that block's own last instruction. That instruction is the
    /// call. When it runs with RA still holding the link and control lands
    /// on code other than `ret`, it opens a frame returning to `ret`, named
    /// after the code it lands on as a fused call's callee is, and the
    /// callee's `ret` to `ret` closes it like any other: one Call and one
    /// Return per call.
    ///
    /// The link opens no frame when its block ends by jumping through RA
    /// or lands on `ret` itself (the callee inlined whole: its `ret` jumps
    /// from the caller's block straight to `ret`, through RA or as the
    /// direct jump the linker folds it into once RA holds a known address;
    /// or computed dispatch), by a fused call (an inlined callee's own
    /// call), or after RA changed. Its return then changes no frame (see
    /// `transition`).
    fn unfused_call(
        &mut self,
        instruction: &Instruction,
        reg: &impl Fn(Reg) -> u64,
        landing: Option<u32>,
    ) -> Option<FrameTransition> {
        // A call's return address is code the caller continues at: a
        // jump-table entry. Loading the host's address (or any other) into
        // RA before a jump links no call: it restores the entry point's own
        // return address for a tail jump.
        let links =
            |value: u32| self.unfused_returns.contains(&value) && self.resolve(value).is_some();
        match *instruction {
            Instruction::load_imm(dst, value) if dst.get() == Reg::RA => {
                self.unfused_link = Some(value).filter(|&v| links(v));
                return None;
            }
            Instruction::load_imm64(dst, value) if dst.get() == Reg::RA => {
                self.unfused_link = u32::try_from(value).ok().filter(|&v| links(v));
                return None;
            }
            _ if !instruction.opcode().starts_new_basic_block() => return None,
            _ => {}
        }
        let link = self.unfused_link.take()?;
        let jumps_through_ra = match *instruction {
            Instruction::jump_indirect(base, _) => base.get() == Reg::RA,
            Instruction::load_imm_and_jump(dst, ..)
            | Instruction::load_imm_and_jump_indirect(dst, ..) => dst.get() == Reg::RA,
            _ => false,
        };
        let landing = landing?;
        let lands_on_return = self.resolve(link) == Some(landing);
        if jumps_through_ra || lands_on_return || reg(Reg::RA) as u32 != link {
            return None;
        }
        self.frames.push(Some(link));
        Some(FrameTransition::Call {
            name: format!("fn_at_pc_{landing}"),
            pc: Some(landing),
        })
    }

    /// A frame entered without a call instruction, `ra` being RA on entry.
    /// When `ra` is the return address of an un-fused call that opened no
    /// frame (see `unfused_call`) and no open frame returns there, the
    /// frame is that call's callee and returns to `ra`. Otherwise it is a
    /// tail jump into a function: it closes with the frame below it.
    /// Recursion through such calls that link the same address at two
    /// levels is not told apart: the inner return then closes the outer
    /// frame (bounded, and every Return still matches a Call).
    fn enter_without_call(&mut self, ra: u32) {
        let returns_to = (self.unfused_returns.contains(&ra)
            && self.frames_closed_by(ra).is_none())
        .then_some(ra);
        self.frames.push(returns_to);
    }

    /// Close every open frame, when execution ends; how many there were.
    fn close_all(&mut self) -> usize {
        let open = self.frames.len();
        self.frames.clear();
        open
    }
}

/// The return addresses un-fused calls link.
///
/// polkavm-linker splits every call into `load_imm(RA, ret)` and a jump,
/// and fuses the pair back into `load_imm_and_jump(RA, ret, callee)` only
/// when the link is still the last instruction of its block and the
/// return block follows in layout. Otherwise the call stays split: the
/// link is followed by the jump, by a `fallthrough` into a callee laid out
/// next, or by the first instructions of an inlined callee. These are the
/// addresses every `load_imm` into RA links, except one directly followed
/// by `jump_indirect(RA, _)`: that jumps to the loaded address itself,
/// which is computed dispatch.
///
/// Both step loops record a split call as a call: the last instruction of
/// the link's block opens the callee's frame, which the callee's `ret` to
/// `ret` closes (see `ShadowCallStack::unfused_call`). The ELF loop also
/// opens a frame for a user function it enters without a call (see
/// `ShadowCallStack::enter_without_call`); `record()` links ELF files
/// without optimisation, where the linker fuses every call, so the ELF
/// loop meets split calls only defensively.
fn unfused_call_returns(instruction_at_pc: &HashMap<u32, Instruction>) -> HashSet<u32> {
    let mut pcs: Vec<u32> = instruction_at_pc.keys().copied().collect();
    pcs.sort_unstable();
    pcs.iter()
        .enumerate()
        .filter_map(|(i, pc)| {
            let linked = match instruction_at_pc[pc] {
                Instruction::load_imm(reg, value) if reg.get() == Reg::RA => value,
                Instruction::load_imm64(reg, value) if reg.get() == Reg::RA => {
                    u32::try_from(value).ok()?
                }
                _ => return None,
            };
            match pcs.get(i + 1).map(|next| instruction_at_pc[next]) {
                Some(Instruction::jump_indirect(base, _)) if base.get() == Reg::RA => None,
                _ => Some(linked),
            }
        })
        .collect()
}

/// A step whose instruction has been reported but may not have run.
///
/// PolkaVM reports a basic block's first instruction before charging the
/// block's gas, so the effects of a step (a Call or Return, an error
/// event) are held until the next interrupt shows the instruction ran.
/// The registers are captured when the step is reported: they are the
/// instruction's inputs.
struct PendingStep {
    instruction: Instruction,
    pc: polkavm_common::program::ProgramCounter,
    step_count: u64,
    regs: [u64; Reg::ALL.len()],
}

impl PendingStep {
    fn capture(
        instruction: Instruction,
        pc: polkavm_common::program::ProgramCounter,
        step_count: u64,
        instance: &polkavm::RawInstance,
    ) -> Self {
        let mut regs = [0; Reg::ALL.len()];
        for reg in Reg::ALL {
            regs[reg as usize] = instance.reg(reg);
        }
        Self {
            instruction,
            pc,
            step_count,
            regs,
        }
    }

    fn reg(&self, reg: Reg) -> u64 {
        self.regs[reg as usize]
    }
}

/// The frame change one instruction makes on the shadow call stack.
#[derive(Debug, PartialEq, Eq)]
enum FrameTransition {
    None,
    /// A call into the named function, which starts at `pc` when the
    /// target is code.
    Call {
        name: String,
        pc: Option<u32>,
    },
    /// Returns from this many frames, innermost first.
    Return(usize),
}

/// The call-frame tracking both step loops share: the shadow call stack,
/// driven only by instructions known to have run.
///
/// Each reported step is held (`PendingStep`) until the next interrupt.
/// PolkaVM reports a basic block's first instruction before it charges
/// the block's gas, so `NotEnoughGas` means the held instruction never
/// ran and changes no frame; any other interrupt means it ran (or, for
/// `Trap` and `Segfault`, was attempted and faulted). Registers are
/// captured when the step is reported: they are the instruction's inputs.
struct FrameTracker {
    stack: ShadowCallStack,
    pending: Option<PendingStep>,
}

impl FrameTracker {
    /// Tracking for an entry point whose own frame returns to
    /// `entry_return_address` (the RA the host set).
    fn new(entry_return_address: u32, jump_table: Vec<u32>, unfused_returns: HashSet<u32>) -> Self {
        Self {
            stack: ShadowCallStack {
                frames: vec![Some(entry_return_address)],
                jump_table,
                unfused_returns,
                unfused_link: None,
            },
            pending: None,
        }
    }

    /// A step was reported for `instruction` (when it has one) at `pc`.
    fn report_step(
        &mut self,
        instruction: Option<Instruction>,
        pc: polkavm_common::program::ProgramCounter,
        step_count: u64,
        instance: &polkavm::RawInstance,
    ) {
        self.pending = instruction
            .map(|instruction| PendingStep::capture(instruction, pc, step_count, instance));
    }

    /// `interrupt` came after the held step, with the program counter at
    /// `next_pc`: when its instruction ran, the step and the frame change
    /// it made.
    fn settle(
        &mut self,
        interrupt: &InterruptKind,
        next_pc: Option<polkavm_common::program::ProgramCounter>,
    ) -> Option<(PendingStep, FrameTransition)> {
        let step = self.pending.take()?;
        if matches!(interrupt, InterruptKind::NotEnoughGas) {
            return None;
        }
        // Control reached code only when the interrupt is the next step.
        let landing = next_pc
            .filter(|_| matches!(interrupt, InterruptKind::Step))
            .map(|pc| pc.0);
        let transition = self
            .stack
            .step(&step.instruction, |reg| step.reg(reg), landing);
        Some((step, transition))
    }

    /// A frame entered without a call instruction (see
    /// `ShadowCallStack::enter_without_call`); `ra` is RA on entry.
    fn enter_without_call(&mut self, ra: u32) {
        self.stack.enter_without_call(ra);
    }

    /// Close every open frame, when execution ends; how many there were.
    fn close_all(&mut self) -> usize {
        self.stack.close_all()
    }
}

/// The main tracer struct that captures PolkaVM execution traces.
pub struct PolkaVmTracer {
    writer: Box<dyn TraceWriter + Send>,
    /// PolkaVM register value type id (registered once).
    reg_type_id: Option<codetracer_trace_types::TypeId>,
    /// Type id for the synthetic `args` Sequence emitted per step.
    /// Per the PolkaVM RISC-V ABI, the call-convention argument
    /// registers A0..A5 form a positional argument vector that the
    /// spec wants surfaced as a `ValueRecord::Sequence` rather than
    /// as six independent `Int` register snapshots.  See
    /// `tests/test_recorder_coverage.rs::
    ///  test_memory_decoded_as_sequence_value_record`.
    args_seq_type_id: Option<codetracer_trace_types::TypeId>,
    /// Handler for Ecalli (host function) calls.
    host_handler: Box<dyn HostFunctionHandler>,
    /// Whether the current blob is a Solidity-via-Revive contract.
    is_solidity: bool,
}

impl PolkaVmTracer {
    /// Trace a PolkaVM program and write CodeTracer output files.
    ///
    /// 1. Parses the program blob.
    /// 2. Creates a Module with step tracing enabled.
    /// 3. Runs the step loop, emitting trace events.
    /// 4. Writes a CTFS multi-stream `.ct` bundle plus
    ///    `trace_metadata.json` and `trace_paths.json` to `out_dir`.
    pub fn trace_program(blob_path: &Path, blob_bytes: &[u8], out_dir: &Path) -> Result<()> {
        Self::trace_program_with_debug(blob_path, blob_bytes, out_dir, None)
    }

    /// Trace a PolkaVM program with optional ELF DWARF debug metadata.
    pub fn trace_program_with_debug(
        blob_path: &Path,
        blob_bytes: &[u8],
        out_dir: &Path,
        elf_debug: Option<&ElfDebugInfo>,
    ) -> Result<()> {
        // -- 1. Parse the program blob ---------------------------------------------------
        let blob = ProgramBlob::parse(blob_bytes.to_vec().into())
            .map_err(|e| eyre!("failed to parse program blob: {e}"))?;

        // -- 2. Detect Solidity blobs and build source mapper/variable info ----------------
        let is_solidity = solidity::detect_solidity_blob(&blob);
        if is_solidity {
            eprintln!("Detected Solidity-via-Revive contract blob");
        }

        // When a Solidity blob has debug info, parse the enriched source map.
        // The standard SourceMapper works for both Rust and Solidity blobs since
        // PolkaVM's LineProgram format is compiler-agnostic.
        let _solidity_source_map = if is_solidity {
            solidity::parse_resolc_debug_info(&blob)
        } else {
            None
        };

        let source_mapper = SourceMapper::from_blob(&blob);
        let variable_info = DwarfVariableInfo::from_blob(&blob);

        // Pre-build a `pc -> Instruction` lookup so the step loop can detect
        // in-program subroutine call/return patterns (`load_imm_and_jump` /
        // `jump_indirect`) without re-parsing the bytecode on every step.
        // PolkaVM doesn't expose `Module::blob()` publicly, so we capture the
        // instructions while we still own the parsed `ProgramBlob` here.
        let instruction_at_pc: HashMap<u32, Instruction> = blob
            .instructions()
            .map(|parsed| (parsed.offset.0, parsed.kind))
            .collect();
        let jump_table: Vec<u32> = blob.jump_table().into_iter().map(|pc| pc.0).collect();

        // -- 3. Create engine and module with step tracing -------------------------------
        let engine_config = Config::from_env()
            .map_err(|e| eyre!("failed to parse PolkaVM config from environment: {e}"))?;

        // Dynamic paging stays off, the memory model pallet-revive runs
        // contracts under: an out-of-bounds access is then a `Trap`
        // (reported as `polkavm_segfault` by the Trap arm), never an
        // `InterruptKind::Segfault`.
        let engine = Engine::new(&engine_config)
            .map_err(|e| eyre!("failed to create PolkaVM engine: {e}"))?;

        let mut module_config = ModuleConfig::new();
        module_config.set_step_tracing(true);

        // Optional opt-in gas metering: a thread-local override
        // (set by tests via `set_thread_local_gas_limit`) takes
        // precedence over the `POLKAVM_RECORDER_GAS_LIMIT` env var.
        // When either is set, run with synchronous gas metering
        // primed to the given budget so out-of-gas programs surface
        // the `NotEnoughGas` termination arm of `run_step_loop`.
        // Pre-fix the arm was dead code because the recorder always
        // ran without metering.
        let gas_limit: Option<i64> = THREAD_GAS_LIMIT.with(|cell| cell.get()).or_else(|| {
            std::env::var(GAS_LIMIT_ENV)
                .ok()
                .and_then(|s| s.parse().ok())
        });
        if gas_limit.is_some() {
            module_config.set_gas_metering(Some(GasMeteringKind::Sync));
        }

        let module = Module::from_blob(&engine, &module_config, blob)
            .map_err(|e| eyre!("failed to compile module: {e}"))?;

        // -- 4. Find entry point ---------------------------------------------------------
        // Solidity blobs use `call` (runtime) or `deploy` (constructor) exports;
        // Rust blobs use `main`. A blob detected as Solidity only by the `.sol`
        // paths in its line program may export `main` and neither of those: it
        // runs from `main`.
        let entry_point = if is_solidity {
            module
                .exports()
                .find(|export| export == "call" || export == "deploy")
                .or_else(|| module.exports().find(|export| export == "main"))
                .map(|e| e.program_counter())
                .ok_or_else(|| {
                    eyre!("no 'call', 'deploy' or 'main' export found in Solidity blob")
                })?
        } else {
            module
                .exports()
                .find(|export| export == "main")
                .map(|e| e.program_counter())
                .ok_or_else(|| eyre!("no 'main' export found in program blob"))?
        };

        // -- 5. Create the trace writer (CTFS only) --------------------------------------
        let primary_user_path: Option<PathBuf> = if elf_debug.is_some() {
            source_mapper
                .distinct_paths()
                .find(|p| is_user_source_path(p))
                .map(|p| p.to_path_buf())
        } else {
            None
        };
        let program_str = primary_user_path
            .as_deref()
            .unwrap_or(blob_path)
            .to_string_lossy()
            .into_owned();
        let mut tracer = PolkaVmTracer {
            writer: create_trace_writer(&program_str, &[], CTFS_FORMAT),
            reg_type_id: None,
            args_seq_type_id: None,
            host_handler: Box::new(NoOpHostFunctionHandler),
            is_solidity,
        };

        // -- 6. Initialise output files --------------------------------------------------
        std::fs::create_dir_all(out_dir)
            .with_context(|| format!("cannot create output dir: {}", out_dir.display()))?;

        // CTFS-only writer — events stream lives in `trace.bin`.
        let events_path = out_dir.join("trace.bin");

        TraceWriter::begin_writing_trace_events(&mut *tracer.writer, &events_path)
            .map_err(|e| eyre!("{e}"))?;

        // Opt the canonical CTFS writer into column-aware step encoding
        // *before* the first `register_step` / `start` call.
        // `enable_column_aware_steps` is sticky for the lifetime of the
        // trace and gates the writer's `DeltaColumn` (tag 0x07)
        // emission path plus the `meta.dat` bit 4 flag
        // (`FLAG_HAS_COLUMN_AWARE_STEPS`).  PolkaVM source paths come
        // from the embedded DWARF line program (see `SourceMapper`).
        // When DWARF carries column info we forward it through
        // `register_step_with_column`; when it doesn't, the writer
        // still emits the flag and per-step columns surface as `None`
        // on the read side — exactly the same back-compat contract
        // EVM/Solana/Cairo recorders pin.
        TraceWriter::enable_column_aware_steps(&mut *tracer.writer);

        // M-capability-flags: PolkaVM's source resolution is DWARF-
        // driven, which maps each VM PC to a single statement-start
        // — column breakpoints and column motions are both well-
        // defined.  Advertise both capabilities so the GUI exposes
        // its M6 Alt+click affordance and sub-statement step
        // controls.  Spec: `internal-files.md` §"Column-Aware
        // Capability Flags".
        tracer.writer.enable_column_breakpoints_support();
        tracer.writer.enable_column_motions_support();

        // Register every file a step, a function or a call can name
        // before any of them is mentioned. In a column-aware trace a
        // file's `paths.dat` Layout A table is fixed at its first
        // mention, and a table offered later is not honoured
        // (`internal-files.md` §"`paths.dat` Layout A").
        //
        // * Every DWARF-resolved source path, with its per-line table
        //   (the conventional table when the source is not on this
        //   host).
        // * The blob path, which `start` and every synthesised function
        //   name, and which the DWARF-miss fallback steps on at line
        //   `pc + 1`. The blob is not source, so it gets the
        //   conventional table rather than the newline-split bytes of
        //   the binary.
        let mut registered_paths: HashSet<PathBuf> = HashSet::new();
        for path in source_mapper.distinct_paths() {
            ensure_path_with_line_lengths(&mut *tracer.writer, path, &mut registered_paths);
        }
        register_path_with_table(
            &mut *tracer.writer,
            blob_path,
            &conventional_line_table(),
            &mut registered_paths,
        );

        // -- 7. Start the trace ----------------------------------------------------------
        // ``start`` registers the ``<toplevel>`` function, opens its call frame
        // and emits the entry step — all three, per ``trace-events.md``
        // §"Recorder Integration — Starting a Recording".  Consumers that draw
        // the calltrace (the vscode-extension WDIO smoke tests among them) need
        // that depth-0 frame to be a real event, and it is.  The matching
        // ``register_return`` is emitted in finish_trace.
        let start_path = primary_user_path.as_deref().unwrap_or(blob_path);
        TraceWriter::start(&mut *tracer.writer, start_path, Line(1));

        // Register the "u32/u64" type for register values.
        let reg_type_id = TraceWriter::ensure_type_id(&mut *tracer.writer, TypeKind::Int, "u64");
        tracer.reg_type_id = Some(reg_type_id);

        // Register a Seq type id for the synthetic `args` variable
        // (A0..A5 packed as a Sequence ValueRecord).
        let args_seq_type_id =
            TraceWriter::ensure_type_id(&mut *tracer.writer, TypeKind::Seq, "args");
        tracer.args_seq_type_id = Some(args_seq_type_id);

        // -- 8. Instantiate and run with step tracing ------------------------------------
        let mut instance = module
            .instantiate()
            .map_err(|e| eyre!("failed to instantiate module: {e}"))?;

        instance.prepare_call_typed(entry_point, ());

        // Prime the gas budget if the caller asked for metering.
        if let Some(gas) = gas_limit {
            instance.set_gas(gas);
        }

        if let Some(debug) = elf_debug {
            tracer.run_elf_step_loop(
                &mut instance,
                entry_point,
                debug,
                &source_mapper,
                &instruction_at_pc,
                jump_table,
                blob_path,
                &mut registered_paths,
            )?;
        } else {
            let entry_name: String = module
                .exports()
                .find(|e| e.program_counter() == entry_point)
                .and_then(|e| {
                    core::str::from_utf8(e.symbol().as_bytes())
                        .ok()
                        .map(|s| s.to_string())
                })
                .unwrap_or_else(|| {
                    if is_solidity {
                        "call".to_string()
                    } else {
                        "main".to_string()
                    }
                });
            let entry_fn_id = TraceWriter::ensure_function_id(
                &mut *tracer.writer,
                &entry_name,
                blob_path,
                Line(1),
            );
            TraceWriter::register_call(&mut *tracer.writer, entry_fn_id, vec![]);

            tracer.run_step_loop(
                &mut instance,
                &source_mapper,
                &variable_info,
                &instruction_at_pc,
                jump_table,
                blob_path,
                &mut registered_paths,
            )?;
        }

        // Close the synthetic ``<toplevel>`` Call frame opened above.
        TraceWriter::register_return(&mut *tracer.writer, NONE_VALUE);

        // -- 9. Finish writing -----------------------------------------------------------
        TraceWriter::finish_writing_trace_events(&mut *tracer.writer).map_err(|e| eyre!("{e}"))?;
        tracer
            .writer
            .write_meta_dat("codetracer-polkavm-recorder")
            .map_err(|e| eyre!("{e}"))?;
        tracer.writer.close().map_err(|e| eyre!("{e}"))?;

        Ok(())
    }

    /// Source-level DWARF step loop for ELF-backed PolkaVM programs.
    ///
    /// Emits real Rust function calls/returns (with parameter values and typed
    /// return values), real Rust local variable snapshots read live from
    /// PolkaVM guest memory and registers, and decoded `seal_debug_message`
    /// strings into the Event Log.
    #[allow(clippy::too_many_arguments)]
    fn run_elf_step_loop(
        &mut self,
        instance: &mut polkavm::RawInstance,
        entry_point: polkavm_common::program::ProgramCounter,
        debug: &ElfDebugInfo,
        source_mapper: &SourceMapper,
        instruction_at_pc: &HashMap<u32, Instruction>,
        jump_table: Vec<u32>,
        blob_path: &Path,
        registered_paths: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        struct ActiveFrame {
            func_idx: Option<usize>,
            entry_sp: u64,
            frame_allocated: bool,
            entered_body: bool,
            emitted_call: bool,
            last_values: HashMap<String, Vec<u8>>,
            last_line: Option<(PathBuf, u32, Option<u32>)>,
        }

        let mut type_cache: HashMap<String, codetracer_trace_types::TypeId> = HashMap::new();
        let mut frames: Vec<ActiveFrame> = Vec::new();
        let mut step_count: u64 = 0;

        let is_user_func = |func_idx: usize| -> bool {
            let name = debug.functions[func_idx].name.as_str();
            if matches!(name, "trampoline" | "call_import" | "seal_debug_message") {
                return false;
            }
            debug
                .function_decl_path(func_idx)
                .as_deref()
                .is_some_and(is_user_source_path)
        };

        // Helper to emit changed/newly-visible DWARF locals for the top user frame.
        let flush_frame_locals =
            |writer: &mut dyn TraceWriter,
             type_cache: &mut HashMap<String, codetracer_trace_types::TypeId>,
             frame: &mut ActiveFrame,
             instance: &mut polkavm::RawInstance,
             sec: u32,
             off: u64,
             line: u32,
             inclusive: bool,
             force_all: bool| {
                let Some(fidx) = frame.func_idx else { return };
                if !frame.emitted_call || !frame.entered_body {
                    return;
                }
                // Once the epilogue restores SP back to entry_sp, stack locals are invalid.
                if frame.frame_allocated && instance.reg(Reg::SP) == frame.entry_sp {
                    return;
                }
                let func = &debug.functions[fidx];
                for var in &func.variables {
                    if !ElfDebugInfo::is_var_in_scope(var, sec, off, line, inclusive) {
                        continue;
                    }
                    let Some(bytes) =
                        ElfDebugInfo::read_variable_bytes(func, var, instance, frame.entry_sp)
                    else {
                        continue;
                    };
                    let changed = force_all
                        || frame
                            .last_values
                            .get(&var.name)
                            .is_none_or(|prev| prev != &bytes);
                    if !changed {
                        continue;
                    }
                    if let Some(val) = decode_value(&var.ty, &bytes, writer, type_cache) {
                        TraceWriter::register_variable_with_full_value(writer, &var.name, val);
                        frame.last_values.insert(var.name.clone(), bytes);
                    }
                }
            };

        // Initialise entry frame.
        let entry_func_idx = debug.function_at_pc(entry_point.0);
        let entry_is_user = entry_func_idx.is_some_and(is_user_func);
        let entry_sp = instance.reg(Reg::SP);
        if entry_is_user {
            let fidx = entry_func_idx.unwrap();
            let func = &debug.functions[fidx];
            let decl_path = debug
                .function_decl_path(fidx)
                .unwrap_or_else(|| blob_path.to_path_buf());
            ensure_path_with_line_lengths(&mut *self.writer, &decl_path, registered_paths);
            let fn_id = TraceWriter::ensure_function_id(
                &mut *self.writer,
                &func.name,
                &decl_path,
                Line(func.decl_line as i64),
            );
            TraceWriter::register_call(&mut *self.writer, fn_id, vec![]);
        }
        frames.push(ActiveFrame {
            func_idx: entry_func_idx,
            entry_sp,
            frame_allocated: false,
            entered_body: false,
            emitted_call: entry_is_user,
            last_values: HashMap::new(),
            last_line: None,
        });

        let arg_regs = [Reg::A0, Reg::A1, Reg::A2, Reg::A3, Reg::A4, Reg::A5];
        // The shadow call stack the bytecode loop uses too, so both follow
        // the same calls and returns (see `FrameTracker`). Its frames
        // pair one-to-one with `frames`.
        let mut tracker = FrameTracker::new(
            instance.reg(Reg::RA) as u32,
            jump_table,
            unfused_call_returns(instruction_at_pc),
        );

        loop {
            let interrupt = instance
                .run()
                .map_err(|e| eyre!("PolkaVM execution error: {e}"))?;

            // The frame change and the error events of the step before, if
            // its instruction ran. The registers and memory read here are
            // those after it ran: a call or return changes only RA and the
            // PC, so the arguments, the return value and the stack are as
            // they were.
            if let Some((step, transition)) = tracker.settle(&interrupt, instance.program_counter())
            {
                let elf_loc = debug.source_at_pc(step.pc.0);
                match transition {
                    FrameTransition::Call { pc: target, .. } => {
                        // Flush any locals updated right before the call.
                        if let (Some(frame), Some((sec, off))) = (frames.last_mut(), elf_loc)
                            && let Some((_, pl, _)) = frame.last_line.as_ref()
                        {
                            let pl = *pl;
                            flush_frame_locals(
                                &mut *self.writer,
                                &mut type_cache,
                                frame,
                                instance,
                                sec,
                                off,
                                pl,
                                true,
                                false,
                            );
                        }

                        let callee_idx = target.and_then(|pc| debug.function_at_pc(pc));
                        let callee_is_user = callee_idx.is_some_and(is_user_func);
                        if callee_is_user {
                            let fidx = callee_idx.unwrap();
                            let func = &debug.functions[fidx];
                            let decl_path = debug
                                .function_decl_path(fidx)
                                .unwrap_or_else(|| blob_path.to_path_buf());
                            ensure_path_with_line_lengths(
                                &mut *self.writer,
                                &decl_path,
                                registered_paths,
                            );

                            // Stage real Rust parameter arguments from A0..A5 before Call.
                            let mut reg_idx = 0usize;
                            for param in func.variables.iter().filter(|v| v.is_parameter) {
                                let sz = type_byte_size(&param.ty) as usize;
                                if sz == 0 || sz > 4 || reg_idx >= arg_regs.len() {
                                    reg_idx += sz.div_ceil(4).max(1);
                                    continue;
                                }
                                let raw = instance.reg(arg_regs[reg_idx]) as u32;
                                let bytes = raw.to_le_bytes();
                                if let Some(val) = decode_value(
                                    &param.ty,
                                    &bytes[..sz],
                                    &mut *self.writer,
                                    &mut type_cache,
                                ) {
                                    let _ = TraceWriter::arg(&mut *self.writer, &param.name, val);
                                }
                                reg_idx += 1;
                            }

                            let callee_fn_id = TraceWriter::ensure_function_id(
                                &mut *self.writer,
                                &func.name,
                                &decl_path,
                                Line(func.decl_line as i64),
                            );
                            TraceWriter::register_call(&mut *self.writer, callee_fn_id, vec![]);
                        }
                        frames.push(ActiveFrame {
                            func_idx: callee_idx,
                            entry_sp: instance.reg(Reg::SP),
                            frame_allocated: false,
                            entered_body: false,
                            emitted_call: callee_is_user,
                            last_values: HashMap::new(),
                            last_line: None,
                        });
                    }
                    FrameTransition::Return(closed) => {
                        for _ in 0..closed {
                            if let Some(mut popped) = frames.pop()
                                && popped.emitted_call
                            {
                                if let (Some((sec, off)), Some((_, pl, _))) =
                                    (elf_loc, popped.last_line.as_ref())
                                {
                                    let pl = *pl;
                                    flush_frame_locals(
                                        &mut *self.writer,
                                        &mut type_cache,
                                        &mut popped,
                                        instance,
                                        sec,
                                        off,
                                        pl,
                                        true,
                                        false,
                                    );
                                }
                                let ret_val = popped
                                    .func_idx
                                    .and_then(|fidx| {
                                        debug.decode_return_value(
                                            fidx,
                                            instance,
                                            &mut *self.writer,
                                            &mut type_cache,
                                        )
                                    })
                                    .unwrap_or(NONE_VALUE);
                                TraceWriter::register_return(&mut *self.writer, ret_val);
                            }
                        }
                    }
                    FrameTransition::None => {}
                }
                let trapped = matches!(interrupt, InterruptKind::Trap | InterruptKind::Segfault(_));
                self.emit_step_errors(&step, trapped);
            }

            match interrupt {
                InterruptKind::Step => {
                    step_count += 1;
                    let pc = match instance.program_counter() {
                        Some(pc) => pc,
                        None => continue,
                    };

                    // Resolve current ELF source location & DWARF function.
                    let source_loc = source_mapper.resolve_with_column(pc);
                    let elf_loc = debug.source_at_pc(pc.0);
                    let pc_func_idx = debug.function_at_pc(pc.0);

                    // If we entered a user function via a non-call jump (e.g. tail call from
                    // polkavm_derive export trampoline into `main`), open its Call frame cleanly.
                    if let Some(fidx) = pc_func_idx
                        && is_user_func(fidx)
                        && frames.last().is_none_or(|f| f.func_idx != Some(fidx))
                    {
                        let already_in_stack = frames.iter().any(|f| f.func_idx == Some(fidx));
                        if !already_in_stack {
                            let func = &debug.functions[fidx];
                            let decl_path = debug
                                .function_decl_path(fidx)
                                .unwrap_or_else(|| blob_path.to_path_buf());
                            ensure_path_with_line_lengths(
                                &mut *self.writer,
                                &decl_path,
                                registered_paths,
                            );
                            let fn_id = TraceWriter::ensure_function_id(
                                &mut *self.writer,
                                &func.name,
                                &decl_path,
                                Line(func.decl_line as i64),
                            );
                            TraceWriter::register_call(&mut *self.writer, fn_id, vec![]);
                            tracker.enter_without_call(instance.reg(Reg::RA) as u32);
                            frames.push(ActiveFrame {
                                func_idx: Some(fidx),
                                entry_sp: instance.reg(Reg::SP),
                                frame_allocated: false,
                                entered_body: false,
                                emitted_call: true,
                                last_values: HashMap::new(),
                                last_line: None,
                            });
                        }
                    }

                    // Emit step and local variables when executing user source code.
                    if let (Some((source_path, line, column)), Some((sec, off))) =
                        (source_loc, elf_loc)
                        && is_user_source_path(source_path)
                        && let Some(frame) = frames.last_mut()
                        && frame.emitted_call
                        && let Some(fidx) = frame.func_idx
                        && pc_func_idx == Some(fidx)
                    {
                        if instance.reg(Reg::SP) != frame.entry_sp {
                            frame.frame_allocated = true;
                        }
                        let func = &debug.functions[fidx];
                        // Ignore compiler-attributed bounds-check bounces back to fn header line.
                        let is_header_bounce = frame.entered_body && line <= func.decl_line;
                        let now_in_body = !is_header_bounce
                            && (frame.entered_body
                                || line > func.decl_line
                                || (frame.frame_allocated && line >= func.decl_line));
                        if now_in_body {
                            frame.entered_body = true;

                            let current_loc = (source_path.to_path_buf(), line, column);
                            if frame.last_line.as_ref() != Some(&current_loc) {
                                // Only flush `inclusive = true` (vars declared on prev_l) when
                                // advancing to a DIFFERENT source line so multi-column steps on
                                // the same line never flash uninitialized stack slots.
                                let line_changed = frame
                                    .last_line
                                    .as_ref()
                                    .is_some_and(|(pp, pl, _)| pp != source_path || *pl != line);
                                if line_changed
                                    && let Some((_, prev_l, _)) = frame.last_line.as_ref()
                                {
                                    let pl = *prev_l;
                                    flush_frame_locals(
                                        &mut *self.writer,
                                        &mut type_cache,
                                        frame,
                                        instance,
                                        sec,
                                        off,
                                        pl,
                                        true,
                                        false,
                                    );
                                }
                                ensure_path_with_line_lengths(
                                    &mut *self.writer,
                                    source_path,
                                    registered_paths,
                                );
                                TraceWriter::register_step_with_column(
                                    &mut *self.writer,
                                    source_path,
                                    Line(line as i64),
                                    column.map(|c| Line(c as i64)),
                                );
                                frame.last_line = Some(current_loc);
                                // Emit all currently-initialized locals (params + `decl_line < line`)
                                // on every step so the Variables pane & Value Origin badges are
                                // always populated at every stop (including inside loop scrubbing).
                                flush_frame_locals(
                                    &mut *self.writer,
                                    &mut type_cache,
                                    frame,
                                    instance,
                                    sec,
                                    off,
                                    line,
                                    false,
                                    true,
                                );
                            }
                        }
                    }

                    // Hold this step's frame change until the next interrupt
                    // shows its instruction ran.
                    tracker.report_step(
                        instruction_at_pc.get(&pc.0).copied(),
                        pc,
                        step_count,
                        instance,
                    );
                }
                InterruptKind::Finished => {
                    // Close any remaining user frames cleanly with their return value.
                    while let Some(popped) = frames.pop() {
                        if popped.emitted_call {
                            let ret_val = popped
                                .func_idx
                                .and_then(|fidx| {
                                    debug.decode_return_value(
                                        fidx,
                                        instance,
                                        &mut *self.writer,
                                        &mut type_cache,
                                    )
                                })
                                .unwrap_or(NONE_VALUE);
                            TraceWriter::register_return(&mut *self.writer, ret_val);
                        }
                    }
                    eprintln!("Execution finished after {} steps", step_count);
                    let result = instance.reg(Reg::A0);
                    eprintln!("Return value (A0): {}", result);
                    break;
                }
                InterruptKind::Ecalli(index) => {
                    let seal_name = host_functions::ecalli_display_name(index);
                    let display_name = if self.is_solidity {
                        solidity::solidity_ecalli_display_name(&seal_name)
                    } else {
                        seal_name.clone()
                    };
                    eprintln!(
                        "Host function {}({}) at step {} (pc: {:?})",
                        display_name,
                        index,
                        step_count,
                        instance.program_counter()
                    );

                    if index == 28 {
                        let msg =
                            read_guest_utf8(instance, instance.reg(Reg::A0), instance.reg(Reg::A1))
                                .unwrap_or_else(|| {
                                    format!(
                                        "msg_ptr={:#x} msg_len={}",
                                        instance.reg(Reg::A0),
                                        instance.reg(Reg::A1),
                                    )
                                });
                        TraceWriter::register_special_event(
                            &mut *self.writer,
                            EventLogKind::Write,
                            "seal_debug_message",
                            &msg,
                        );
                    } else {
                        let reg_type_id = self.reg_type_id.unwrap();
                        for (idx, reg) in arg_regs.iter().enumerate() {
                            let value = ValueRecord::Int {
                                i: instance.reg(*reg) as i64,
                                type_id: reg_type_id,
                            };
                            let _ = TraceWriter::arg(&mut *self.writer, &format!("a{idx}"), value);
                        }
                        let fn_id = TraceWriter::ensure_function_id(
                            &mut *self.writer,
                            &display_name,
                            blob_path,
                            Line(0),
                        );
                        TraceWriter::register_call(&mut *self.writer, fn_id, vec![]);
                        TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
                    }

                    let handled = self.host_handler.handle_ecalli(index, instance);
                    if !handled {
                        TraceWriter::register_special_event(
                            &mut *self.writer,
                            EventLogKind::Error,
                            "unhandled_host_function",
                            &format!("name={display_name} index={index}"),
                        );
                        // Close the frames still open, as the Trap, Segfault and
                        // NotEnoughGas arms do.
                        while let Some(popped) = frames.pop() {
                            if popped.emitted_call {
                                TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
                            }
                        }
                        break;
                    }
                }
                InterruptKind::Trap => {
                    // The bytecode loop's event: `polkavm_segfault` for an
                    // out-of-bounds access, `polkavm_trap` otherwise.
                    self.emit_trap_event(
                        step_count,
                        instance.program_counter(),
                        instruction_at_pc,
                        instance,
                    );
                    while let Some(popped) = frames.pop() {
                        if popped.emitted_call {
                            TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
                        }
                    }
                    break;
                }
                InterruptKind::Segfault(segfault) => {
                    // Reachable only with dynamic paging (see
                    // `emit_segfault_event`).
                    self.emit_segfault_event(step_count, instance.program_counter(), &segfault);
                    while let Some(popped) = frames.pop() {
                        if popped.emitted_call {
                            TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
                        }
                    }
                    break;
                }
                InterruptKind::NotEnoughGas => {
                    TraceWriter::register_special_event(
                        &mut *self.writer,
                        EventLogKind::Error,
                        "polkavm_out_of_gas",
                        &format!("step={step_count}"),
                    );
                    while let Some(popped) = frames.pop() {
                        if popped.emitted_call {
                            TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
                        }
                    }
                    break;
                }
            }
        }

        Ok(())
    }

    /// Run the step loop, processing each instruction and emitting trace events.
    #[allow(clippy::too_many_arguments)]
    fn run_step_loop(
        &mut self,
        instance: &mut polkavm::RawInstance,
        source_mapper: &SourceMapper,
        variable_info: &DwarfVariableInfo,
        instruction_at_pc: &HashMap<u32, Instruction>,
        jump_table: Vec<u32>,
        blob_path: &Path,
        registered_paths: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        let reg_type_id = self.reg_type_id.unwrap();
        let args_seq_type_id = self.args_seq_type_id.unwrap();
        let mut step_count: u64 = 0;
        let mut prev_line: Option<(PathBuf, u32, Option<u32>)> = None;
        // The entry point's own frame (the `register_call` emitted by the
        // caller) returns to the address the host put in RA.
        let mut frames = FrameTracker::new(
            instance.reg(Reg::RA) as u32,
            jump_table,
            unfused_call_returns(instruction_at_pc),
        );

        loop {
            let interrupt = instance
                .run()
                .map_err(|e| eyre!("PolkaVM execution error: {e}"))?;

            // The effects of the step before, if its instruction ran.
            if let Some((step, transition)) = frames.settle(&interrupt, instance.program_counter())
            {
                let trapped = matches!(interrupt, InterruptKind::Trap | InterruptKind::Segfault(_));
                self.apply_step_effects(&step, transition, trapped, blob_path);
            }

            match interrupt {
                InterruptKind::Step => {
                    step_count += 1;

                    // Get current program counter.
                    let pc = match instance.program_counter() {
                        Some(pc) => pc,
                        None => continue,
                    };

                    // Try to resolve source location (path, line, column)
                    // from the embedded DWARF.  When DWARF is absent we
                    // synthesize a fallback location pointed at the blob
                    // path with pc-derived line numbers; columns are
                    // unknown in that case so we pass `None` — the
                    // column-aware writer still emits the trace-level
                    // FlagHasColumnAwareSteps and the step lands at
                    // column 0 (no DeltaColumn entry) per the M14
                    // back-compat contract.
                    let (source_path, line, column) = source_mapper
                        .resolve_with_column(pc)
                        .unwrap_or((blob_path, pc.0 + 1, None));

                    // Emit step on (path, line, column) transitions so
                    // multi-statement source lines surface as distinct
                    // column-aware steps.  Same-(path, line, column)
                    // re-entries are deduplicated — matching the EVM
                    // recorder's behaviour at recorder.rs:691.
                    let current_loc = (source_path.to_path_buf(), line, column);
                    if prev_line.as_ref() != Some(&current_loc) {
                        // Every path the mapper or the fallback can
                        // produce was registered before `start`; this
                        // keeps the step from being a file's first
                        // mention should one ever be missed.
                        ensure_path_with_line_lengths(
                            &mut *self.writer,
                            source_path,
                            registered_paths,
                        );
                        TraceWriter::register_step_with_column(
                            &mut *self.writer,
                            source_path,
                            Line(line as i64),
                            column.map(|c| Line(c as i64)),
                        );
                        prev_line = Some(current_loc);
                    }

                    // Emit register values as variables, using resolved
                    // names when debug info is available.
                    self.emit_register_values(
                        instance,
                        reg_type_id,
                        args_seq_type_id,
                        pc,
                        variable_info,
                    );

                    // Detect in-program subroutine call / return patterns
                    // and synthesise Call / Return trace events for them,
                    // against the shadow call stack (see `ShadowCallStack`):
                    //
                    //   * `load_imm_and_jump(RA, ret, callee)` and
                    //     `load_imm_and_jump_indirect(RA, base, ret, off)`
                    //     link `ret` into RA and jump: a call returning
                    //     to `ret`.
                    //   * a call polkavm-linker left un-fused links `ret`
                    //     with `load_imm(RA, ret)`, and the last
                    //     instruction of its block enters the callee: the
                    //     same call, opened when that instruction runs
                    //     (see `ShadowCallStack::unfused_call`).
                    //   * a `jump_indirect(RA, _)` whose target is the
                    //     return address of an open frame returns from
                    //     that frame (and from any frames above it).
                    //   * any other `jump_indirect(RA, _)` jumps to an
                    //     address the program computed into RA: computed
                    //     dispatch, a call. Other indirect jumps (jump
                    //     tables, computed goto) stay plain steps.
                    //
                    // Step tracing fires *before* the instruction at PC
                    // executes, so the registers captured here are the
                    // instruction's inputs. The Call / Return and error
                    // events hold only if the instruction runs, so they
                    // are applied when the next interrupt shows it did
                    // (see `PendingStep`): after this step's variables and
                    // before the next step, which lands in the callee or
                    // back in the caller.
                    frames.report_step(
                        instruction_at_pc.get(&pc.0).copied(),
                        pc,
                        step_count,
                        instance,
                    );
                }
                InterruptKind::Finished => {
                    // The entry point's frame closed when it jumped back
                    // to the host; frames still open close below.
                    eprintln!("Execution finished after {} steps", step_count);

                    // Capture return value from A0.
                    let result = instance.reg(Reg::A0);
                    eprintln!("Return value (A0): {}", result);
                    break;
                }
                InterruptKind::Trap => {
                    eprintln!(
                        "Trap at step {} (pc: {:?})",
                        step_count,
                        instance.program_counter()
                    );

                    // An out-of-bounds access is reported as
                    // `polkavm_segfault`, any other trap as `polkavm_trap`
                    // (see `emit_trap_event`). The sbrk out-of-bounds
                    // coverage fixtures pin this behaviour.
                    self.emit_trap_event(
                        step_count,
                        instance.program_counter(),
                        instruction_at_pc,
                        instance,
                    );
                    break;
                }
                InterruptKind::Ecalli(index) => {
                    let seal_name = host_functions::ecalli_display_name(index);
                    let display_name = if self.is_solidity {
                        solidity::solidity_ecalli_display_name(&seal_name)
                    } else {
                        seal_name.clone()
                    };
                    eprintln!(
                        "Host function {}({}) at step {} (pc: {:?})",
                        display_name,
                        index,
                        step_count,
                        instance.program_counter()
                    );

                    // Stage the calling-convention argument registers (A0-A5)
                    // as canonical call args before `register_call`.  The
                    // `arg()` helper both (a) registers the value as a
                    // step-local variable so it shows in `ct/load-locals`
                    // and (b) appends it to the writer's pending-args buffer
                    // so the next `register_call` attaches them to the
                    // CallRecord.args slice (rendered in the calltrace pane).
                    //
                    // Pre-fix the recorder always passed `vec![]` here,
                    // which is exactly the gap section 5.6 audit (c) calls
                    // out: cross-contract host calls had no symbolic args.
                    // For ecalli the calling convention is fixed (A0..A5
                    // hold the SCALE-encoded host-function argument
                    // pointers / lengths) so we can stage them eagerly
                    // without per-host-function decoding.
                    let arg_regs = [Reg::A0, Reg::A1, Reg::A2, Reg::A3, Reg::A4, Reg::A5];
                    for (idx, reg) in arg_regs.iter().enumerate() {
                        let value = ValueRecord::Int {
                            i: instance.reg(*reg) as i64,
                            type_id: reg_type_id,
                        };
                        let _ = TraceWriter::arg(&mut *self.writer, &format!("a{idx}"), value);
                    }

                    // Emit a Call event for the host function.
                    let fn_id = TraceWriter::ensure_function_id(
                        &mut *self.writer,
                        &display_name,
                        blob_path,
                        Line(0),
                    );
                    TraceWriter::register_call(&mut *self.writer, fn_id, vec![]);

                    // Mirror observable host-side side effects onto the
                    // structured event-log stream so the frontend's Event
                    // Log panel surfaces them outside the calltrace.  Same
                    // pattern as EVM 1.39 LOG-opcode routing, Cairo 1.50
                    // StarknetEvent routing, and Fuel 1.53 Receipt
                    // routing.  PolkaVM has no native stdout/stderr —
                    // host functions are the only output channel — so:
                    //
                    //   * `seal_debug_message` (28) -> EventLogKind::Write
                    //     (the closest analogue to a stdout print; the
                    //     pallet-revive runtime treats it as a debug
                    //     buffer that surfaces in node logs).
                    //   * `seal_deposit_event` (4) -> EventLogKind::EvmEvent
                    //     (ink! contracts emit Substrate events through
                    //     this host fn; semantically equivalent to EVM
                    //     LOG opcodes).
                    //   * `seal_terminate` (9) -> EventLogKind::TraceLogEvent
                    //     (informational; signals contract self-destruct).
                    //
                    // We capture only the calling-convention argument
                    // registers in the content slot — full memory
                    // introspection (e.g. reading the data buffer at
                    // A0 for A1 bytes) is the next-step open work flagged
                    // in the audit memo.  The metadata slot carries the
                    // host-function name so the frontend can group events.
                    match index {
                        4 => {
                            // seal_deposit_event(topics_ptr, topics_len,
                            //                    data_ptr, data_len)
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::EvmEvent,
                                "ink_deposit_event",
                                &format!(
                                    "topics_ptr={:#x} topics_len={} data_ptr={:#x} data_len={}",
                                    instance.reg(Reg::A0),
                                    instance.reg(Reg::A1),
                                    instance.reg(Reg::A2),
                                    instance.reg(Reg::A3),
                                ),
                            );
                        }
                        5 => {
                            // seal_get_storage(key_ptr, key_len,
                            //                  out_ptr, out_len_ptr)
                            //
                            // Surface the pallet-revive storage read on the
                            // structured trace-log stream so the frontend
                            // can show contract-storage operations
                            // distinctly from generic host calls and
                            // EVM events.  The argument-register snapshot
                            // travels through the per-step `args` Sequence
                            // (see `emit_register_values`).
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::TraceLogEvent,
                                "seal_get_storage",
                                &format!(
                                    "key_ptr={:#x} key_len={} out_ptr={:#x} out_len_ptr={:#x}",
                                    instance.reg(Reg::A0),
                                    instance.reg(Reg::A1),
                                    instance.reg(Reg::A2),
                                    instance.reg(Reg::A3),
                                ),
                            );
                        }
                        6 => {
                            // seal_set_storage(key_ptr, key_len,
                            //                  value_ptr, value_len)
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::TraceLogEvent,
                                "seal_set_storage",
                                &format!(
                                    "key_ptr={:#x} key_len={} value_ptr={:#x} value_len={}",
                                    instance.reg(Reg::A0),
                                    instance.reg(Reg::A1),
                                    instance.reg(Reg::A2),
                                    instance.reg(Reg::A3),
                                ),
                            );
                        }
                        7 => {
                            // seal_call(dest_ptr, value_ptr, gas_limit,
                            //           input_ptr, input_len,
                            //           output_ptr_or_len_ptr)
                            //
                            // Cross-contract invocation.  The pallet-revive
                            // host function takes the destination address
                            // pointer (A0), the value pointer (A1), the
                            // gas-limit immediate (A2), and the input
                            // calldata buffer (A3=ptr, A4=len), with
                            // A5 carrying the output buffer pointer.
                            // Surface this on the structured trace-log
                            // stream so the frontend can show
                            // cross-contract calls distinctly from generic
                            // host calls (mirrors EVM CALL routing).
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::TraceLogEvent,
                                "seal_call",
                                &format!(
                                    "dest_ptr={:#x} value_ptr={:#x} gas_limit={} \
                                     input_ptr={:#x} input_len={} output_ptr={:#x}",
                                    instance.reg(Reg::A0),
                                    instance.reg(Reg::A1),
                                    instance.reg(Reg::A2),
                                    instance.reg(Reg::A3),
                                    instance.reg(Reg::A4),
                                    instance.reg(Reg::A5),
                                ),
                            );
                        }
                        9 => {
                            // seal_terminate(beneficiary_ptr)
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::TraceLogEvent,
                                "ink_terminate",
                                &format!("beneficiary_ptr={:#x}", instance.reg(Reg::A0)),
                            );
                        }
                        18..=21 => {
                            // seal_hash_sha2_256 (18), seal_hash_keccak_256
                            // (19), seal_hash_blake2_256 (20) and
                            // seal_hash_blake2_128 (21) share one ABI:
                            // (input_ptr, input_len, output_ptr).
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::TraceLogEvent,
                                &seal_name,
                                &format!(
                                    "input_ptr={:#x} input_len={} output_ptr={:#x}",
                                    instance.reg(Reg::A0),
                                    instance.reg(Reg::A1),
                                    instance.reg(Reg::A2),
                                ),
                            );
                        }
                        28 => {
                            // seal_debug_message(msg_ptr, msg_len)
                            let msg = read_guest_utf8(
                                instance,
                                instance.reg(Reg::A0),
                                instance.reg(Reg::A1),
                            )
                            .unwrap_or_else(|| {
                                format!(
                                    "msg_ptr={:#x} msg_len={}",
                                    instance.reg(Reg::A0),
                                    instance.reg(Reg::A1),
                                )
                            });
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::Write,
                                "seal_debug_message",
                                &msg,
                            );
                        }
                        _ => {}
                    }

                    // Let the host function handler decide whether to continue.
                    let handled = self.host_handler.handle_ecalli(index, instance);

                    // Emit a Return event after the host function.
                    TraceWriter::register_return(&mut *self.writer, NONE_VALUE);

                    if !handled {
                        eprintln!(
                            "Unhandled host function {}({}) — halting execution",
                            display_name, index
                        );
                        TraceWriter::register_special_event(
                            &mut *self.writer,
                            EventLogKind::Error,
                            "unhandled_host_function",
                            &format!("name={display_name} index={index}"),
                        );
                        break;
                    }
                }
                InterruptKind::Segfault(segfault) => {
                    eprintln!(
                        "Segfault at step {} (pc: {:?}) page_address={:#x} \
                         page_size={} write_protected={}",
                        step_count,
                        instance.program_counter(),
                        segfault.page_address,
                        segfault.page_size,
                        segfault.is_write_protected,
                    );
                    // Route the trap onto the structured error channel so
                    // the frontend surfaces it as a runtime failure rather
                    // than dropping it silently (mirrors Cairo 1.50
                    // CairoPanic and Fuel 1.53 Panic/Revert routing).
                    self.emit_segfault_event(step_count, instance.program_counter(), &segfault);
                    break;
                }
                InterruptKind::NotEnoughGas => {
                    eprintln!("Out of gas at step {}", step_count);
                    TraceWriter::register_special_event(
                        &mut *self.writer,
                        EventLogKind::Error,
                        "polkavm_out_of_gas",
                        &format!("step={step_count}"),
                    );
                    break;
                }
            }
        }

        // However execution ended, every frame still open on the shadow
        // call stack (the entry point's included, when it did not return
        // to the host) gets exactly one Return, so the trace's calls and
        // returns balance and a trap closes every frame it unwound.
        for _ in 0..frames.close_all() {
            TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
        }

        Ok(())
    }

    /// Apply the trace effects of a step whose instruction ran: its
    /// frame change (`transition`), and its error events
    /// (`emit_step_errors`). `trapped` says the instruction faulted (the
    /// interrupt after it was a `Trap` or `Segfault`), so execution did
    /// not continue past it.
    fn apply_step_effects(
        &mut self,
        step: &PendingStep,
        transition: FrameTransition,
        trapped: bool,
        blob_path: &Path,
    ) {
        match transition {
            FrameTransition::Call { name, .. } => {
                let callee_fn_id =
                    TraceWriter::ensure_function_id(&mut *self.writer, &name, blob_path, Line(0));
                TraceWriter::register_call(&mut *self.writer, callee_fn_id, vec![]);
            }
            FrameTransition::Return(closed) => {
                for _ in 0..closed {
                    TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
                }
            }
            FrameTransition::None => {}
        }
        self.emit_step_errors(step, trapped);
    }

    /// The error events of a step whose instruction ran, as
    /// `FrameTracker::settle` hands it over, so an instruction that never
    /// ran (`NotEnoughGas`) raises none: a division by zero and a
    /// misaligned access. Both step loops raise them here. `trapped` says
    /// the instruction faulted (the interrupt after it was a `Trap` or
    /// `Segfault`), so execution did not continue past it.
    fn emit_step_errors(&mut self, step: &PendingStep, trapped: bool) {
        // Divide-by-zero detection.
        //
        // PolkaVM follows RISC-V's M extension, which defines division by
        // zero: the quotient is all ones (u32::MAX / -1 at 32 bits) and
        // the remainder is the dividend. Nothing traps, but in compiled
        // code it is almost always a bug, so the trace raises a
        // `polkavm_divide_by_zero` Error event (from the divisor before
        // the instruction runs) saying execution continued, with the
        // defined result at the operation's width. A 32-bit division
        // reads only the low 32 bits of its operands, so its divisor is
        // zero when those are.
        if let Some((dividend, divisor, remainder, wide)) = division_operands(step.instruction)
            && step.reg(divisor) & operand_mask(wide) == 0
        {
            let mask = operand_mask(wide);
            let result = if remainder {
                step.reg(dividend) & mask
            } else {
                mask
            };
            TraceWriter::register_special_event(
                &mut *self.writer,
                EventLogKind::Error,
                "polkavm_divide_by_zero",
                &format!(
                    "step={} pc={:?} divisor_reg={:?} trapped=false result={result:#x}",
                    step.step_count,
                    Some(step.pc),
                    divisor,
                ),
            );
        }

        // Misaligned-access detection.
        //
        // PolkaVM permits unaligned memory access (it does
        // NOT enforce alignment), but the trace surfaces a
        // load or store at an address that is not a
        // multiple of its width as a distinct
        // `polkavm_misaligned_access` EventLogKind::Error
        // event. Execution continues — PolkaVM performs the
        // unaligned access transparently — unless the access
        // also faulted (`trapped`), which the fault's own
        // event then reports at the same step.
        if let Some((op_name, addr, size)) =
            describe_memory_access(step.instruction, |reg| step.reg(reg))
            && size > 1
            && addr & (size - 1) != 0
        {
            TraceWriter::register_special_event(
                &mut *self.writer,
                EventLogKind::Error,
                "polkavm_misaligned_access",
                &format!(
                    "step={} op={op_name} addr={addr:#x} size={size} trapped={trapped}",
                    step.step_count
                ),
            );
        }
    }

    /// The error event of a `Trap` at `trap_pc`, `step_count` steps in,
    /// for both step loops.
    ///
    /// When the trapping instruction is a memory load or store, the trap
    /// was an out-of-bounds access: PolkaVM reports one as a `Trap` when
    /// dynamic paging is off, as the recorder runs (see
    /// `trace_program_with_debug`). It gets a `polkavm_segfault` event
    /// with the access's operation, effective address and size (`op=`,
    /// `address=`, `access_size=`; the registers are the instruction's
    /// inputs, as it did not complete). A Trap does not say whether the
    /// page was write-protected, so the event makes no claim about it.
    /// Any other trap (a `trap` instruction, an invalid opcode) gets a
    /// `polkavm_trap` event.
    fn emit_trap_event(
        &mut self,
        step_count: u64,
        trap_pc: Option<polkavm_common::program::ProgramCounter>,
        instruction_at_pc: &HashMap<u32, Instruction>,
        instance: &polkavm::RawInstance,
    ) {
        let memory_access = trap_pc
            .and_then(|pc| instruction_at_pc.get(&pc.0))
            .and_then(|instr| describe_memory_access(*instr, |reg| instance.reg(reg)));
        match memory_access {
            Some((op_name, effective_addr, access_size)) => {
                TraceWriter::register_special_event(
                    &mut *self.writer,
                    EventLogKind::Error,
                    "polkavm_segfault",
                    &format!(
                        "step={step_count} pc={trap_pc:?} op={op_name} \
                         address={effective_addr:#x} access_size={access_size}"
                    ),
                );
            }
            None => {
                TraceWriter::register_special_event(
                    &mut *self.writer,
                    EventLogKind::Error,
                    "polkavm_trap",
                    &format!("step={step_count} pc={trap_pc:?}"),
                );
            }
        }
    }

    /// The error event of an `InterruptKind::Segfault`, `step_count`
    /// steps in, for both step loops: the page PolkaVM reports. Reachable
    /// only with dynamic paging, which the recorder leaves off, as
    /// pallet-revive does: under static paging an out-of-bounds access is
    /// a `Trap` (`emit_trap_event`).
    fn emit_segfault_event(
        &mut self,
        step_count: u64,
        pc: Option<polkavm_common::program::ProgramCounter>,
        segfault: &polkavm::Segfault,
    ) {
        TraceWriter::register_special_event(
            &mut *self.writer,
            EventLogKind::Error,
            "polkavm_segfault",
            &format!(
                "step={step_count} pc={pc:?} page_address={:#x} page_size={} \
                 write_protected={}",
                segfault.page_address, segfault.page_size, segfault.is_write_protected,
            ),
        );
    }

    /// Emit the current register values as trace variables.
    ///
    /// When `variable_info` provides resolved names for registers at the
    /// current PC (e.g., "arg0" instead of "A0"), those names are used.
    /// Otherwise, raw register names are emitted as fallback.
    ///
    /// In addition to per-register `Int` snapshots, we emit a synthetic
    /// `args` variable as a `ValueRecord::Sequence` bundling the
    /// PolkaVM ABI argument registers (A0..A5).  This satisfies the
    /// spec's "collections" requirement that the trace expose the
    /// calling-convention argument vector as a structured ValueRecord
    /// rather than only as independent register snapshots — see
    /// `tests/test_recorder_coverage.rs::
    ///  test_memory_decoded_as_sequence_value_record`.
    fn emit_register_values(
        &mut self,
        instance: &polkavm::RawInstance,
        reg_type_id: codetracer_trace_types::TypeId,
        args_seq_type_id: codetracer_trace_types::TypeId,
        pc: polkavm_common::program::ProgramCounter,
        variable_info: &DwarfVariableInfo,
    ) {
        // Emit argument registers (A0-A5) and saved registers (S0-S1).
        let registers = [
            (Reg::A0, "A0"),
            (Reg::A1, "A1"),
            (Reg::A2, "A2"),
            (Reg::A3, "A3"),
            (Reg::A4, "A4"),
            (Reg::A5, "A5"),
            (Reg::S0, "S0"),
            (Reg::S1, "S1"),
            (Reg::T0, "T0"),
            (Reg::T1, "T1"),
            (Reg::T2, "T2"),
            (Reg::SP, "SP"),
            (Reg::RA, "RA"),
        ];

        for (reg, raw_name) in &registers {
            let val = instance.reg(*reg);
            let display_name = variable_info.display_name_for_register(pc, raw_name);
            let value = ValueRecord::Int {
                i: val as i64,
                type_id: reg_type_id,
            };
            TraceWriter::register_variable_with_full_value(&mut *self.writer, &display_name, value);
        }

        // Emit the synthetic `args` Sequence: A0..A5 packed positionally.
        // The PolkaVM RISC-V ABI uses A0..A5 as the call-convention
        // argument vector, so this is the natural "collection" the spec
        // wants surfaced as a Sequence ValueRecord.
        let arg_regs = [Reg::A0, Reg::A1, Reg::A2, Reg::A3, Reg::A4, Reg::A5];
        let elements: Vec<ValueRecord> = arg_regs
            .iter()
            .map(|r| ValueRecord::Int {
                i: instance.reg(*r) as i64,
                type_id: reg_type_id,
            })
            .collect();
        let args_value = ValueRecord::Sequence {
            elements,
            is_slice: false,
            type_id: args_seq_type_id,
        };
        TraceWriter::register_variable_with_full_value(&mut *self.writer, "args", args_value);
    }
}

/// The table a column-aware `paths.dat` record carries for a file whose
/// source cannot be read: `100000` lines of `1024` positions each
/// (`internal-files.md` §"`paths.dat` Layout A").
fn conventional_line_table() -> Vec<u32> {
    const CONVENTIONAL_LINES: usize = 100_000;
    const CONVENTIONAL_LINE_LENGTH: u32 = 1024;
    vec![CONVENTIONAL_LINE_LENGTH; CONVENTIONAL_LINES]
}

/// The per-line UTF-8 byte-length table of a source file, as the
/// `paths.dat` Layout A record carries it (column-aware mode).
///
/// `line_lengths[i]` is the byte count of source line `i+1` (1-based,
/// matching the CTFS spec), excluding the trailing `\n`.  Files that
/// don't end with `\n` still have their final line counted.  A file
/// whose lines hold nothing gives its first line one position, so the
/// file has a non-zero size.  A file that cannot be read (a
/// DWARF-referenced source missing from the recording host) and a
/// synthetic angle-bracket path (`<stdin>`, `<unknown>`) get the
/// conventional table.
fn line_table_for_path(path: &Path) -> Vec<u32> {
    let lossy = path.to_string_lossy();
    if lossy.is_empty() || (lossy.starts_with('<') && lossy.ends_with('>')) {
        return conventional_line_table();
    }
    let Ok(bytes) = std::fs::read(path) else {
        return conventional_line_table();
    };
    let mut lines: Vec<u32> = Vec::new();
    let mut current_len: u32 = 0;
    for byte in &bytes {
        if *byte == b'\n' {
            lines.push(current_len);
            current_len = 0;
        } else {
            current_len = current_len.saturating_add(1);
        }
    }
    if current_len > 0 || bytes.last() != Some(&b'\n') {
        lines.push(current_len);
    }
    if lines.iter().all(|&l| l == 0) {
        lines[0] = 1;
    }
    lines
}

/// Register a source `path` with its per-line table (see
/// [`line_table_for_path`]), once per recorder lifetime. Subsequent calls
/// for the same path are no-ops: a file's table is fixed when it is first
/// registered, so it is never offered a second one.
fn ensure_path_with_line_lengths(
    writer: &mut dyn TraceWriter,
    path: &Path,
    registered_paths: &mut HashSet<PathBuf>,
) {
    if path.as_os_str().is_empty() || registered_paths.contains(path) {
        return;
    }
    register_path_with_table(writer, path, &line_table_for_path(path), registered_paths);
}

/// Register `path` with `table` unless it is already registered.
///
/// Soft-fails (logged to stderr) if the writer rejects the call — the
/// trace remains usable, but columns on that file fall back to `None` at
/// read time.
fn register_path_with_table(
    writer: &mut dyn TraceWriter,
    path: &Path,
    table: &[u32],
    registered_paths: &mut HashSet<PathBuf>,
) {
    if !registered_paths.insert(path.to_path_buf()) {
        return;
    }
    if let Err(err) = TraceWriter::register_path_with_line_lengths(writer, path, table) {
        eprintln!(
            "[codetracer-polkavm-recorder] register_path_with_line_lengths failed for {}: {} \
             (column resolution will fall back to None for this file)",
            path.display(),
            err,
        );
    }
}

/// The bits of a register a 32-bit (`wide == false`) or 64-bit operation
/// reads and writes.
fn operand_mask(wide: bool) -> u64 {
    if wide { u64::MAX } else { u64::from(u32::MAX) }
}

/// The dividend and divisor registers of a division or remainder, whether
/// it is a remainder, and whether it works on 64 bits.
fn division_operands(instruction: Instruction) -> Option<(Reg, Reg, bool, bool)> {
    use Instruction::*;
    let (s1, s2, remainder, wide) = match instruction {
        div_unsigned_32(_, s1, s2) | div_signed_32(_, s1, s2) => (s1, s2, false, false),
        div_unsigned_64(_, s1, s2) | div_signed_64(_, s1, s2) => (s1, s2, false, true),
        rem_unsigned_32(_, s1, s2) | rem_signed_32(_, s1, s2) => (s1, s2, true, false),
        rem_unsigned_64(_, s1, s2) | rem_signed_64(_, s1, s2) => (s1, s2, true, true),
        _ => return None,
    };
    Some((s1.get(), s2.get(), remainder, wide))
}

/// If `instruction` is a memory load/store, return the operation name,
/// the effective target address and the access size.  Used by
/// `emit_trap_event` to disambiguate an out-of-bounds memory access
/// (which PolkaVM collapses onto Trap when dynamic paging is off) from a
/// deliberate `trap` instruction or invalid opcode, and by
/// `emit_step_errors` to find a misaligned access.
fn describe_memory_access(
    instruction: Instruction,
    reg: impl Fn(Reg) -> u64,
) -> Option<(&'static str, u32, u32)> {
    // PolkaVM addresses are 32-bit: an indirect access adds the offset to
    // the base register's low 32 bits, wrapping (`InterpretedInstance::
    // load` / `store`), so a negative offset wraps rather than carrying
    // into bit 32.
    let direct = |op_name, imm: u32, size: u32| Some((op_name, imm, size));
    let indirect = |op_name, base: polkavm_common::program::RawReg, imm: u32, size: u32| {
        let base_val = reg(base.get()) as u32;
        Some((op_name, base_val.wrapping_add(imm), size))
    };

    match instruction {
        Instruction::load_u8(_, imm) => direct("load_u8", imm, 1),
        Instruction::load_i8(_, imm) => direct("load_i8", imm, 1),
        Instruction::load_u16(_, imm) => direct("load_u16", imm, 2),
        Instruction::load_i16(_, imm) => direct("load_i16", imm, 2),
        Instruction::load_u32(_, imm) => direct("load_u32", imm, 4),
        Instruction::load_i32(_, imm) => direct("load_i32", imm, 4),
        Instruction::load_u64(_, imm) => direct("load_u64", imm, 8),
        Instruction::store_u8(_, imm) => direct("store_u8", imm, 1),
        Instruction::store_u16(_, imm) => direct("store_u16", imm, 2),
        Instruction::store_u32(_, imm) => direct("store_u32", imm, 4),
        Instruction::store_u64(_, imm) => direct("store_u64", imm, 8),
        Instruction::store_imm_u8(addr, _) => direct("store_imm_u8", addr, 1),
        Instruction::store_imm_u16(addr, _) => direct("store_imm_u16", addr, 2),
        Instruction::store_imm_u32(addr, _) => direct("store_imm_u32", addr, 4),
        Instruction::store_imm_u64(addr, _) => direct("store_imm_u64", addr, 8),
        Instruction::load_indirect_u8(_, base, off) => indirect("load_indirect_u8", base, off, 1),
        Instruction::load_indirect_i8(_, base, off) => indirect("load_indirect_i8", base, off, 1),
        Instruction::load_indirect_u16(_, base, off) => indirect("load_indirect_u16", base, off, 2),
        Instruction::load_indirect_i16(_, base, off) => indirect("load_indirect_i16", base, off, 2),
        Instruction::load_indirect_u32(_, base, off) => indirect("load_indirect_u32", base, off, 4),
        Instruction::load_indirect_i32(_, base, off) => indirect("load_indirect_i32", base, off, 4),
        Instruction::load_indirect_u64(_, base, off) => indirect("load_indirect_u64", base, off, 8),
        Instruction::store_indirect_u8(_, base, off) => indirect("store_indirect_u8", base, off, 1),
        Instruction::store_indirect_u16(_, base, off) => {
            indirect("store_indirect_u16", base, off, 2)
        }
        Instruction::store_indirect_u32(_, base, off) => {
            indirect("store_indirect_u32", base, off, 4)
        }
        Instruction::store_indirect_u64(_, base, off) => {
            indirect("store_indirect_u64", base, off, 8)
        }
        Instruction::store_imm_indirect_u8(base, off, _) => {
            indirect("store_imm_indirect_u8", base, off, 1)
        }
        Instruction::store_imm_indirect_u16(base, off, _) => {
            indirect("store_imm_indirect_u16", base, off, 2)
        }
        Instruction::store_imm_indirect_u32(base, off, _) => {
            indirect("store_imm_indirect_u32", base, off, 4)
        }
        Instruction::store_imm_indirect_u64(base, off, _) => {
            indirect("store_imm_indirect_u64", base, off, 8)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod shadow_call_stack {
        use super::super::{FrameTransition, ShadowCallStack, unfused_call_returns};
        use polkavm::Reg;
        use polkavm_common::program::{Instruction, RawReg};
        use std::collections::{HashMap, HashSet};

        const HOST: u32 = 0xFFFF_0000;

        /// A stack holding only the entry point's frame, with jump-table
        /// entries 0 and 1 at program counters 10 and 20.
        fn entered() -> ShadowCallStack {
            ShadowCallStack {
                frames: vec![Some(HOST)],
                jump_table: vec![10, 20],
                unfused_returns: HashSet::new(),
                unfused_link: None,
            }
        }

        /// `entered()`, where address 2 is the return address of an
        /// un-fused call.
        fn entered_with_unfused_return_2() -> ShadowCallStack {
            ShadowCallStack {
                unfused_returns: HashSet::from([2]),
                ..entered()
            }
        }

        /// The frame change of `instruction` run with RA = `ra` (the other
        /// registers 0), control landing on `landing`.
        fn step(
            stack: &mut ShadowCallStack,
            instruction: Instruction,
            ra: u32,
            landing: Option<u32>,
        ) -> FrameTransition {
            stack.step(&instruction, regs(&[(Reg::RA, ra)]), landing)
        }

        /// `load_imm(RA, ret)`: an un-fused call's link.
        fn link(ret: u32) -> Instruction {
            Instruction::load_imm(RawReg::from(Reg::RA), ret)
        }

        #[test]
        fn each_unfused_call_is_one_call_its_ret_returns_from() {
            let mut stack = entered_with_unfused_return_2();
            for _ in 0..1000 {
                assert_eq!(
                    step(&mut stack, link(2), HOST, Some(5)),
                    FrameTransition::None,
                    "the link alone is no call"
                );
                assert_eq!(
                    step(&mut stack, Instruction::jump(7), 2, Some(7)),
                    call_at(7),
                    "the jump that ends the link's block is the call"
                );
                assert_eq!(stack.frames, vec![Some(HOST), Some(2)]);
                assert_eq!(
                    step(&mut stack, jump_indirect(Reg::RA), 2, Some(30)),
                    FrameTransition::Return(1),
                    "the callee's ret returns from the callee"
                );
            }
            assert_eq!(stack.close_all(), 1, "only main is open");
        }

        #[test]
        fn an_unfused_call_enters_the_code_its_block_ends_on() {
            // A callee laid out next, a branch, a jump through another
            // register, a link into another register: each is the call
            // when it ends the link's block, even after an inlined callee
            // instruction, and enters where control lands.
            let (t0, a0) = (RawReg::from(Reg::T0), RawReg::from(Reg::A0));
            for end in [
                Instruction::fallthrough,
                Instruction::branch_eq_imm(t0, 0, 30),
                Instruction::jump_indirect(t0, 0),
                Instruction::load_imm_and_jump(a0, 4, 30),
            ] {
                let mut stack = entered_with_unfused_return_2();
                step(&mut stack, link(2), HOST, None);
                assert_eq!(
                    step(&mut stack, Instruction::load_imm(a0, 7), 2, None),
                    FrameTransition::None,
                    "an inlined instruction is no call"
                );
                assert_eq!(step(&mut stack, end, 2, Some(30)), call_at(30), "{end}");
                assert_eq!(stack.frames, vec![Some(HOST), Some(2)], "{end}");
            }
        }

        #[test]
        fn an_unfused_link_ending_in_a_jump_through_ra_opens_no_frame() {
            // The callee inlined whole: its ret jumps from the caller's
            // block straight to the link.
            let mut stack = entered_with_unfused_return_2();
            step(&mut stack, link(2), HOST, None);
            step(
                &mut stack,
                Instruction::load_imm(RawReg::from(Reg::A1), 7),
                2,
                None,
            );
            assert_eq!(
                step(&mut stack, jump_indirect(Reg::RA), 2, Some(10)),
                FrameTransition::None
            );
            assert_eq!(stack.frames, vec![Some(HOST)]);
        }

        #[test]
        fn an_unfused_link_whose_block_lands_on_its_return_address_opens_no_frame() {
            // The callee inlined whole, its ret folded into a direct jump to
            // the linked address 2: jump-table entry 0, at program counter
            // 10. Likewise a fallthrough into the return block.
            for end in [Instruction::jump(10), Instruction::fallthrough] {
                let mut stack = entered_with_unfused_return_2();
                step(&mut stack, link(2), HOST, None);
                assert_eq!(
                    step(&mut stack, end, 2, Some(10)),
                    FrameTransition::None,
                    "{end}"
                );
                assert_eq!(stack.frames, vec![Some(HOST)], "{end}");
            }
        }

        #[test]
        fn computed_dispatch_is_still_a_call() {
            // `load_imm(RA, 4)` is directly followed by a jump through RA,
            // so 4 is no un-fused call's return address.
            let mut stack = entered_with_unfused_return_2();
            assert_eq!(step(&mut stack, link(4), HOST, None), FrameTransition::None);
            assert_eq!(
                step(&mut stack, jump_indirect(Reg::RA), 4, Some(20)),
                call_at(20),
                "dispatch to jump-table entry 1"
            );
            assert_eq!(stack.frames, vec![Some(HOST), None]);
        }

        #[test]
        fn a_fused_call_ending_an_unfused_links_block_is_the_only_call() {
            // An inlined callee's own call.
            let mut stack = entered_with_unfused_return_2();
            step(&mut stack, link(2), HOST, None);
            assert_eq!(
                step(
                    &mut stack,
                    Instruction::load_imm_and_jump(RawReg::from(Reg::RA), 4, 9),
                    2,
                    Some(9)
                ),
                call_at(9)
            );
            assert_eq!(stack.frames, vec![Some(HOST), Some(4)]);
        }

        #[test]
        fn an_unfused_link_ra_no_longer_holds_at_the_jump_opens_no_frame() {
            let mut stack = entered_with_unfused_return_2();
            step(&mut stack, link(2), HOST, None);
            assert_eq!(
                step(&mut stack, Instruction::jump(7), HOST, Some(7)),
                FrameTransition::None,
                "RA was set back before the jump"
            );
            assert_eq!(stack.frames, vec![Some(HOST)]);
        }

        #[test]
        fn loading_the_hosts_address_into_ra_before_a_jump_links_no_call() {
            // `load_imm(RA, host); jump` restores the entry point's own
            // return address for a tail jump: no jump-table entry, so no
            // call's return address.
            let mut stack = ShadowCallStack {
                unfused_returns: HashSet::from([2, HOST]),
                ..entered()
            };
            step(&mut stack, link(HOST), 2, None);
            assert_eq!(
                step(&mut stack, Instruction::jump(7), HOST, Some(7)),
                FrameTransition::None
            );
            assert_eq!(
                step(&mut stack, jump_indirect(Reg::RA), HOST, None),
                FrameTransition::Return(1),
                "main's ret returns from main"
            );
        }

        #[test]
        fn an_unfused_link_lasts_until_its_block_ends() {
            let t0 = RawReg::from(Reg::T0);
            let mut stack = entered_with_unfused_return_2();
            step(&mut stack, link(2), HOST, None);
            assert_eq!(
                step(&mut stack, Instruction::jump_indirect(t0, 0), 2, None),
                FrameTransition::None,
                "control reached no code"
            );
            step(&mut stack, link(2), HOST, None);
            assert_eq!(
                step(&mut stack, Instruction::trap, 2, None),
                FrameTransition::None
            );
            assert_eq!(
                step(&mut stack, Instruction::jump(7), 2, Some(7)),
                FrameTransition::None,
                "a later block's jump is no call"
            );
            assert_eq!(stack.frames, vec![Some(HOST)]);
        }

        #[test]
        fn load_imm64_links_a_return_address_that_fits_32_bits() {
            let ra = RawReg::from(Reg::RA);
            let mut stack = entered_with_unfused_return_2();
            step(&mut stack, Instruction::load_imm64(ra, 2), HOST, None);
            assert_eq!(
                step(&mut stack, Instruction::jump(7), 2, Some(7)),
                call_at(7)
            );
            step(
                &mut stack,
                Instruction::load_imm64(ra, (1 << 32) | 2),
                HOST,
                None,
            );
            assert_eq!(
                step(&mut stack, Instruction::jump(7), 2, Some(7)),
                FrameTransition::None,
                "no return address is wider than 32 bits"
            );
            assert_eq!(stack.frames, vec![Some(HOST), Some(2)]);
        }

        #[test]
        fn a_return_to_an_unfused_link_no_frame_returns_to_changes_no_frame() {
            let mut stack = entered_with_unfused_return_2();
            for _ in 0..1000 {
                assert_eq!(
                    stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 2)])),
                    FrameTransition::None
                );
            }
            assert_eq!(stack.frames, vec![Some(HOST)], "no frame opened");
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 4)])),
                call_at(20),
                "a jump through RA to any other address is still dispatch"
            );
        }

        #[test]
        fn a_function_entered_after_an_unfused_link_returns_to_it() {
            // The ELF loop enters a user function reached without a call
            // instruction; after an un-fused link, RA is that call's return
            // address, and the callee's ret closes exactly its frame.
            let mut stack = entered_with_unfused_return_2();
            stack.enter_without_call(2);
            assert_eq!(stack.frames, vec![Some(HOST), Some(2)]);
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 2)])),
                FrameTransition::Return(1)
            );
            assert_eq!(stack.frames, vec![Some(HOST)]);
        }

        #[test]
        fn an_unfused_link_an_open_frame_returns_to_is_a_tail_jump() {
            let mut stack = entered_with_unfused_return_2();
            assert_eq!(
                stack.transition(
                    &Instruction::load_imm_and_jump(RawReg::from(Reg::RA), 2, 7),
                    regs(&[])
                ),
                call_at(7)
            );
            stack.enter_without_call(2);
            assert_eq!(stack.frames, vec![Some(HOST), Some(2), None]);
        }

        #[test]
        fn a_tail_jump_into_a_function_closes_with_the_frame_below() {
            // RA still holds the caller's return address: a tail jump.
            let mut stack = entered_with_unfused_return_2();
            stack.enter_without_call(HOST);
            assert_eq!(stack.frames, vec![Some(HOST), None]);
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, HOST)])),
                FrameTransition::Return(2)
            );
        }

        #[test]
        fn an_open_frame_wins_over_an_unfused_return_address() {
            let mut stack = entered_with_unfused_return_2();
            assert_eq!(
                stack.transition(
                    &Instruction::load_imm_and_jump(RawReg::from(Reg::RA), 2, 7),
                    regs(&[])
                ),
                call_at(7)
            );
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 2)])),
                FrameTransition::Return(1)
            );
        }

        #[test]
        fn every_load_imm_into_ra_links_a_return_unless_ra_is_jumped_through_next() {
            let ra = RawReg::from(Reg::RA);
            let t0 = RawReg::from(Reg::T0);
            let code: HashMap<u32, Instruction> = HashMap::from([
                (0, Instruction::load_imm(ra, 2)),
                (6, Instruction::jump(40)),
                (11, Instruction::load_imm(ra, 4)),
                (17, Instruction::jump_indirect(t0, 0)),
                (19, Instruction::load_imm(ra, 6)),
                (25, Instruction::jump_indirect(ra, 0)),
                (27, Instruction::load_imm(t0, 8)),
                (33, Instruction::jump(40)),
                (38, Instruction::load_imm(ra, 10)),
                (44, Instruction::load_imm(t0, 0)),
                (50, Instruction::load_imm(ra, 12)),
                (56, Instruction::fallthrough),
            ]);
            // 2: a jump; 4: a jump through another register; 10: an inlined
            // callee's first instruction; 12: a callee laid out next. Not 6:
            // a jump through RA to the loaded address is dispatch.
            assert_eq!(unfused_call_returns(&code), HashSet::from([2, 4, 10, 12]));
        }

        fn regs(values: &[(Reg, u32)]) -> impl Fn(Reg) -> u64 + '_ {
            move |reg| {
                values
                    .iter()
                    .find(|(r, _)| *r == reg)
                    .map(|(_, v)| u64::from(*v))
                    .unwrap_or(0)
            }
        }

        fn call_at(pc: u32) -> FrameTransition {
            FrameTransition::Call {
                name: format!("fn_at_pc_{pc}"),
                pc: Some(pc),
            }
        }

        fn jump_indirect(base: Reg) -> Instruction {
            Instruction::jump_indirect(RawReg::from(base), 0)
        }

        #[test]
        fn a_ret_to_the_linked_address_returns_from_the_callee_only() {
            let mut stack = entered();
            assert_eq!(
                stack.transition(
                    &Instruction::load_imm_and_jump(RawReg::from(Reg::RA), 2, 7),
                    regs(&[])
                ),
                call_at(7)
            );
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 2)])),
                FrameTransition::Return(1)
            );
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, HOST)])),
                FrameTransition::Return(1),
                "main's ret returns from main"
            );
            assert_eq!(stack.close_all(), 0, "nothing is left open to close twice");
        }

        #[test]
        fn a_jump_through_ra_to_an_address_no_frame_returns_to_is_a_call() {
            let mut stack = entered();
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 4)])),
                call_at(20),
                "computed dispatch to jump-table entry 1"
            );
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 0xFFFF_F000)])),
                FrameTransition::Call {
                    name: "fn_at_addr_0xfffff000".to_string(),
                    pc: None
                },
                "dispatch to an address with no code"
            );
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, HOST)])),
                FrameTransition::Return(3),
                "returning to the host closes both dispatch targets and main"
            );
            assert_eq!(stack.close_all(), 0);
        }

        #[test]
        fn a_jump_through_another_register_to_no_return_address_is_no_frame_change() {
            let mut stack = entered();
            assert_eq!(
                stack.transition(&jump_indirect(Reg::T0), regs(&[(Reg::T0, 4)])),
                FrameTransition::None
            );
            assert_eq!(stack.close_all(), 1, "main is still open");
        }

        #[test]
        fn a_jump_through_another_register_to_an_open_return_address_is_no_return() {
            // Recursive code: the inner activation jumps (through a jump
            // table) to the code its own call returns to.
            let mut stack = entered();
            stack.transition(
                &Instruction::load_imm_and_jump(RawReg::from(Reg::RA), 2, 7),
                regs(&[]),
            );
            assert_eq!(
                stack.transition(&jump_indirect(Reg::T0), regs(&[(Reg::T0, 2)])),
                FrameTransition::None,
                "the callee keeps running"
            );
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 2)])),
                FrameTransition::Return(1),
                "its own ret returns from it, not from main"
            );
            assert_eq!(stack.close_all(), 1, "main is still open");
        }

        #[test]
        fn linking_into_another_register_is_no_call() {
            let mut stack = entered();
            assert_eq!(
                stack.transition(
                    &Instruction::load_imm_and_jump(RawReg::from(Reg::A0), 5, 7),
                    regs(&[]),
                ),
                FrameTransition::None
            );
            assert_eq!(
                stack.transition(
                    &Instruction::load_imm_and_jump_indirect(
                        RawReg::from(Reg::A0),
                        RawReg::from(Reg::T0),
                        5,
                        0,
                    ),
                    regs(&[(Reg::T0, 2)]),
                ),
                FrameTransition::None
            );
            assert_eq!(stack.close_all(), 1, "only main is open");
        }

        #[test]
        fn load_imm_and_jump_indirect_calls_the_target_its_base_held_before_the_link() {
            let mut stack = entered();
            let call = Instruction::load_imm_and_jump_indirect(
                RawReg::from(Reg::RA),
                RawReg::from(Reg::RA),
                4,
                0,
            );
            assert_eq!(
                stack.transition(&call, regs(&[(Reg::RA, 2)])),
                call_at(10),
                "the target is RA's value before the return address 4 replaces it"
            );
            assert_eq!(
                stack.transition(&jump_indirect(Reg::RA), regs(&[(Reg::RA, 4)])),
                FrameTransition::Return(1),
                "the callee returns to the linked address"
            );
        }

        #[test]
        fn execution_ending_inside_a_callee_closes_the_callee_and_main_once_each() {
            let mut stack = entered();
            stack.transition(
                &Instruction::load_imm_and_jump(RawReg::from(Reg::RA), 2, 7),
                regs(&[]),
            );
            assert_eq!(stack.close_all(), 2);
            assert_eq!(stack.close_all(), 0);
        }
    }

    /// `FrameTracker::settle` and `close_all` when the run ends on
    /// `NotEnoughGas`: PolkaVM reports a block's first instruction before
    /// charging its gas, so the held instruction never ran.
    mod frame_tracker {
        use super::super::{FrameTracker, FrameTransition, PendingStep};
        use polkavm::{InterruptKind, Reg};
        use polkavm_common::program::{Instruction, ProgramCounter, RawReg};
        use std::collections::HashSet;

        const HOST: u32 = 0xFFFF_0000;

        /// main has called A (returning to 2) and A has called B
        /// (returning to 4), each call settled by the interrupt after it.
        fn in_b() -> FrameTracker {
            let mut tracker = FrameTracker::new(HOST, vec![10, 20, 30], HashSet::new());
            for (return_address, callee) in [(2, 7), (4, 9)] {
                hold(&mut tracker, call(return_address, callee), 0);
                assert_eq!(
                    settle(&mut tracker, InterruptKind::Step),
                    Some(FrameTransition::Call {
                        name: format!("fn_at_pc_{callee}"),
                        pc: Some(callee),
                    })
                );
            }
            assert_eq!(tracker.stack.frames, vec![Some(HOST), Some(2), Some(4)]);
            tracker
        }

        /// Report a step for `instruction`, run with RA = `ra`.
        fn hold(tracker: &mut FrameTracker, instruction: Instruction, ra: u32) {
            let mut regs = [0; Reg::ALL.len()];
            regs[Reg::RA as usize] = u64::from(ra);
            tracker.pending = Some(PendingStep {
                instruction,
                pc: ProgramCounter(0),
                step_count: 1,
                regs,
            });
        }

        /// The frame change of the held step, given the interrupt after it.
        fn settle(tracker: &mut FrameTracker, interrupt: InterruptKind) -> Option<FrameTransition> {
            tracker
                .settle(&interrupt, None)
                .map(|(_, transition)| transition)
        }

        fn call(return_address: u32, callee: u32) -> Instruction {
            Instruction::load_imm_and_jump(RawReg::from(Reg::RA), return_address, callee)
        }

        fn ret() -> Instruction {
            Instruction::jump_indirect(RawReg::from(Reg::RA), 0)
        }

        #[test]
        fn a_ret_that_ran_returns_from_the_frames_it_closes() {
            // The control for the test below: B jumps to A's return
            // address, returning from B and A.
            let mut tracker = in_b();
            hold(&mut tracker, ret(), 2);
            assert_eq!(
                settle(&mut tracker, InterruptKind::Step),
                Some(FrameTransition::Return(2))
            );
            assert_eq!(tracker.close_all(), 1, "main is left to close");
        }

        #[test]
        fn out_of_gas_at_a_held_ret_returns_from_nothing_and_close_all_closes_every_frame() {
            let mut tracker = in_b();
            hold(&mut tracker, ret(), 2);
            assert_eq!(
                settle(&mut tracker, InterruptKind::NotEnoughGas),
                None,
                "the ret never ran: no Return"
            );
            assert!(tracker.pending.is_none(), "the held step is settled");
            assert_eq!(
                tracker.stack.frames,
                vec![Some(HOST), Some(2), Some(4)],
                "B, A and main are still open"
            );
            assert_eq!(
                tracker.close_all(),
                3,
                "one Return for each open frame: B, A and main"
            );
            assert_eq!(tracker.close_all(), 0, "none is closed twice");
        }

        #[test]
        fn out_of_gas_at_a_held_call_opens_no_frame() {
            let mut tracker = in_b();
            hold(&mut tracker, call(6, 11), 4);
            assert_eq!(
                settle(&mut tracker, InterruptKind::NotEnoughGas),
                None,
                "the call never ran: no Call"
            );
            assert_eq!(
                tracker.close_all(),
                3,
                "B, A and main: no frame for the call that did not run"
            );
        }

        #[test]
        fn an_unfused_call_opens_its_frame_only_when_its_jump_lands_on_code() {
            let ra = RawReg::from(Reg::RA);
            let mut tracker = FrameTracker::new(HOST, vec![10], HashSet::from([2]));
            hold(&mut tracker, Instruction::load_imm(ra, 2), HOST);
            assert_eq!(
                tracker
                    .settle(&InterruptKind::Step, Some(ProgramCounter(5)))
                    .map(|(_, transition)| transition),
                Some(FrameTransition::None)
            );
            // A jump through T0 to no code traps at the jump.
            hold(
                &mut tracker,
                Instruction::jump_indirect(RawReg::from(Reg::T0), 0),
                2,
            );
            assert_eq!(
                tracker
                    .settle(&InterruptKind::Trap, Some(ProgramCounter(6)))
                    .map(|(_, transition)| transition),
                Some(FrameTransition::None),
                "control reached no code: no Call"
            );
            hold(&mut tracker, Instruction::load_imm(ra, 2), HOST);
            tracker.settle(&InterruptKind::Step, Some(ProgramCounter(5)));
            hold(&mut tracker, Instruction::jump(7), 2);
            assert_eq!(
                tracker
                    .settle(&InterruptKind::Step, Some(ProgramCounter(7)))
                    .map(|(_, transition)| transition),
                Some(FrameTransition::Call {
                    name: "fn_at_pc_7".to_string(),
                    pc: Some(7),
                }),
                "the jump landed on the callee"
            );
            assert_eq!(tracker.stack.frames, vec![Some(HOST), Some(2)]);
        }
    }
    use codetracer_trace_types::TraceLowLevelEvent;

    #[test]
    fn is_user_source_path_filters_stdlib_and_synthetic() {
        assert!(!is_user_source_path(Path::new("")));
        assert!(!is_user_source_path(Path::new("<synthetic>")));
        assert!(!is_user_source_path(Path::new(
            "/nix/store/abc-rust/lib.rs"
        )));
        assert!(!is_user_source_path(Path::new(
            "/home/u/.cargo/registry/src/crate/lib.rs"
        )));
        assert!(!is_user_source_path(Path::new(
            "/rustc/abcdef/library/core/src/ops.rs"
        )));
        assert!(is_user_source_path(Path::new("src/main.rs")));
        assert!(is_user_source_path(Path::new("/tmp/project/lib.rs")));
    }

    #[test]
    fn seal_debug_message_decodes_guest_utf8_string() {
        use polkavm_common::program::{Instruction, InstructionSetKind, RawReg};
        use polkavm_common::writer::ProgramBlobBuilder;

        let msg = b"hello polkavm";
        // PolkaVM maps read-only program data at 0x10000.
        let ro_addr: u32 = 0x10000;

        let mut builder = ProgramBlobBuilder::new(InstructionSetKind::Latest32);
        builder.set_stack_size(4096);
        builder.set_ro_data(msg.to_vec());
        builder.set_ro_data_size(msg.len() as u32);
        builder.set_code(
            &[
                Instruction::load_imm(RawReg::from(Reg::A0), ro_addr),
                Instruction::load_imm(RawReg::from(Reg::A1), msg.len() as u32),
                Instruction::ecalli(28),
                Instruction::jump_indirect(RawReg::from(Reg::RA), 0),
            ],
            &[],
        );
        builder.add_export_by_basic_block(0, b"main");
        let blob_bytes = builder.into_vec().expect("build blob");

        let scratch = tempfile::tempdir().expect("tempdir");
        let blob_path = scratch.path().join("debug_msg.polkavm");
        std::fs::write(&blob_path, &blob_bytes).expect("write blob");
        let out_dir = scratch.path().join("trace");

        PolkaVmTracer::trace_program(&blob_path, &blob_bytes, &out_dir).expect("trace");

        let ct = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "ct"))
            .expect(".ct container");
        let events =
            codetracer_trace_reader::ctfs_reader::read_trace_from_ctfs(&ct).expect("decode");
        let debug_msgs: Vec<&str> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceLowLevelEvent::Event(record)
                    if record.kind == EventLogKind::Write
                        && record.metadata == "seal_debug_message" =>
                {
                    Some(record.content.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(debug_msgs, vec!["hello polkavm"]);
    }
}
