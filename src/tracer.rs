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

/// Shadow call stack for in-program subroutine calls on the bytecode path.
///
/// PolkaVM has no call or return opcode. A call links a return address
/// into a register and jumps (`load_imm_and_jump`,
/// `load_imm_and_jump_indirect`); a return is an indirect jump to that
/// address (`jump_indirect(RA, 0)`, spelt `ret`). Return addresses are
/// jump-table addresses, the same values `jump_indirect` computes, so an
/// indirect jump is a return exactly when its target is the return
/// address of a frame that is still open. Anything else that jumps
/// through `RA` is computed dispatch: a call whose return address the
/// recorder cannot know.
struct ShadowCallStack {
    /// Return address of each open frame, outermost first. `None` marks
    /// a frame entered by computed dispatch; it closes when control
    /// returns to a frame below it.
    frames: Vec<Option<u32>>,
    /// Program counter of each jump-table entry, by index.
    jump_table: Vec<u32>,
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

    /// How many open frames a jump to `target` closes: every frame above
    /// and including the innermost one whose return address is `target`.
    fn frames_closed_by(&self, target: u32) -> Option<usize> {
        self.frames
            .iter()
            .rposition(|frame| *frame == Some(target))
            .map(|index| self.frames.len() - index)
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

        // Optional opt-in dynamic paging: a thread-local override
        // (set by tests via `set_thread_local_dynamic_paging`) toggles
        // on PolkaVM's dynamic paging.  When enabled, out-of-bounds
        // memory accesses surface as `InterruptKind::Segfault` with the
        // offending page address; when disabled (the default), they
        // collapse onto the generic `Trap` arm.  Tests that exercise
        // the dedicated segfault taxonomy enable it here.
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
        // Rust blobs use `main`.
        let entry_point = if is_solidity {
            module
                .exports()
                .find(|export| export == "call" || export == "deploy")
                .map(|e| e.program_counter())
                .ok_or_else(|| eyre!("no 'call' or 'deploy' export found in Solidity blob"))?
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

        loop {
            let interrupt = instance
                .run()
                .map_err(|e| eyre!("PolkaVM execution error: {e}"))?;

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

                    // Handle subroutine calls & returns.
                    if let Some(instruction) = instruction_at_pc.get(&pc.0) {
                        match *instruction {
                            Instruction::load_imm_and_jump(_ra, _value, target) => {
                                // Flush any locals updated right before the call.
                                if let (Some(frame), Some((sec, off))) =
                                    (frames.last_mut(), elf_loc)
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

                                let callee_idx = debug.function_at_pc(target);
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
                                            let _ = TraceWriter::arg(
                                                &mut *self.writer,
                                                &param.name,
                                                val,
                                            );
                                        }
                                        reg_idx += 1;
                                    }

                                    let callee_fn_id = TraceWriter::ensure_function_id(
                                        &mut *self.writer,
                                        &func.name,
                                        &decl_path,
                                        Line(func.decl_line as i64),
                                    );
                                    TraceWriter::register_call(
                                        &mut *self.writer,
                                        callee_fn_id,
                                        vec![],
                                    );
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
                            Instruction::jump_indirect(base, _offset) if base.get() == Reg::RA => {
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
                            _ => {}
                        }
                    }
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
                        break;
                    }
                }
                InterruptKind::Trap => {
                    let trap_pc = instance.program_counter();
                    TraceWriter::register_special_event(
                        &mut *self.writer,
                        EventLogKind::Error,
                        "polkavm_trap",
                        &format!("step={step_count} pc={trap_pc:?}"),
                    );
                    while let Some(popped) = frames.pop() {
                        if popped.emitted_call {
                            TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
                        }
                    }
                    break;
                }
                InterruptKind::Segfault(segfault) => {
                    TraceWriter::register_special_event(
                        &mut *self.writer,
                        EventLogKind::Error,
                        "polkavm_segfault",
                        &format!(
                            "step={step_count} pc={:?} page_address={:#x} page_size={} write_protected={}",
                            instance.program_counter(),
                            segfault.page_address,
                            segfault.page_size,
                            segfault.is_write_protected,
                        ),
                    );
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
        let mut call_stack = ShadowCallStack {
            frames: vec![Some(instance.reg(Reg::RA) as u32)],
            jump_table,
        };

        loop {
            let interrupt = instance
                .run()
                .map_err(|e| eyre!("PolkaVM execution error: {e}"))?;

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
                    //   * an indirect jump whose target is the return
                    //     address of an open frame returns from that
                    //     frame (and from any computed-dispatch frames
                    //     above it).
                    //   * any other `jump_indirect(RA, _)` jumps to an
                    //     address the program computed into RA: computed
                    //     dispatch, a call. Other indirect jumps (jump
                    //     tables, computed goto) stay plain steps.
                    //
                    // Step tracing fires *before* the instruction at PC
                    // executes, so the registers read here are the
                    // instruction's inputs, the Call is emitted before the
                    // jump happens (the next Step lands at the callee) and
                    // the Return before the return-jump happens.
                    if let Some(instruction) = instruction_at_pc.get(&pc.0) {
                        match *instruction {
                            Instruction::load_imm_and_jump(_ra, value, target) => {
                                let callee_name = format!("fn_at_pc_{target}");
                                let callee_fn_id = TraceWriter::ensure_function_id(
                                    &mut *self.writer,
                                    &callee_name,
                                    blob_path,
                                    Line(0),
                                );
                                TraceWriter::register_call(&mut *self.writer, callee_fn_id, vec![]);
                                call_stack.frames.push(Some(value));
                            }
                            Instruction::load_imm_and_jump_indirect(_ra, base, value, offset) => {
                                // The target is computed from `base` before
                                // the return address is linked, so read it
                                // now even when `base` is the link register.
                                let target = (instance.reg(base.get()) as u32).wrapping_add(offset);
                                let callee_name = call_stack.callee_name(target);
                                let callee_fn_id = TraceWriter::ensure_function_id(
                                    &mut *self.writer,
                                    &callee_name,
                                    blob_path,
                                    Line(0),
                                );
                                TraceWriter::register_call(&mut *self.writer, callee_fn_id, vec![]);
                                call_stack.frames.push(Some(value));
                            }
                            Instruction::jump_indirect(base, offset) => {
                                let target = (instance.reg(base.get()) as u32).wrapping_add(offset);
                                if let Some(closed) = call_stack.frames_closed_by(target) {
                                    for _ in 0..closed {
                                        TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
                                        call_stack.frames.pop();
                                    }
                                } else if base.get() == Reg::RA {
                                    let callee_name = call_stack.callee_name(target);
                                    let callee_fn_id = TraceWriter::ensure_function_id(
                                        &mut *self.writer,
                                        &callee_name,
                                        blob_path,
                                        Line(0),
                                    );
                                    TraceWriter::register_call(
                                        &mut *self.writer,
                                        callee_fn_id,
                                        vec![],
                                    );
                                    call_stack.frames.push(None);
                                }
                            }

                            // Divide-by-zero detection.
                            //
                            // PolkaVM follows RISC-V semantics for div/rem:
                            // division by zero does NOT trap — it returns
                            // u32::MAX (unsigned) or -1 (signed); modulo
                            // by zero returns the dividend.  See
                            // `polkavm-common/src/operation.rs::divu/div/
                            //  remu/rem`.
                            //
                            // To surface the distinct error taxonomy
                            // requested by M12 the recorder inspects the
                            // divisor register *before* the instruction
                            // executes and emits a `polkavm_divide_by_zero`
                            // EventLogKind::Error special event when it is
                            // zero.  Execution continues with the RISC-V
                            // sentinel result so the rest of the trace
                            // remains intact; the event surfaces in
                            // ct-print --full as a single Error io entry.
                            Instruction::div_unsigned_32(_d, _s1, s2)
                            | Instruction::div_unsigned_64(_d, _s1, s2)
                            | Instruction::div_signed_32(_d, _s1, s2)
                            | Instruction::div_signed_64(_d, _s1, s2)
                            | Instruction::rem_unsigned_32(_d, _s1, s2)
                            | Instruction::rem_unsigned_64(_d, _s1, s2)
                            | Instruction::rem_signed_32(_d, _s1, s2)
                            | Instruction::rem_signed_64(_d, _s1, s2) => {
                                let divisor_reg = s2.get();
                                if instance.reg(divisor_reg) == 0 {
                                    TraceWriter::register_special_event(
                                        &mut *self.writer,
                                        EventLogKind::Error,
                                        "polkavm_divide_by_zero",
                                        &format!(
                                            "step={step_count} pc={:?} divisor_reg={:?}",
                                            instance.program_counter(),
                                            divisor_reg,
                                        ),
                                    );
                                }
                            }

                            // Misaligned-access detection.
                            //
                            // PolkaVM permits unaligned memory access (it
                            // does NOT enforce alignment), but the spec
                            // wants the trace to surface the distinct
                            // taxonomy when a load/store happens at an
                            // address that is not a multiple of the
                            // element size.  The recorder reads the base
                            // register / immediate offset, computes the
                            // effective address, and emits a
                            // `polkavm_misaligned_access` EventLogKind::Error
                            // special event when the alignment is wrong.
                            // Execution continues — PolkaVM handles the
                            // unaligned access transparently.
                            Instruction::load_u16(_d, imm) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_u16",
                                    None,
                                    imm,
                                    2,
                                );
                            }
                            Instruction::load_i16(_d, imm) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_i16",
                                    None,
                                    imm,
                                    2,
                                );
                            }
                            Instruction::load_u32(_d, imm) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_u32",
                                    None,
                                    imm,
                                    4,
                                );
                            }
                            Instruction::load_i32(_d, imm) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_i32",
                                    None,
                                    imm,
                                    4,
                                );
                            }
                            Instruction::load_u64(_d, imm) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_u64",
                                    None,
                                    imm,
                                    8,
                                );
                            }
                            Instruction::store_u16(_s, imm) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "store_u16",
                                    None,
                                    imm,
                                    2,
                                );
                            }
                            Instruction::store_u32(_s, imm) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "store_u32",
                                    None,
                                    imm,
                                    4,
                                );
                            }
                            Instruction::store_u64(_s, imm) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "store_u64",
                                    None,
                                    imm,
                                    8,
                                );
                            }
                            Instruction::load_indirect_u16(_d, base, offset) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_indirect_u16",
                                    Some(base.get()),
                                    offset,
                                    2,
                                );
                            }
                            Instruction::load_indirect_i16(_d, base, offset) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_indirect_i16",
                                    Some(base.get()),
                                    offset,
                                    2,
                                );
                            }
                            Instruction::load_indirect_u32(_d, base, offset) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_indirect_u32",
                                    Some(base.get()),
                                    offset,
                                    4,
                                );
                            }
                            Instruction::load_indirect_i32(_d, base, offset) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_indirect_i32",
                                    Some(base.get()),
                                    offset,
                                    4,
                                );
                            }
                            Instruction::load_indirect_u64(_d, base, offset) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "load_indirect_u64",
                                    Some(base.get()),
                                    offset,
                                    8,
                                );
                            }
                            Instruction::store_indirect_u16(_s, base, offset) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "store_indirect_u16",
                                    Some(base.get()),
                                    offset,
                                    2,
                                );
                            }
                            Instruction::store_indirect_u32(_s, base, offset) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "store_indirect_u32",
                                    Some(base.get()),
                                    offset,
                                    4,
                                );
                            }
                            Instruction::store_indirect_u64(_s, base, offset) => {
                                detect_misalign(
                                    &mut *self.writer,
                                    instance,
                                    step_count,
                                    "store_indirect_u64",
                                    Some(base.get()),
                                    offset,
                                    8,
                                );
                            }
                            _ => {}
                        }
                    }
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

                    // Disambiguate the trap taxonomy:
                    //
                    //   * If the trap PC points at a memory load/store
                    //     instruction, the trap was an out-of-bounds
                    //     access (PolkaVM collapses segfaults onto Trap
                    //     when dynamic paging is not enabled — see
                    //     `InterruptKind::Trap` docs).  Emit a dedicated
                    //     `polkavm_segfault` Error special event with
                    //     the offending effective address, matching the
                    //     metadata schema of the dynamic-paging
                    //     Segfault arm above.
                    //   * Otherwise, fall back to the generic
                    //     `polkavm_trap` event (e.g. `trap` instruction
                    //     deliberately executed, invalid opcode).
                    //
                    // The M12 sbrk-out-of-bounds fixture pins this
                    // behaviour: `tests/test_recorder_coverage.rs::
                    //  test_sbrk_out_of_bounds_via_ct_print_full`.
                    let trap_pc = instance.program_counter();
                    let memory_access_info = trap_pc
                        .and_then(|pc| instruction_at_pc.get(&pc.0))
                        .and_then(|instr| describe_memory_access(*instr, instance));

                    if let Some((op_name, effective_addr, access_size)) = memory_access_info {
                        TraceWriter::register_special_event(
                            &mut *self.writer,
                            EventLogKind::Error,
                            "polkavm_segfault",
                            &format!(
                                "step={step_count} pc={trap_pc:?} op={op_name} \
                                 page_address={effective_addr:#x} \
                                 page_size={access_size} write_protected=false"
                            ),
                        );
                    } else {
                        TraceWriter::register_special_event(
                            &mut *self.writer,
                            EventLogKind::Error,
                            "polkavm_trap",
                            &format!("step={step_count} pc={trap_pc:?}"),
                        );
                    }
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
                        19 => {
                            // seal_hash_keccak_256(input_ptr, input_len, output_ptr)
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::TraceLogEvent,
                                "seal_hash_keccak_256",
                                &format!(
                                    "input_ptr={:#x} input_len={} output_ptr={:#x}",
                                    instance.reg(Reg::A0),
                                    instance.reg(Reg::A1),
                                    instance.reg(Reg::A2),
                                ),
                            );
                        }
                        20 => {
                            // seal_hash_blake2_256(input_ptr, input_len, output_ptr)
                            TraceWriter::register_special_event(
                                &mut *self.writer,
                                EventLogKind::TraceLogEvent,
                                "seal_hash_blake2_256",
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
                    //
                    // The metadata content carries the offending page
                    // address and page size, which the M12 segfault
                    // fixture (`tests/test_recorder_coverage.rs::
                    //  test_sbrk_out_of_bounds_via_ct_print_full`) pins
                    // strictly so a future regression that drops the
                    // segfault details surfaces immediately.
                    TraceWriter::register_special_event(
                        &mut *self.writer,
                        EventLogKind::Error,
                        "polkavm_segfault",
                        &format!(
                            "step={step_count} pc={:?} page_address={:#x} \
                             page_size={} write_protected={}",
                            instance.program_counter(),
                            segfault.page_address,
                            segfault.page_size,
                            segfault.is_write_protected,
                        ),
                    );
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
        while call_stack.frames.pop().is_some() {
            TraceWriter::register_return(&mut *self.writer, NONE_VALUE);
        }

        Ok(())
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

/// Detect a misaligned PolkaVM load/store and emit a
/// `polkavm_misaligned_access` EventLogKind::Error special event if so.
///
/// PolkaVM does not enforce alignment — unaligned accesses succeed and
/// are handled in software — but the M12 fixtures want this distinct
/// taxonomy surfaced as an `Error` io entry in the trace so downstream
/// tooling can tell it apart from a plain panic / trap.
///
/// `base_reg` carries the address-base register for the `*_indirect_*`
/// family; for the direct `load_uN` / `store_uN` family it is `None` and
/// the effective address is simply the immediate operand (PolkaVM
/// encodes those as absolute addresses).
fn detect_misalign(
    writer: &mut dyn TraceWriter,
    instance: &polkavm::RawInstance,
    step_count: u64,
    op_name: &str,
    base_reg: Option<Reg>,
    imm_offset: u32,
    access_size: u32,
) {
    let base_val = base_reg.map(|r| instance.reg(r)).unwrap_or(0);
    let effective_addr = base_val.wrapping_add(imm_offset as u64);
    #[allow(clippy::manual_is_multiple_of)]
    if access_size > 1 && effective_addr % access_size as u64 != 0 {
        TraceWriter::register_special_event(
            writer,
            EventLogKind::Error,
            "polkavm_misaligned_access",
            &format!("step={step_count} op={op_name} addr={effective_addr:#x} size={access_size}"),
        );
    }
}

/// If `instruction` is a memory load/store, return the operation name,
/// the effective target address and the access size.  Used by the Trap
/// arm of `run_step_loop` to disambiguate an out-of-bounds memory
/// access (which PolkaVM collapses onto Trap when dynamic paging is
/// off) from a deliberate `trap` instruction or invalid opcode.
fn describe_memory_access(
    instruction: Instruction,
    instance: &polkavm::RawInstance,
) -> Option<(&'static str, u64, u32)> {
    let direct = |op_name, imm: u32, size: u32| Some((op_name, imm as u64, size));
    let indirect = |op_name, base: polkavm_common::program::RawReg, imm: u32, size: u32| {
        let base_val = instance.reg(base.get());
        Some((op_name, base_val.wrapping_add(imm as u64), size))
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
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
