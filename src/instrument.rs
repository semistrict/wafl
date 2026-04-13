use std::collections::HashMap;

use walrus::ir::*;
use walrus::{FunctionBuilder, FunctionId, GlobalId, InstrSeqBuilder, LocalId, Module, ValType};

use crate::bitmap::BitmapInfo;
use crate::config::{PageLayout, TransformConfig};
use crate::imports::UffdImports;

struct Helpers {
    /// None when stores_only — loads are not instrumented.
    check_read: Option<FunctionId>,
    check_write: FunctionId,
    check_read_range: Option<FunctionId>,
    check_write_range: FunctionId,
}

struct ScratchLocals {
    /// Saved base address for inline barriers.
    base_addr: LocalId,
    /// Page index, reused across inline checks.
    page_index: LocalId,
    /// Entry address in bitmap (page_index * bytes_per_page).
    entry_addr: LocalId,
    val_i32: LocalId,
    val_i64: LocalId,
    val_f32: LocalId,
    val_f64: LocalId,
    /// Extra i32 scratch for bulk memory ops (len argument).
    len: LocalId,
}

impl ScratchLocals {
    fn val_for_store_kind(&self, kind: &StoreKind) -> anyhow::Result<LocalId> {
        match kind {
            StoreKind::I32 { .. } | StoreKind::I32_8 { .. } | StoreKind::I32_16 { .. } => {
                Ok(self.val_i32)
            }
            StoreKind::I64 { .. }
            | StoreKind::I64_8 { .. }
            | StoreKind::I64_16 { .. }
            | StoreKind::I64_32 { .. } => Ok(self.val_i64),
            StoreKind::F32 => Ok(self.val_f32),
            StoreKind::F64 => Ok(self.val_f64),
            StoreKind::V128 => anyhow::bail!("V128 stores not yet supported"),
        }
    }
}

