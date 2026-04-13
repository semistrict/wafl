use std::sync::{Arc, Mutex};

use wafl::config::{BitmapMode, Features, TransformConfig};

const PYODIDE_WASM_URL: &str =
    "https://cdn.jsdelivr.net/pyodide/v0.29.3/full/pyodide.asm.wasm";

/// Helper: transform, validate, instantiate with standard uffd linker.
/// Returns (instance, store, fault_log).
/// The fault handler marks pages present in the bitmap.
fn setup_instance(
    wasm: &[u8],
    config: &TransformConfig,
) -> (
    wasmtime::Instance,
    wasmtime::Store<()>,
    Arc<Mutex<Vec<(i32, i32)>>>,
) {
    let transformed = wafl::transform(wasm, config).expect("transform failed");
    wasmparser::Validator::new()
        .validate_all(&transformed)
        .expect("invalid wasm");

    let engine = wasmtime::Engine::default();
    let module = wasmtime::Module::new(&engine, &transformed).expect("compile failed");

    let fault_log: Arc<Mutex<Vec<(i32, i32)>>> = Arc::new(Mutex::new(Vec::new()));
    let fault_log_clone = fault_log.clone();

    let page_size = config.page_size;
    let bpp = config.features.bytes_per_page();

    let mut store = wasmtime::Store::new(&engine, ());
    let mut linker = wasmtime::Linker::new(&engine);

    linker
        .func_wrap(
            "uffd",
            "__uffd_fault",
            move |mut caller: wasmtime::Caller<'_, ()>, page_addr: i32, is_store: i32| {
                fault_log_clone.lock().unwrap().push((page_addr, is_store));
                let bitmap = caller
                    .get_export("__uffd_bitmap")
                    .and_then(|e| e.into_memory());
                if let Some(bitmap) = bitmap {
                    let data = bitmap.data_mut(&mut caller);
                    let page_index = (page_addr as u32) / page_size;
                    // Present byte is at page_index * bpp + 0.
                    let byte_idx = (page_index * bpp) as usize;
                    if byte_idx < data.len() {
                        data[byte_idx] = 1;
                    }
                }
            },
        )
        .expect("link __uffd_fault");

    // wp_fault: just log, don't change bitmap (may not be needed, ignore error)
    let _ = linker.func_wrap("uffd", "__uffd_wp_fault", |_page_addr: i32| {});

    linker
        .func_wrap("uffd", "__uffd_grow", |_delta: i32| -> i32 { -1 })
        .expect("link __uffd_grow");

    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate failed");

    (instance, store, fault_log)
}

/// Build a minimal wasm module that stores 42 at address 0, then loads it back.
fn make_test_module() -> Vec<u8> {
    use wasm_encoder::*;

    let mut module = Module::new();

    // Type section: one function type () -> i32
    let mut types = TypeSection::new();
    types.ty().function(vec![], vec![ValType::I32]);
    module.section(&types);

    // Function section: one function of type 0
    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);

    // Memory section: 1 page (64 KiB)
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: Some(10),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);

    // Export section: export "test" function and "memory"
    let mut exports = ExportSection::new();
    exports.export("test", ExportKind::Func, 0);
    exports.export("memory", ExportKind::Memory, 0);
    module.section(&exports);

    // Code section
    let mut codes = CodeSection::new();
    let mut func = Function::new(vec![]);
    // i32.const 0 (address)
    func.instruction(&Instruction::I32Const(0));
    // i32.const 42 (value)
    func.instruction(&Instruction::I32Const(42));
    // i32.store offset=0 align=2
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    // i32.const 0 (address)
    func.instruction(&Instruction::I32Const(0));
    // i32.load offset=0 align=2
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    // end
    func.instruction(&Instruction::End);
    codes.function(&func);
    module.section(&codes);

    module.finish()
}

/// Build a wasm module that calls memory.grow.
fn make_grow_module() -> Vec<u8> {
    use wasm_encoder::*;

    let mut module = Module::new();

    // () -> i32
    let mut types = TypeSection::new();
    types.ty().function(vec![], vec![ValType::I32]);
    module.section(&types);

    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);

    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: Some(10),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);

    let mut exports = ExportSection::new();
    exports.export("grow_test", ExportKind::Func, 0);
    exports.export("memory", ExportKind::Memory, 0);
    module.section(&exports);

    let mut codes = CodeSection::new();
    let mut func = Function::new(vec![]);
    // memory.grow(1)
    func.instruction(&Instruction::I32Const(1));
    func.instruction(&Instruction::MemoryGrow(0));
    func.instruction(&Instruction::End);
    codes.function(&func);
    module.section(&codes);

    module.finish()
}

#[test]
fn missing_fault_fires_on_first_access() {
    let original = make_test_module();

    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: false,
    };

    let transformed = wafl::transform(&original, &config).expect("transform failed");

    // Validate the transformed module parses.
    wasmparser::Validator::new().validate_all(&transformed).expect("invalid wasm");

    // Run in wasmtime and verify faults.
    let engine = wasmtime::Engine::default();
    let module = wasmtime::Module::new(&engine, &transformed).expect("compile failed");

    let fault_log: Arc<Mutex<Vec<(i32, i32)>>> = Arc::new(Mutex::new(Vec::new()));
    let fault_log_clone = fault_log.clone();

    let mut store = wasmtime::Store::new(&engine, ());
    let mut linker = wasmtime::Linker::new(&engine);

    linker
        .func_wrap(
            "uffd",
            "__uffd_fault",
            move |mut caller: wasmtime::Caller<'_, ()>, page_addr: i32, is_store: i32| {
                fault_log_clone
                    .lock().unwrap()
                    .push((page_addr, is_store));

                // Mark the page as present in the bitmap memory.
                // The bitmap is exported as __uffd_bitmap.
                let bitmap = caller
                    .get_export("__uffd_bitmap")
                    .expect("no __uffd_bitmap export")
                    .into_memory()
                    .expect("__uffd_bitmap is not a memory");
                let data = bitmap.data_mut(&mut caller);
                // For 1 bit per page at 4K pages:
                // page_index = page_addr / 4096
                // byte = page_index / 8, bit = page_index % 8
                let page_index = (page_addr as u32) / 4096;
                let byte_idx = (page_index / 8) as usize;
                let bit = page_index % 8;
                if byte_idx < data.len() {
                    data[byte_idx] |= 1 << bit;
                }
            },
        )
        .expect("link __uffd_fault");

    linker
        .func_wrap("uffd", "__uffd_grow", |_delta: i32| -> i32 { -1 })
        .expect("link __uffd_grow");

    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate failed");

    let test_fn = instance
        .get_typed_func::<(), i32>(&mut store, "test")
        .expect("get test func");

    let result = test_fn.call(&mut store, ()).expect("call test");

    // The store to page 0 should trigger a fault (is_store=1).
    // The load from page 0 should NOT trigger another fault (page is now present).
    let faults = fault_log.lock().unwrap();
    assert_eq!(faults.len(), 1, "expected exactly 1 fault, got {:?}", *faults);
    assert_eq!(faults[0].0, 0, "fault should be on page_addr 0");
    assert_eq!(faults[0].1, 1, "first access is a store (is_store=1)");

    // The loaded value should be 42.
    assert_eq!(result, 42);
}

#[test]
fn memory_grow_is_intercepted() {
    let original = make_grow_module();

    let config = TransformConfig::default();
    let transformed = wafl::transform(&original, &config).expect("transform failed");

    wasmparser::Validator::new().validate_all(&transformed).expect("invalid wasm");

    let engine = wasmtime::Engine::default();
    let module = wasmtime::Module::new(&engine, &transformed).expect("compile failed");

    let grow_called = Arc::new(Mutex::new(false));
    let grow_called_clone = grow_called.clone();

    let mut store = wasmtime::Store::new(&engine, ());
    let mut linker = wasmtime::Linker::new(&engine);

    linker
        .func_wrap(
            "uffd",
            "__uffd_fault",
            |_page_addr: i32, _is_store: i32| {},
        )
        .expect("link __uffd_fault");

    linker
        .func_wrap("uffd", "__uffd_grow", move |_delta: i32| -> i32 {
            *grow_called_clone.lock().unwrap() = true;
            1 // return old size = 1 page
        })
        .expect("link __uffd_grow");

    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate failed");

    let grow_fn = instance
        .get_typed_func::<(), i32>(&mut store, "grow_test")
        .expect("get grow_test func");

    let result = grow_fn.call(&mut store, ()).expect("call grow_test");

    assert!(*grow_called.lock().unwrap(), "memory.grow should call __uffd_grow");
    assert_eq!(result, 1, "__uffd_grow returned 1 (old size)");
}