/// Rewrite all functions in the module to instrument memory accesses.
pub fn instrument_module(
    module: &mut Module,
    config: &TransformConfig,
    bitmap: &BitmapInfo,
    imports: &UffdImports,
) -> anyhow::Result<()> {
    let layout = PageLayout::new(&config.features);

    let original_func_ids: Vec<_> = module
        .funcs
        .iter()
        .filter(|f| matches!(&f.kind, walrus::FunctionKind::Local(_)))
        .map(|f| f.id())
        .collect();

    let helpers = build_helpers(module, config, bitmap, imports, &layout);

    let scratches = ScratchLocals {
        base_addr: module.locals.add(ValType::I32),
        page_index: module.locals.add(ValType::I32),
        entry_addr: module.locals.add(ValType::I32),
        val_i32: module.locals.add(ValType::I32),
        val_i64: module.locals.add(ValType::I64),
        val_f32: module.locals.add(ValType::F32),
        val_f64: module.locals.add(ValType::F64),
        len: module.locals.add(ValType::I32),
    };

    for func_id in original_func_ids {
        instrument_function(module, func_id, config, bitmap, &helpers, &scratches, imports)?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Helper function builders (used by range checks for bulk memory ops)
// ---------------------------------------------------------------------------

fn build_helpers(
    module: &mut Module,
    config: &TransformConfig,
    bitmap: &BitmapInfo,
    imports: &UffdImports,
    layout: &PageLayout,
) -> Helpers {
    let (check_read, check_read_range) = if config.stores_only {
        (None, None)
    } else {
        let cr = build_check_read_fn(module, config, bitmap, imports, layout);
        let crr = build_check_range_fn(module, config, cr, "__uffd_check_read_range");
        (Some(cr), Some(crr))
    };
    let check_write = build_check_write_fn(module, config, bitmap, imports, layout);
    let check_write_range =
        build_check_range_fn(module, config, check_write, "__uffd_check_write_range");
    Helpers {
        check_read,
        check_write,
        check_read_range,
        check_write_range,
    }
}

fn build_check_read_fn(
    module: &mut Module,
    config: &TransformConfig,
    bitmap: &BitmapInfo,
    imports: &UffdImports,
    layout: &PageLayout,
) -> FunctionId {
    let page_shift = config.page_shift();
    let bpp = layout.bytes_per_page;

    let mut builder = FunctionBuilder::new(&mut module.types, &[ValType::I32], &[]);
    builder.name("__uffd_check_read".into());

    let effective_addr = module.locals.add(ValType::I32);
    let entry_addr = module.locals.add(ValType::I32);

    {
        let mut body = builder.func_body();

        // entry_addr = (effective_addr >> page_shift) * bpp
        emit_entry_addr(&mut body, effective_addr, page_shift, bpp, entry_addr);

        if let (Some(present_off), Some(fault_fn)) = (layout.present, imports.fault) {
            emit_present_check(&mut body, entry_addr, present_off, page_shift, bpp,
                               false, fault_fn, bitmap);
        }

        if let Some(accessed_off) = layout.accessed {
            emit_byte_set(&mut body, entry_addr, accessed_off, bitmap);
        }
    }

    builder.finish(vec![effective_addr], &mut module.funcs)
}

fn build_check_write_fn(
    module: &mut Module,
    config: &TransformConfig,
    bitmap: &BitmapInfo,
    imports: &UffdImports,
    layout: &PageLayout,
) -> FunctionId {
    let page_shift = config.page_shift();
    let bpp = layout.bytes_per_page;

    let mut builder = FunctionBuilder::new(&mut module.types, &[ValType::I32], &[]);
    builder.name("__uffd_check_write".into());

    let effective_addr = module.locals.add(ValType::I32);
    let entry_addr = module.locals.add(ValType::I32);

    {
        let mut body = builder.func_body();

        emit_entry_addr(&mut body, effective_addr, page_shift, bpp, entry_addr);

        if let (Some(present_off), Some(fault_fn)) = (layout.present, imports.fault) {
            emit_present_check(&mut body, entry_addr, present_off, page_shift, bpp,
                               true, fault_fn, bitmap);
        }

        if let (Some(writable_off), Some(wp_fault_fn)) = (layout.writable, imports.wp_fault) {
            emit_writable_check(&mut body, entry_addr, writable_off, page_shift, bpp,
                                wp_fault_fn, bitmap);
        }

        if let Some(accessed_off) = layout.accessed {
            emit_byte_set(&mut body, entry_addr, accessed_off, bitmap);
        }

        if let Some(dirty_off) = layout.dirty {
            emit_byte_set(&mut body, entry_addr, dirty_off, bitmap);
        }
    }

    builder.finish(vec![effective_addr], &mut module.funcs)
}

fn build_check_range_fn(
    module: &mut Module,
    config: &TransformConfig,
    check_fn: FunctionId,
    name: &str,
) -> FunctionId {
    let page_size = config.page_size;
    let page_mask = !(page_size - 1) as i32;

    let mut builder = FunctionBuilder::new(&mut module.types, &[ValType::I32, ValType::I32], &[]);
    builder.name(name.to_string());

    let addr = module.locals.add(ValType::I32);
    let len = module.locals.add(ValType::I32);
    let current = module.locals.add(ValType::I32);
    let end_addr = module.locals.add(ValType::I32);

    {
        let mut body = builder.func_body();

        body.local_get(len).unop(UnaryOp::I32Eqz);
        body.if_else(None, |then_body| { then_body.instr(Return {}); }, |_| {});

        body.local_get(addr)
            .i32_const(page_mask)
            .binop(BinaryOp::I32And)
            .local_set(current);

        body.local_get(addr)
            .local_get(len)
            .binop(BinaryOp::I32Add)
            .local_set(end_addr);

        body.loop_(None, |lp| {
            let loop_id = lp.id();
            lp.local_get(current).call(check_fn);
            lp.local_get(current)
                .i32_const(page_size as i32)
                .binop(BinaryOp::I32Add)
                .local_set(current);
            lp.local_get(current)
                .local_get(end_addr)
                .binop(BinaryOp::I32LtU)
                .instr(BrIf { block: loop_id });
        });
    }

    builder.finish(vec![addr, len], &mut module.funcs)
}

// ---------------------------------------------------------------------------
// Codegen helpers for byte-per-page bitmap
// ---------------------------------------------------------------------------

/// Emit: entry_addr = (effective_addr >> page_shift) * bytes_per_page
fn emit_entry_addr(
    body: &mut InstrSeqBuilder,
    effective_addr: LocalId,
    page_shift: u32,
    bpp: u32,
    entry_addr: LocalId,
) {
    body.local_get(effective_addr)
        .i32_const(page_shift as i32)
        .binop(BinaryOp::I32ShrU);
    if bpp > 1 {
        if bpp.is_power_of_two() {
            body.i32_const(bpp.trailing_zeros() as i32)
                .binop(BinaryOp::I32Shl);
        } else {
            body.i32_const(bpp as i32)
                .binop(BinaryOp::I32Mul);
        }
    }
    body.local_set(entry_addr);
}

/// Push the effective bitmap address for a given entry_addr + byte offset.
fn emit_bitmap_addr(
    body: &mut InstrSeqBuilder,
    entry_addr: LocalId,
    global: Option<GlobalId>,
) {
    body.local_get(entry_addr);
    if let Some(g) = global {
        body.instr(GlobalGet { global: g })
            .binop(BinaryOp::I32Add);
    }
}

fn bitmap_memarg(bitmap: &BitmapInfo, byte_offset: u32) -> MemArg {
    MemArg {
        align: 1,
        offset: if bitmap.bitmap_base_global.is_some() {
            byte_offset as u64
        } else {
            bitmap.base_offset as u64 + byte_offset as u64
        },
    }
}

/// Emit: if bitmap[entry_addr + present_off] == 0: call fault_fn(page_addr, is_store)
fn emit_present_check(
    body: &mut InstrSeqBuilder,
    entry_addr: LocalId,
    present_off: u32,
    page_shift: u32,
    bpp: u32,
    is_store: bool,
    fault_fn: FunctionId,
    bitmap: &BitmapInfo,
) {
    emit_bitmap_addr(body, entry_addr, bitmap.bitmap_base_global);
    body.instr(Load {
        memory: bitmap.bitmap_memory,
        kind: LoadKind::I32_8 { kind: ExtendedLoad::ZeroExtend },
        arg: bitmap_memarg(bitmap, present_off),
    });
    body.unop(UnaryOp::I32Eqz);

    let is_store_val = if is_store { 1 } else { 0 };
    let ps = page_shift;
    let bytes = bpp;
    body.if_else(
        None,
        |then_body| {
            // page_addr = entry_addr / bpp << page_shift
            then_body.local_get(entry_addr);
            if bytes > 1 {
                if bytes.is_power_of_two() {
                    then_body
                        .i32_const(bytes.trailing_zeros() as i32)
                        .binop(BinaryOp::I32ShrU);
                } else {
                    then_body
                        .i32_const(bytes as i32)
                        .binop(BinaryOp::I32DivU);
                }
            }
            then_body
                .i32_const(ps as i32)
                .binop(BinaryOp::I32Shl)
                .i32_const(is_store_val)
                .call(fault_fn);
        },
        |_| {},
    );
}

/// Emit: if bitmap[entry_addr + writable_off] == 0: call wp_fault_fn(page_addr)
fn emit_writable_check(
    body: &mut InstrSeqBuilder,
    entry_addr: LocalId,
    writable_off: u32,
    page_shift: u32,
    bpp: u32,
    wp_fault_fn: FunctionId,
    bitmap: &BitmapInfo,
) {
    emit_bitmap_addr(body, entry_addr, bitmap.bitmap_base_global);
    body.instr(Load {
        memory: bitmap.bitmap_memory,
        kind: LoadKind::I32_8 { kind: ExtendedLoad::ZeroExtend },
        arg: bitmap_memarg(bitmap, writable_off),
    });
    body.unop(UnaryOp::I32Eqz);

    let ps = page_shift;
    let bytes = bpp;
    body.if_else(
        None,
        |then_body| {
            then_body.local_get(entry_addr);
            if bytes > 1 {
                if bytes.is_power_of_two() {
                    then_body
                        .i32_const(bytes.trailing_zeros() as i32)
                        .binop(BinaryOp::I32ShrU);
                } else {
                    then_body
                        .i32_const(bytes as i32)
                        .binop(BinaryOp::I32DivU);
                }
            }
            then_body
                .i32_const(ps as i32)
                .binop(BinaryOp::I32Shl)
                .call(wp_fault_fn);
        },
        |_| {},
    );
}

/// Emit: bitmap[entry_addr + byte_off] = 1
fn emit_byte_set(
    body: &mut InstrSeqBuilder,
    entry_addr: LocalId,
    byte_off: u32,
    bitmap: &BitmapInfo,
) {
    emit_bitmap_addr(body, entry_addr, bitmap.bitmap_base_global);
    body.i32_const(1);
    body.instr(Store {
        memory: bitmap.bitmap_memory,
        kind: StoreKind::I32_8 { atomic: false },
        arg: bitmap_memarg(bitmap, byte_off),
    });
}

// ---------------------------------------------------------------------------
// Flat codegen helpers (for Vec<Instr> in inline barriers)
// ---------------------------------------------------------------------------

/// Emit slow-path code to push page_addr from saved entry_addr.
/// page_addr = (entry_addr / bpp) << page_shift
fn push_page_addr_from_entry(
    instrs: &mut Vec<Instr>,
    entry_addr: LocalId,
    bpp: u32,
    page_shift: u32,
) {
    instrs.push(Instr::LocalGet(LocalGet { local: entry_addr }));
    if bpp > 1 {
        if bpp.is_power_of_two() {
            instrs.push(Instr::Const(Const { value: Value::I32(bpp.trailing_zeros() as i32) }));
            instrs.push(Instr::Binop(Binop { op: BinaryOp::I32ShrU }));
        } else {
            instrs.push(Instr::Const(Const { value: Value::I32(bpp as i32) }));
            instrs.push(Instr::Binop(Binop { op: BinaryOp::I32DivU }));
        }
    }
    instrs.push(Instr::Const(Const { value: Value::I32(page_shift as i32) }));
    instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Shl }));
}