// ---------------------------------------------------------------------------
// Bug-evincing tests
// ---------------------------------------------------------------------------

/// Bug 1: BitLayout::from_config doesn't increment pos for the dirty bit,
/// so bits_per_page is 1 instead of 2 when missing + passive_write_tracking
/// are both enabled. This causes page 1's present-bit check to alias with
/// page 0's dirty bit, making page 1 appear present when it's not.
#[test]
fn bug_dirty_bit_not_counted_in_bits_per_page() {
    use wasm_encoder::*;

    // Module that stores to page 0 then page 1.
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function(vec![], vec![]);
    module.section(&types);

    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);

    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: Some(10),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);

    let mut exports = ExportSection::new();
    exports.export("test", ExportKind::Func, 0);
    exports.export("memory", ExportKind::Memory, 0);
    module.section(&exports);

    let mut codes = CodeSection::new();
    let mut func = Function::new(vec![]);
    // Store to page 0 (addr 0)
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::I32Const(1));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    // Store to page 1 (addr 4096)
    func.instruction(&Instruction::I32Const(4096));
    func.instruction(&Instruction::I32Const(2));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::End);
    codes.function(&func);
    module.section(&codes);
    let original = module.finish();

    // Enable missing + passive_write_tracking.
    // Features::bits_per_page() = 2 (present + dirty) — used to size the bitmap.
    // BitLayout::bits_per_page = 1 (bug: dirty doesn't increment pos) — used in codegen.
    // With bpp=1: page 0 present=bit 0, page 0 dirty=bit 1, page 1 present=bit 1.
    // Page 1's present check aliases with page 0's dirty bit → page 1 appears present.
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            write_protect: false,
            passive_read_tracking: false,
            passive_write_tracking: true,
        },
        stores_only: false,
    };

    let (instance, mut store, fault_log) = setup_instance(&original, &config);

    let test_fn = instance
        .get_typed_func::<(), ()>(&mut store, "test")
        .expect("get test func");
    test_fn.call(&mut store, ()).expect("call test");

    let faults = fault_log.lock().unwrap();
    // Both pages should fault (page 0 store, page 1 store).
    // Bug: page 1 never faults because its present-bit check reads page 0's
    // dirty bit (both at bit_index=1 due to wrong bits_per_page stride).
    assert_eq!(
        faults.len(),
        2,
        "both pages should fault, but page 1 is skipped because its present \
         bit aliases with page 0's dirty bit (BitLayout bits_per_page bug). \
         Got: {:?}",
        *faults
    );
}

/// Bug 2: check_write doesn't set the accessed bit.
/// If passive_read_tracking is enabled, stores should count as accesses too,
/// but the check_write helper only sets the dirty bit (if enabled), not accessed.
#[test]
fn bug_writes_not_tracked_by_passive_read_tracker() {
    use wasm_encoder::*;

    // Module that only does a store (no loads).
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function(vec![], vec![]);
    module.section(&types);

    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);

    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: Some(10),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);

    let mut exports = ExportSection::new();
    exports.export("test", ExportKind::Func, 0);
    exports.export("memory", ExportKind::Memory, 0);
    module.section(&exports);

    let mut codes = CodeSection::new();
    let mut func = Function::new(vec![]);
    // Store to page 0
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::I32Const(99));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::End);
    codes.function(&func);
    module.section(&codes);
    let original = module.finish();

    // Enable missing + passive_read_tracking.
    // bits_per_page = 2: bit 0 = present, bit 1 = accessed.
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            write_protect: false,
            passive_read_tracking: true,
            passive_write_tracking: false,
        },
        stores_only: false,
    };

    let (instance, mut store, _fault_log) = setup_instance(&original, &config);

    let test_fn = instance
        .get_typed_func::<(), ()>(&mut store, "test")
        .expect("get test func");
    test_fn.call(&mut store, ()).expect("call test");

    let bitmap = instance
        .get_export(&mut store, "__uffd_bitmap")
        .expect("no bitmap")
        .into_memory()
        .expect("not memory");
    let data = bitmap.data(&store);

    // bytes_per_page=2: page 0 has present at byte 0, accessed at byte 1.
    let present = data[0] != 0;
    let accessed = data[1] != 0;

    assert!(present, "present bit should be set by fault handler");
    assert!(
        accessed,
        "accessed bit should be set for a store — \
         check_write doesn't set the accessed bit, only check_read does"
    );
}

/// Bug 4: SameMemoryHigh bitmap gets clobbered by user stores.
/// The bitmap is placed right after initial memory (base_offset = original_bytes).
/// After memory.grow, the module accesses "new" addresses that overlap the bitmap.
/// An i32.store at address 65536 zeros 4 bytes of bitmap, clobbering present bits.
#[test]
fn bug_same_memory_high_bitmap_clobbered_by_grow() {
    use wasm_encoder::*;

    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function(vec![], vec![ValType::I32]);
    module.section(&types);

    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);

    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: Some(10),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);

    let mut exports = ExportSection::new();
    exports.export("test", ExportKind::Func, 0);
    exports.export("memory", ExportKind::Memory, 0);
    module.section(&exports);

    let mut codes = CodeSection::new();
    let mut func = Function::new(vec![]);
    // Store 42 at page 0 — triggers fault, marks present in bitmap
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::I32Const(42));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    // Grow memory by 1 page — module thinks it now has 2 pages
    func.instruction(&Instruction::I32Const(1));
    func.instruction(&Instruction::MemoryGrow(0));
    func.instruction(&Instruction::Drop);
    // Store 0 at address 65536 — the "new" page from the module's perspective.
    // But this IS the bitmap (SameMemoryHigh base_offset = 65536).
    // The i32.store writes 4 zero bytes at 65536..65539, clobbering the bitmap.
    func.instruction(&Instruction::I32Const(65536));
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::I32Store(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    // Load from page 0 — should NOT fault (page 0 is still present).
    // But the bitmap was clobbered, so page 0 appears not-present → re-faults.
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::End);
    codes.function(&func);
    module.section(&codes);
    let original = module.finish();

    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SameMemoryHigh,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: false,
    };

    let transformed = wafl::transform(&original, &config).expect("transform failed");

    let engine = wasmtime::Engine::default();
    let wasm_module = wasmtime::Module::new(&engine, &transformed).expect("compile failed");
    let mut store = wasmtime::Store::new(&engine, ());
    let mut linker = wasmtime::Linker::new(&engine);

    let fault_log: Arc<Mutex<Vec<(i32, i32)>>> = Arc::new(Mutex::new(Vec::new()));
    let fault_log_clone = fault_log.clone();

    // Bitmap is 2 bytes (16 pages at 1 bit each).
    let bitmap_size: usize = 2;

    linker
        .func_wrap(
            "uffd",
            "__uffd_fault",
            move |mut caller: wasmtime::Caller<'_, ()>, page_addr: i32, is_store: i32| {
                fault_log_clone.lock().unwrap().push((page_addr, is_store));
                // Read the current bitmap base from the exported global.
                let global = caller
                    .get_export("__uffd_bitmap_base")
                    .expect("no __uffd_bitmap_base")
                    .into_global()
                    .expect("not a global");
                let bitmap_base = global.get(&mut caller).i32().unwrap() as usize;
                let memory = caller
                    .get_export("memory")
                    .expect("no memory")
                    .into_memory()
                    .expect("not memory");
                let data = memory.data_mut(&mut caller);
                let page_index = (page_addr as u32) / 4096;
                let byte_idx = bitmap_base + (page_index / 8) as usize;
                let bit = page_index % 8;
                if byte_idx < data.len() {
                    data[byte_idx] |= 1 << bit;
                }
            },
        )
        .expect("link __uffd_fault");

    {
        let bitmap_size = bitmap_size;
        linker
            .func_wrap(
                "uffd",
                "__uffd_grow",
                move |mut caller: wasmtime::Caller<'_, ()>, delta: i32| -> i32 {
                    let memory = caller
                        .get_export("memory")
                        .expect("no memory")
                        .into_memory()
                        .expect("not memory");
                    let global = caller
                        .get_export("__uffd_bitmap_base")
                        .expect("no __uffd_bitmap_base")
                        .into_global()
                        .expect("not a global");
                    let old_base = global.get(&mut caller).i32().unwrap() as usize;
                    let new_base = old_base + delta as usize * 65536;

                    let old_pages = memory.size(&caller) as i32;
                    memory
                        .grow(&mut caller, delta as u64)
                        .expect("grow failed");

                    // Relocate bitmap: copy from old_base to new_base, zero old.
                    let data = memory.data_mut(&mut caller);
                    data.copy_within(old_base..old_base + bitmap_size, new_base);
                    for b in &mut data[old_base..old_base + bitmap_size] {
                        *b = 0;
                    }

                    // Update the global.
                    global
                        .set(&mut caller, wasmtime::Val::I32(new_base as i32))
                        .expect("set global");

                    old_pages
                },
            )
            .expect("link __uffd_grow");
    }

    let instance = linker
        .instantiate(&mut store, &wasm_module)
        .expect("instantiate failed");

    let test_fn = instance
        .get_typed_func::<(), i32>(&mut store, "test")
        .expect("get test func");
    let result = test_fn.call(&mut store, ()).expect("call test");

    let faults = fault_log.lock().unwrap();
    // Correct behavior: 2 faults (page 0 store + page 16 store at addr 65536).
    // The final load from page 0 should NOT re-fault (still present).
    // Bug: the store at 65536 writes to the bitmap, zeroing page 0's present bit.
    // The load re-faults → 3 faults total.
    assert_eq!(
        faults.len(),
        2,
        "expected 2 faults (page 0 + page 16), but the store at address 65536 \
         clobbers the bitmap (SameMemoryHigh base_offset=65536), causing page 0 \
         to re-fault. Got: {:?}",
        *faults
    );
    assert_eq!(result, 42);
}