fn push_bitmap_addr(instrs: &mut Vec<Instr>, entry_addr: LocalId, global: Option<GlobalId>) {
    instrs.push(Instr::LocalGet(LocalGet { local: entry_addr }));
    if let Some(g) = global {
        instrs.push(Instr::GlobalGet(GlobalGet { global: g }));
        instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
}

fn push_bitmap_load(
    instrs: &mut Vec<Instr>,
    entry_addr: LocalId,
    byte_off: u32,
    bitmap: &BitmapInfo,
) {
    push_bitmap_addr(instrs, entry_addr, bitmap.bitmap_base_global);
    instrs.push(Instr::Load(Load {
        memory: bitmap.bitmap_memory,
        kind: LoadKind::I32_8 { kind: ExtendedLoad::ZeroExtend },
        arg: bitmap_memarg(bitmap, byte_off),
    }));
}

fn push_bitmap_set(
    instrs: &mut Vec<Instr>,
    entry_addr: LocalId,
    byte_off: u32,
    bitmap: &BitmapInfo,
) {
    push_bitmap_addr(instrs, entry_addr, bitmap.bitmap_base_global);
    instrs.push(Instr::Const(Const { value: Value::I32(1) }));
    instrs.push(Instr::Store(Store {
        memory: bitmap.bitmap_memory,
        kind: StoreKind::I32_8 { atomic: false },
        arg: bitmap_memarg(bitmap, byte_off),
    }));
}

// ---------------------------------------------------------------------------
// Function instrumentation
// ---------------------------------------------------------------------------

enum RewriteKind {
    Flat(Vec<Instr>),
    Inline {
        pre: Vec<Instr>,
        slow_path: Vec<Instr>,
        post: Vec<Instr>,
    },
}

type Rewrite = (InstrSeqId, usize, RewriteKind);

fn instrument_function(
    module: &mut Module,
    func_id: FunctionId,
    config: &TransformConfig,
    bitmap: &BitmapInfo,
    helpers: &Helpers,
    scratches: &ScratchLocals,
    imports: &UffdImports,
) -> anyhow::Result<()> {
    let func = module.funcs.get(func_id);
    let local_func = match &func.kind {
        walrus::FunctionKind::Local(f) => f,
        _ => return Ok(()),
    };

    let entry = local_func.entry_block();
    let mut rewrites = Vec::new();
    collect_rewrites(local_func, entry, config, bitmap, helpers, scratches, imports, &mut rewrites)?;

    if rewrites.is_empty() {
        return Ok(());
    }

    let func = module.funcs.get_mut(func_id);
    let local_func = match &mut func.kind {
        walrus::FunctionKind::Local(f) => f,
        _ => unreachable!(),
    };
    apply_rewrites(local_func, rewrites);

    Ok(())
}

fn collect_rewrites(
    func: &walrus::LocalFunction,
    seq_id: InstrSeqId,
    config: &TransformConfig,
    bitmap: &BitmapInfo,
    helpers: &Helpers,
    scratches: &ScratchLocals,
    imports: &UffdImports,
    rewrites: &mut Vec<Rewrite>,
) -> anyhow::Result<()> {
    let seq = func.block(seq_id);
    let instrs: Vec<_> = seq
        .instrs
        .iter()
        .enumerate()
        .map(|(i, (instr, _))| (i, instr.clone()))
        .collect();

    for (idx, instr) in &instrs {
        match instr {
            Instr::Block(Block { seq }) | Instr::Loop(Loop { seq }) => {
                collect_rewrites(func, *seq, config, bitmap, helpers, scratches, imports, rewrites)?;
            }
            Instr::IfElse(IfElse { consequent, alternative }) => {
                collect_rewrites(func, *consequent, config, bitmap, helpers, scratches, imports, rewrites)?;
                collect_rewrites(func, *alternative, config, bitmap, helpers, scratches, imports, rewrites)?;
            }
            _ => {}
        }

        match instr {
            Instr::Load(load)
                if load.memory == bitmap.main_memory && helpers.check_read.is_some() =>
            {
                let rw = make_inline_load(load, config, bitmap, imports, scratches);
                rewrites.push((seq_id, *idx, rw));
            }
            Instr::Store(store) if store.memory == bitmap.main_memory => {
                let rw = make_inline_store(store, config, bitmap, helpers, imports, scratches)?;
                rewrites.push((seq_id, *idx, rw));
            }
            Instr::MemoryGrow(_mg) if _mg.memory == bitmap.main_memory => {
                rewrites.push((seq_id, *idx, RewriteKind::Flat(vec![Instr::Call(Call { func: imports.grow })])));
            }
            Instr::MemoryFill(mf) if mf.memory == bitmap.main_memory => {
                rewrites.push((seq_id, *idx, RewriteKind::Flat(
                    make_fill_replacement(bitmap, helpers, scratches))));
            }
            Instr::MemoryCopy(mc)
                if mc.dst == bitmap.main_memory
                    || (mc.src == bitmap.main_memory && helpers.check_read_range.is_some()) =>
            {
                rewrites.push((seq_id, *idx, RewriteKind::Flat(
                    make_copy_replacement(mc, bitmap, helpers, scratches))));
            }
            Instr::MemoryInit(mi) if mi.memory == bitmap.main_memory => {
                rewrites.push((seq_id, *idx, RewriteKind::Flat(
                    make_init_replacement(mi, bitmap, helpers, scratches))));
            }
            _ => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Inline barrier generators
// ---------------------------------------------------------------------------

fn make_inline_load(
    load: &Load,
    config: &TransformConfig,
    bitmap: &BitmapInfo,
    imports: &UffdImports,
    scratches: &ScratchLocals,
) -> RewriteKind {
    let shift = bitmap.memory_shift;
    let effective_offset = (load.arg.offset as u32).wrapping_add(shift);
    let layout = PageLayout::new(&config.features);
    let bpp = layout.bytes_per_page;
    let page_shift = config.page_shift();
    let ea = scratches.entry_addr;
    let global = bitmap.bitmap_base_global;

    let mut pre = Vec::new();
    let mut slow_path = Vec::new();
    let mut post = Vec::new();

    // Stack: [base_addr]
    pre.push(Instr::LocalTee(LocalTee { local: scratches.base_addr }));

    // Compute entry_addr = (addr + offset) >> page_shift [* bpp].
    // Keep result on stack via tee; feed directly into bitmap load.
    if effective_offset != 0 {
        pre.push(Instr::Const(Const { value: Value::I32(effective_offset as i32) }));
        pre.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
    pre.push(Instr::Const(Const { value: Value::I32(page_shift as i32) }));
    pre.push(Instr::Binop(Binop { op: BinaryOp::I32ShrU }));
    if bpp > 1 {
        if bpp.is_power_of_two() {
            pre.push(Instr::Const(Const { value: Value::I32(bpp.trailing_zeros() as i32) }));
            pre.push(Instr::Binop(Binop { op: BinaryOp::I32Shl }));
        } else {
            pre.push(Instr::Const(Const { value: Value::I32(bpp as i32) }));
            pre.push(Instr::Binop(Binop { op: BinaryOp::I32Mul }));
        }
    }
    // Stack: [entry_addr]. Tee to save for slow path / post, keep on stack for load.
    pre.push(Instr::LocalTee(LocalTee { local: ea }));

    if let (Some(present_off), Some(fault_fn)) = (layout.present, imports.fault) {
        // Stack: [entry_addr]. Add global base if needed, then load.
        if let Some(g) = global {
            pre.push(Instr::GlobalGet(GlobalGet { global: g }));
            pre.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
        }
        pre.push(Instr::Load(Load {
            memory: bitmap.bitmap_memory,
            kind: LoadKind::I32_8 { kind: ExtendedLoad::ZeroExtend },
            arg: bitmap_memarg(bitmap, present_off),
        }));
        pre.push(Instr::Unop(Unop { op: UnaryOp::I32Eqz }));

        // Slow path: recompute page_addr from saved entry_addr.
        push_page_addr_from_entry(&mut slow_path, ea, bpp, page_shift);
        slow_path.push(Instr::Const(Const { value: Value::I32(0) })); // is_store = false
        slow_path.push(Instr::Call(Call { func: fault_fn }));
    } else {
        // Drop entry_addr from stack, push 0 (never fault).
        pre.push(Instr::Drop(Drop {}));
        pre.push(Instr::Const(Const { value: Value::I32(0) }));
    }

    if let Some(accessed_off) = layout.accessed {
        push_bitmap_set(&mut post, ea, accessed_off, bitmap);
    }

    post.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
    post.push(Instr::Load(Load {
        memory: load.memory,
        kind: load.kind,
        arg: MemArg { align: load.arg.align, offset: load.arg.offset + shift as u64 },
    }));

    RewriteKind::Inline { pre, slow_path, post }
}

fn make_inline_store(
    store: &Store,
    config: &TransformConfig,
    bitmap: &BitmapInfo,
    helpers: &Helpers,
    imports: &UffdImports,
    scratches: &ScratchLocals,
) -> anyhow::Result<RewriteKind> {
    let shift = bitmap.memory_shift;
    let effective_offset = (store.arg.offset as u32).wrapping_add(shift);
    let layout = PageLayout::new(&config.features);
    let bpp = layout.bytes_per_page;
    let page_shift = config.page_shift();
    let val_local = scratches.val_for_store_kind(&store.kind)?;
    let ea = scratches.entry_addr;
    let has_present = layout.present.is_some() && imports.fault.is_some();
    let needs_set = layout.accessed.is_some() || layout.dirty.is_some();

    // For configs without a present check, fall back to calling the helper
    // (only passive tracking — the function call is fine since there's no
    // hot-path branch to skip).
    if !has_present && needs_set {
        let mut instrs = Vec::new();
        instrs.push(Instr::LocalSet(LocalSet { local: val_local }));
        instrs.push(Instr::LocalTee(LocalTee { local: scratches.base_addr }));
        if effective_offset != 0 {
            instrs.push(Instr::Const(Const { value: Value::I32(effective_offset as i32) }));
            instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
        }
        instrs.push(Instr::Call(Call { func: helpers.check_write }));
        instrs.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
        instrs.push(Instr::LocalGet(LocalGet { local: val_local }));
        instrs.push(Instr::Store(Store {
            memory: store.memory, kind: store.kind,
            arg: MemArg { align: store.arg.align, offset: store.arg.offset + shift as u64 },
        }));
        return Ok(RewriteKind::Flat(instrs));
    }

    let mut pre = Vec::new();
    let mut slow_path = Vec::new();
    let mut post = Vec::new();
    let global = bitmap.bitmap_base_global;

    // Stack: [base_addr, value]
    pre.push(Instr::LocalSet(LocalSet { local: val_local }));
    pre.push(Instr::LocalTee(LocalTee { local: scratches.base_addr }));

    // Compute entry_addr, keep on stack via tee.
    if effective_offset != 0 {
        pre.push(Instr::Const(Const { value: Value::I32(effective_offset as i32) }));
        pre.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
    pre.push(Instr::Const(Const { value: Value::I32(page_shift as i32) }));
    pre.push(Instr::Binop(Binop { op: BinaryOp::I32ShrU }));
    if bpp > 1 {
        if bpp.is_power_of_two() {
            pre.push(Instr::Const(Const { value: Value::I32(bpp.trailing_zeros() as i32) }));
            pre.push(Instr::Binop(Binop { op: BinaryOp::I32Shl }));
        } else {
            pre.push(Instr::Const(Const { value: Value::I32(bpp as i32) }));
            pre.push(Instr::Binop(Binop { op: BinaryOp::I32Mul }));
        }
    }
    pre.push(Instr::LocalTee(LocalTee { local: ea }));

    if let (Some(present_off), Some(fault_fn)) = (layout.present, imports.fault) {
        // Stack: [entry_addr]. Load bitmap byte directly.
        if let Some(g) = global {
            pre.push(Instr::GlobalGet(GlobalGet { global: g }));
            pre.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
        }
        pre.push(Instr::Load(Load {
            memory: bitmap.bitmap_memory,
            kind: LoadKind::I32_8 { kind: ExtendedLoad::ZeroExtend },
            arg: bitmap_memarg(bitmap, present_off),
        }));
        pre.push(Instr::Unop(Unop { op: UnaryOp::I32Eqz }));

        push_page_addr_from_entry(&mut slow_path, ea, bpp, page_shift);
        slow_path.push(Instr::Const(Const { value: Value::I32(1) })); // is_store = true
        slow_path.push(Instr::Call(Call { func: fault_fn }));
    } else {
        // Drop entry_addr from stack, push 0 (never fault).
        pre.push(Instr::Drop(Drop {}));
        pre.push(Instr::Const(Const { value: Value::I32(0) }));
    }

    // Set accessed + dirty bytes.
    if let Some(accessed_off) = layout.accessed {
        push_bitmap_set(&mut post, ea, accessed_off, bitmap);
    }
    if let Some(dirty_off) = layout.dirty {
        push_bitmap_set(&mut post, ea, dirty_off, bitmap);
    }

    // Restore and do original store.
    post.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
    post.push(Instr::LocalGet(LocalGet { local: val_local }));
    post.push(Instr::Store(Store {
        memory: store.memory, kind: store.kind,
        arg: MemArg { align: store.arg.align, offset: store.arg.offset + shift as u64 },
    }));

    Ok(RewriteKind::Inline { pre, slow_path, post })
}

// ---------------------------------------------------------------------------
// Bulk memory op replacements (use function calls via helpers)
// ---------------------------------------------------------------------------

fn make_fill_replacement(
    bitmap: &BitmapInfo,
    helpers: &Helpers,
    scratches: &ScratchLocals,
) -> Vec<Instr> {
    let shift = bitmap.memory_shift;
    let mut instrs = Vec::new();

    instrs.push(Instr::LocalSet(LocalSet { local: scratches.len }));
    instrs.push(Instr::LocalSet(LocalSet { local: scratches.val_i32 }));
    instrs.push(Instr::LocalSet(LocalSet { local: scratches.base_addr }));

    instrs.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
    if shift != 0 {
        instrs.push(Instr::Const(Const { value: Value::I32(shift as i32) }));
        instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
    instrs.push(Instr::LocalGet(LocalGet { local: scratches.len }));
    instrs.push(Instr::Call(Call { func: helpers.check_write_range }));

    instrs.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
    if shift != 0 {
        instrs.push(Instr::Const(Const { value: Value::I32(shift as i32) }));
        instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
    instrs.push(Instr::LocalGet(LocalGet { local: scratches.val_i32 }));
    instrs.push(Instr::LocalGet(LocalGet { local: scratches.len }));
    instrs.push(Instr::MemoryFill(MemoryFill { memory: bitmap.main_memory }));

    instrs
}

fn make_copy_replacement(
    mc: &MemoryCopy,
    bitmap: &BitmapInfo,
    helpers: &Helpers,
    scratches: &ScratchLocals,
) -> Vec<Instr> {
    let shift = bitmap.memory_shift;
    let mut instrs = Vec::new();

    instrs.push(Instr::LocalSet(LocalSet { local: scratches.len }));
    instrs.push(Instr::LocalSet(LocalSet { local: scratches.val_i32 })); // src
    instrs.push(Instr::LocalSet(LocalSet { local: scratches.base_addr })); // dest

    if mc.dst == bitmap.main_memory {
        instrs.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
        if shift != 0 {
            instrs.push(Instr::Const(Const { value: Value::I32(shift as i32) }));
            instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
        }
        instrs.push(Instr::LocalGet(LocalGet { local: scratches.len }));
        instrs.push(Instr::Call(Call { func: helpers.check_write_range }));
    }

    if mc.src == bitmap.main_memory && helpers.check_read_range.is_some() {
        instrs.push(Instr::LocalGet(LocalGet { local: scratches.val_i32 }));
        if shift != 0 {
            instrs.push(Instr::Const(Const { value: Value::I32(shift as i32) }));
            instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
        }
        instrs.push(Instr::LocalGet(LocalGet { local: scratches.len }));
        instrs.push(Instr::Call(Call { func: helpers.check_read_range.unwrap() }));
    }

    instrs.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
    if shift != 0 && mc.dst == bitmap.main_memory {
        instrs.push(Instr::Const(Const { value: Value::I32(shift as i32) }));
        instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
    instrs.push(Instr::LocalGet(LocalGet { local: scratches.val_i32 }));
    if shift != 0 && mc.src == bitmap.main_memory {
        instrs.push(Instr::Const(Const { value: Value::I32(shift as i32) }));
        instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
    instrs.push(Instr::LocalGet(LocalGet { local: scratches.len }));
    instrs.push(Instr::MemoryCopy(MemoryCopy { src: mc.src, dst: mc.dst }));

    instrs
}

fn make_init_replacement(
    mi: &MemoryInit,
    bitmap: &BitmapInfo,
    helpers: &Helpers,
    scratches: &ScratchLocals,
) -> Vec<Instr> {
    let shift = bitmap.memory_shift;
    let mut instrs = Vec::new();

    instrs.push(Instr::LocalSet(LocalSet { local: scratches.len }));
    instrs.push(Instr::LocalSet(LocalSet { local: scratches.val_i32 })); // src_offset
    instrs.push(Instr::LocalSet(LocalSet { local: scratches.base_addr })); // dest

    instrs.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
    if shift != 0 {
        instrs.push(Instr::Const(Const { value: Value::I32(shift as i32) }));
        instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
    instrs.push(Instr::LocalGet(LocalGet { local: scratches.len }));
    instrs.push(Instr::Call(Call { func: helpers.check_write_range }));

    instrs.push(Instr::LocalGet(LocalGet { local: scratches.base_addr }));
    if shift != 0 {
        instrs.push(Instr::Const(Const { value: Value::I32(shift as i32) }));
        instrs.push(Instr::Binop(Binop { op: BinaryOp::I32Add }));
    }
    instrs.push(Instr::LocalGet(LocalGet { local: scratches.val_i32 }));
    instrs.push(Instr::LocalGet(LocalGet { local: scratches.len }));
    instrs.push(Instr::MemoryInit(MemoryInit { memory: mi.memory, data: mi.data }));

    instrs
}

// ---------------------------------------------------------------------------
// Apply rewrites
// ---------------------------------------------------------------------------

fn apply_rewrites(func: &mut walrus::LocalFunction, rewrites: Vec<Rewrite>) {
    let mut by_seq: HashMap<InstrSeqId, Vec<(usize, RewriteKind)>> = HashMap::new();
    for (seq_id, idx, replacement) in rewrites {
        by_seq.entry(seq_id).or_default().push((idx, replacement));
    }

    for (seq_id, mut edits) in by_seq {
        edits.sort_by_key(|(idx, _)| *idx);

        // Pre-create blocks for Inline rewrites.
        let block_ids: Vec<Option<(InstrSeqId, InstrSeqId)>> = edits
            .iter()
            .map(|(_, kind)| match kind {
                RewriteKind::Inline { slow_path, .. } => {
                    let slow = slow_path.clone();
                    let then_id = func.add_block(|id| {
                        let mut seq = walrus::ir::InstrSeq::new(id, InstrSeqType::Simple(None));
                        seq.instrs = slow.into_iter().map(|i| (i, Default::default())).collect();
                        seq
                    });
                    let else_id = func.add_block(|id| {
                        walrus::ir::InstrSeq::new(id, InstrSeqType::Simple(None))
                    });
                    Some((then_id, else_id))
                }
                RewriteKind::Flat(_) => None,
            })
            .collect();

        // Single-pass rebuild.
        let seq = func.block_mut(seq_id);
        let old_instrs = std::mem::take(&mut seq.instrs);
        let mut new_instrs = Vec::with_capacity(old_instrs.len() + edits.len() * 16);

        let mut edit_idx = 0;
        for (i, instr) in old_instrs.into_iter().enumerate() {
            if edit_idx < edits.len() && edits[edit_idx].0 == i {
                let (_, kind) = &edits[edit_idx];
                let blocks = &block_ids[edit_idx];
                match kind {
                    RewriteKind::Flat(instrs) => {
                        for instr in instrs {
                            new_instrs.push((instr.clone(), Default::default()));
                        }
                    }
                    RewriteKind::Inline { pre, post, .. } => {
                        let (then_id, else_id) = blocks.unwrap();
                        for instr in pre {
                            new_instrs.push((instr.clone(), Default::default()));
                        }
                        new_instrs.push((
                            Instr::IfElse(IfElse { consequent: then_id, alternative: else_id }),
                            Default::default(),
                        ));
                        for instr in post {
                            new_instrs.push((instr.clone(), Default::default()));
                        }
                    }
                }
                edit_idx += 1;
            } else {
                new_instrs.push(instr);
            }
        }
        let seq = func.block_mut(seq_id);
        seq.instrs = new_instrs;
    }
}