/// Bug 5: memory.copy / memory.fill bypass fault checking.
/// These bulk memory operations write to memory without going through
/// load/store instructions, so the instrumentation never fires.
#[test]
fn bug_memory_fill_bypasses_fault_check() {
    use wasm_encoder::*;

    // Module that does memory.fill(dest=0, val=0xAB, len=8), then loads from 0.
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function(vec![], vec![ValType::I32]);
    module.section(&types);

    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);

    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: Some(10),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);

    let mut exports = ExportSection::new();
    exports.export("test", ExportKind::Func, 0);
    exports.export("memory", ExportKind::Memory, 0);
    module.section(&exports);

    let mut codes = CodeSection::new();
    let mut func = Function::new(vec![]);
    // memory.fill(dest=0, val=0xAB, len=8)
    func.instruction(&Instruction::I32Const(0)); // dest
    func.instruction(&Instruction::I32Const(0xAB)); // val
    func.instruction(&Instruction::I32Const(8)); // len
    func.instruction(&Instruction::MemoryFill(0));
    // i32.load from address 0
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::I32Load(MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::End);
    codes.function(&func);
    module.section(&codes);
    let original = module.finish();

    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: false,
    };

    let (instance, mut store, fault_log) = setup_instance(&original, &config);

    let test_fn = instance
        .get_typed_func::<(), i32>(&mut store, "test")
        .expect("get test func");
    let result = test_fn.call(&mut store, ()).expect("call test");

    let faults = fault_log.lock().unwrap();
    // Correct behavior: memory.fill triggers a write fault for page 0 (is_store=1).
    // The fault handler marks page 0 present. The subsequent load sees it as
    // present and does NOT fault. Total: 1 fault with is_store=1.
    //
    // Bug: memory.fill is not instrumented, so no fault fires for the fill.
    // Only the load triggers a fault (is_store=0). Total: 1 fault with is_store=0.
    assert_eq!(faults.len(), 1, "expected 1 fault, got {:?}", *faults);
    assert_eq!(
        faults[0].1, 1,
        "the fault should come from memory.fill (is_store=1), not from the \
         load (is_store=0) — memory.fill bypasses instrumentation. Got: {:?}",
        *faults
    );
    assert_eq!(result, 0xABABABABu32 as i32);
}

// ---------------------------------------------------------------------------
// stores_only mode
// ---------------------------------------------------------------------------

/// In stores_only mode, loads bypass instrumentation entirely.
/// Only the store triggers a fault; the load goes through without checking.
#[test]
fn stores_only_skips_loads() {
    let original = make_test_module(); // store 42 at addr 0, load from addr 0

    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: true,
    };

    let (instance, mut store, fault_log) = setup_instance(&original, &config);

    let test_fn = instance
        .get_typed_func::<(), i32>(&mut store, "test")
        .expect("get test func");
    let result = test_fn.call(&mut store, ()).expect("call test");

    let faults = fault_log.lock().unwrap();
    // Only the store should fault (is_store=1). The load is not instrumented.
    assert_eq!(faults.len(), 1, "expected 1 fault, got {:?}", *faults);
    assert_eq!(faults[0].1, 1, "fault should be from store (is_store=1)");
    assert_eq!(result, 42);
}

/// stores_only produces a smaller binary than instrumenting both loads and stores.
#[test]
fn stores_only_reduces_overhead() {
    let original = make_test_module();

    let full_config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: false,
    };

    let stores_only_config = TransformConfig {
        stores_only: true,
        ..full_config.clone()
    };

    let full = wafl::transform(&original, &full_config).expect("full transform");
    let stores =
        wafl::transform(&original, &stores_only_config).expect("stores_only transform");

    assert!(
        stores.len() < full.len(),
        "stores_only ({}) should be smaller than full ({})",
        stores.len(),
        full.len()
    );
}

// ---------------------------------------------------------------------------
// Real-world binary tests
// ---------------------------------------------------------------------------

/// Download a wasm binary from URL, caching to disk.
fn fetch_wasm(url: &str, cache_name: &str) -> Vec<u8> {
    let cache_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-cache");
    std::fs::create_dir_all(&cache_dir).expect("create cache dir");
    let cached = cache_dir.join(cache_name);
    if cached.exists() {
        return std::fs::read(&cached).expect("read cached wasm");
    }
    let output = std::process::Command::new("curl")
        .args(["-L", "-o", cached.to_str().unwrap(), url])
        .output()
        .expect("curl failed");
    assert!(output.status.success(), "curl failed: {:?}", output.stderr);
    std::fs::read(&cached).expect("read downloaded wasm")
}

/// Transform pyodide.asm.wasm with missing-page fault interception.
/// Validates the output is valid wasm and can be compiled by wasmtime.
#[test]
#[ignore] // slow: downloads 8 MB, transforms ~60s
fn pyodide_transform_and_validate() {
    let original = fetch_wasm(PYODIDE_WASM_URL, "pyodide.asm.wasm");

    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: false,
    };

    let transformed = wafl::transform(&original, &config).expect("transform failed");

    // Validate output is valid wasm (pyodide uses legacy exceptions/try).
    let mut features = wasmparser::WasmFeatures::default();
    features |= wasmparser::WasmFeatures::LEGACY_EXCEPTIONS;
    wasmparser::Validator::new_with_features(features)
        .validate_all(&transformed)
        .expect("transformed pyodide is not valid wasm");

    // Sanity: output is larger (instrumentation overhead).
    assert!(
        transformed.len() > original.len(),
        "instrumented binary ({}) should be larger than original ({})",
        transformed.len(),
        original.len()
    );

    let overhead = (transformed.len() as f64 / original.len() as f64 - 1.0) * 100.0;
    eprintln!(
        "pyodide: {} -> {} bytes ({:.1}% overhead)",
        original.len(),
        transformed.len(),
        overhead
    );
}

/// Transform pyodide with all features enabled.
#[test]
#[ignore] // slow: transforms ~60s
fn pyodide_all_features() {
    let original = fetch_wasm(PYODIDE_WASM_URL, "pyodide.asm.wasm");

    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            write_protect: true,
            passive_read_tracking: true,
            passive_write_tracking: true,
        },
        stores_only: false,
    };

    let transformed = wafl::transform(&original, &config).expect("transform failed");

    let mut features = wasmparser::WasmFeatures::default();
    features |= wasmparser::WasmFeatures::LEGACY_EXCEPTIONS;
    wasmparser::Validator::new_with_features(features)
        .validate_all(&transformed)
        .expect("transformed pyodide is not valid wasm");

    let overhead = (transformed.len() as f64 / original.len() as f64 - 1.0) * 100.0;
    eprintln!(
        "pyodide (all features): {} -> {} bytes ({:.1}% overhead)",
        original.len(),
        transformed.len(),
        overhead
    );
}
