use std::sync::{Arc, Mutex};

use wafl::config::{BitmapMode, Features, TransformConfig};

/// Fault log entry: (page_addr, is_store).
type FaultLog = Arc<Mutex<Vec<(i32, i32)>>>;

fn default_config() -> TransformConfig {
    TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: false,
    }
}

struct WatInstance {
    instance: wasmtime::Instance,
    store: wasmtime::Store<()>,
    fault_log: FaultLog,
    config: TransformConfig,
}

impl WatInstance {
    /// Transform WAT source and instantiate with a fault-logging linker.
    fn new(wat: &str, config: &TransformConfig) -> Self {
        let original = wat::parse_str(wat).expect("invalid wat");
        let transformed = wafl::transform(&original, config).expect("transform failed");
        wasmparser::Validator::new()
            .validate_all(&transformed)
            .expect("invalid wasm output");

        let engine = wasmtime::Engine::default();
        let module = wasmtime::Module::new(&engine, &transformed).expect("compile failed");

        let fault_log: FaultLog = Arc::new(Mutex::new(Vec::new()));
        let log_clone = fault_log.clone();

        let page_size = config.page_size;
        let bpp = config.features.bytes_per_page();

        let mut store = wasmtime::Store::new(&engine, ());
        let mut linker = wasmtime::Linker::new(&engine);

        linker
            .func_wrap(
                "uffd",
                "__uffd_fault",
                move |mut caller: wasmtime::Caller<'_, ()>, page_addr: i32, is_store: i32| {
                    log_clone.lock().unwrap().push((page_addr, is_store));
                    let bitmap = caller
                        .get_export("__uffd_bitmap")
                        .and_then(|e| e.into_memory());
                    if let Some(bm) = bitmap {
                        let data = bm.data_mut(&mut caller);
                        let pi = (page_addr as u32) / page_size;
                        let byte_idx = (pi * bpp) as usize;
                        if byte_idx < data.len() {
                            data[byte_idx] = 1; // mark present
                        }
                    }
                },
            )
            .expect("link __uffd_fault");

        let _ = linker.func_wrap("uffd", "__uffd_wp_fault", |_: i32| {});
        linker
            .func_wrap("uffd", "__uffd_grow", |_: i32| -> i32 { -1 })
            .expect("link __uffd_grow");

        let instance = linker
            .instantiate(&mut store, &module)
            .expect("instantiate failed");

        WatInstance {
            instance,
            store,
            fault_log,
            config: config.clone(),
        }
    }

    /// Call the "test" export, return (faults, return_value).
    fn call_test(&mut self) -> (Vec<(i32, i32)>, Option<i64>) {
        let ret =
            if let Ok(f) = self.instance.get_typed_func::<(), i64>(&mut self.store, "test") {
                Some(f.call(&mut self.store, ()).expect("call test"))
            } else if let Ok(f) = self.instance.get_typed_func::<(), i32>(&mut self.store, "test") {
                Some(f.call(&mut self.store, ()).expect("call test") as i64)
            } else if let Ok(f) = self.instance.get_typed_func::<(), f32>(&mut self.store, "test") {
                Some(f32::to_bits(f.call(&mut self.store, ()).expect("call test")) as i64)
            } else if let Ok(f) = self.instance.get_typed_func::<(), f64>(&mut self.store, "test") {
                Some(f64::to_bits(f.call(&mut self.store, ()).expect("call test")) as i64)
            } else if let Ok(f) = self.instance.get_typed_func::<(), ()>(&mut self.store, "test") {
                f.call(&mut self.store, ()).expect("call test");
                None
            } else {
                panic!("no matching signature for 'test' export");
            };

        let faults = self.fault_log.lock().unwrap().clone();
        (faults, ret)
    }

    /// Check whether a specific byte is set for a page.
    /// `byte_offset` is the byte within the per-page entry (0=present, then
    /// writable, accessed, dirty depending on config).
    fn bitmap_bit(&mut self, page_index: u32, byte_offset: u32) -> bool {
        let bpp = self.config.features.bytes_per_page();
        let idx = (page_index * bpp + byte_offset) as usize;

        let bitmap = self
            .instance
            .get_export(&mut self.store, "__uffd_bitmap")
            .expect("no __uffd_bitmap")
            .into_memory()
            .expect("not a memory");
        let data = bitmap.data(&self.store);
        idx < data.len() && data[idx] != 0
    }

    /// Read raw bitmap bytes (for debugging).
    #[allow(dead_code)]
    fn bitmap_bytes(&mut self, count: usize) -> Vec<u8> {
        let bitmap = self
            .instance
            .get_export(&mut self.store, "__uffd_bitmap")
            .expect("no __uffd_bitmap")
            .into_memory()
            .expect("not a memory");
        bitmap.data(&self.store)[..count].to_vec()
    }
}

/// Transform WAT source, instantiate, call "test", return (faults, return_value).
fn run_wat(wat: &str, config: &TransformConfig) -> (Vec<(i32, i32)>, Option<i64>) {
    WatInstance::new(wat, config).call_test()
}

/// Assert a store+load roundtrip faults correctly and returns the expected value.
macro_rules! store_load_test {
    ($name:ident, $wat:expr, $expected_val:expr) => {
        #[test]
        fn $name() {
            let config = default_config();
            let (faults, ret) = run_wat($wat, &config);
            // Store faults first (is_store=1), load sees page present (no fault).
            assert_eq!(
                faults.len(),
                1,
                "{}: expected 1 fault (from the store), got {:?}",
                stringify!($name),
                faults
            );
            assert_eq!(faults[0].1, 1, "fault should be from store (is_store=1)");
            assert_eq!(faults[0].0, 0, "fault on page 0");
            assert_eq!(
                ret.expect("should return a value"),
                $expected_val,
                "{}: wrong return value",
                stringify!($name)
            );
        }
    };
}

// ---------------------------------------------------------------------------
// i32 stores
// ---------------------------------------------------------------------------

store_load_test!(
    i32_store,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store (i32.const 0) (i32.const 42))
        (i32.load (i32.const 0))))"#,
    42
);

store_load_test!(
    i32_store8,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store8 (i32.const 0) (i32.const 0xAB))
        (i32.load8_u (i32.const 0))))"#,
    0xAB
);

store_load_test!(
    i32_store16,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store16 (i32.const 0) (i32.const 0xBEEF))
        (i32.load16_u (i32.const 0))))"#,
    0xBEEF
);

// ---------------------------------------------------------------------------
// i64 stores
// ---------------------------------------------------------------------------

store_load_test!(
    i64_store,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i64)
        (i64.store (i32.const 0) (i64.const 123456789))
        (i64.load (i32.const 0))))"#,
    123456789
);

store_load_test!(
    i64_store8,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i64)
        (i64.store8 (i32.const 0) (i64.const 0xFF))
        (i64.load8_u (i32.const 0))))"#,
    0xFF
);

store_load_test!(
    i64_store16,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i64)
        (i64.store16 (i32.const 0) (i64.const 0xCAFE))
        (i64.load16_u (i32.const 0))))"#,
    0xCAFE
);

store_load_test!(
    i64_store32,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i64)
        (i64.store32 (i32.const 0) (i64.const 0xDEADBEEF))
        (i64.load32_u (i32.const 0))))"#,
    0xDEADBEEF
);

// ---------------------------------------------------------------------------
// f32 / f64 stores
// ---------------------------------------------------------------------------

store_load_test!(
    f32_store,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result f32)
        (f32.store (i32.const 0) (f32.const 3.14))
        (f32.load (i32.const 0))))"#,
    f32::to_bits(3.14f32) as i64
);

store_load_test!(
    f64_store,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result f64)
        (f64.store (i32.const 0) (f64.const 2.718281828))
        (f64.load (i32.const 0))))"#,
    f64::to_bits(2.718281828f64) as i64
);

// ---------------------------------------------------------------------------
// Non-zero offsets (static offset in the instruction)
// ---------------------------------------------------------------------------

store_load_test!(
    i32_store_with_offset,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store offset=100 (i32.const 0) (i32.const 77))
        (i32.load offset=100 (i32.const 0))))"#,
    77
);

store_load_test!(
    i64_store_with_offset,
    r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i64)
        (i64.store offset=200 (i32.const 0) (i64.const 999))
        (i64.load offset=200 (i32.const 0))))"#,
    999
);

// ---------------------------------------------------------------------------
// Cross-page access (base + offset lands on page 1)
// ---------------------------------------------------------------------------

#[test]
fn store_cross_page() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        ;; store on page 1 (addr 4096)
        (i32.store (i32.const 4096) (i32.const 55))
        ;; load from page 0 (addr 0) — separate page, separate fault
        (i32.store (i32.const 0) (i32.const 11))
        ;; read back from page 1
        (i32.load (i32.const 4096))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);

    // Two store faults: page 1 first, then page 0.
    assert_eq!(faults.len(), 2, "expected 2 faults, got {:?}", faults);
    assert_eq!(faults[0], (4096, 1), "first fault: page 1, store");
    assert_eq!(faults[1], (0, 1), "second fault: page 0, store");
    // Load from page 1 doesn't re-fault (already present).
    assert_eq!(ret.unwrap(), 55);
}

// ---------------------------------------------------------------------------
// Static offset that crosses page boundary
// ---------------------------------------------------------------------------

#[test]
fn store_offset_crosses_page() {
    // base=0, offset=4096 -> effective addr 4096 (page 1)
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store offset=4096 (i32.const 0) (i32.const 88))
        (i32.load offset=4096 (i32.const 0))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0], (4096, 1), "fault on page 1 from offset");
    assert_eq!(ret.unwrap(), 88);
}

// ---------------------------------------------------------------------------
// Dynamic base address from local variable
// ---------------------------------------------------------------------------

#[test]
fn store_dynamic_base() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (local $addr i32)
        (local.set $addr (i32.const 100))
        (i32.store (local.get $addr) (i32.const 7))
        (i32.load (local.get $addr))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].1, 1);
    assert_eq!(ret.unwrap(), 7);
}

// ---------------------------------------------------------------------------
// Multiple stores to same page — only first faults
// ---------------------------------------------------------------------------

#[test]
fn repeated_store_same_page() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store (i32.const 0) (i32.const 1))
        (i32.store (i32.const 4) (i32.const 2))
        (i32.store (i32.const 8) (i32.const 3))
        (i32.load (i32.const 8))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 1, "only first store faults, got {:?}", faults);
    assert_eq!(ret.unwrap(), 3);
}

// ---------------------------------------------------------------------------
// stores_only mode — loads don't fault
// ---------------------------------------------------------------------------

#[test]
fn stores_only_load_no_fault() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.load (i32.const 0))))"#;

    let mut config = default_config();
    config.stores_only = true;
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 0, "stores_only: load should not fault");
    assert_eq!(ret.unwrap(), 0);
}

#[test]
fn stores_only_store_does_fault() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store (i32.const 0) (i32.const 42))
        (i32.load (i32.const 0))))"#;

    let mut config = default_config();
    config.stores_only = true;
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 1, "stores_only: store should fault");
    assert_eq!(faults[0].1, 1);
    assert_eq!(ret.unwrap(), 42);
}

// ---------------------------------------------------------------------------
// Bulk memory: memory.fill
// ---------------------------------------------------------------------------

#[test]
fn memory_fill_faults() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (memory.fill (i32.const 0) (i32.const 0xAB) (i32.const 4))
        (i32.load (i32.const 0))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    // fill faults (is_store=1), then load sees present.
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0], (0, 1));
    assert_eq!(ret.unwrap(), 0xABABABABu32 as i32 as i64);
}

#[test]
fn memory_fill_multi_page() {
    // Fill across page boundary: 4 bytes starting at 4094 spans pages 0 and 1.
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (memory.fill (i32.const 4094) (i32.const 0xCC) (i32.const 4))
        (i32.load8_u (i32.const 4096))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    // fill touches page 0 (4094) and page 1 (4096), both fault.
    assert_eq!(faults.len(), 2, "fill spans 2 pages, got {:?}", faults);
    assert_eq!(ret.unwrap(), 0xCC);
}

// ---------------------------------------------------------------------------
// Bulk memory: memory.copy
// ---------------------------------------------------------------------------

#[test]
fn memory_copy_faults_both_src_and_dst() {
    // Store to page 0, then copy page 0 -> page 1.
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store (i32.const 0) (i32.const 99))
        (memory.copy (i32.const 4096) (i32.const 0) (i32.const 4))
        (i32.load (i32.const 4096))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    // Faults: i32.store page 0 (is_store=1),
    //         memory.copy dst page 1 (is_store=1),
    //         memory.copy src page 0 (is_store=0) — already present, no fault.
    //         i32.load page 1 — already present, no fault.
    assert_eq!(faults.len(), 2, "got {:?}", faults);
    assert_eq!(faults[0], (0, 1), "store to page 0");
    assert_eq!(faults[1], (4096, 1), "copy dst page 1");
    assert_eq!(ret.unwrap(), 99);
}

// ---------------------------------------------------------------------------
// Store inside control flow (if/else, loop, block)
// ---------------------------------------------------------------------------

#[test]
fn store_in_if_else() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (if (i32.const 1)
          (then (i32.store (i32.const 0) (i32.const 10)))
          (else (i32.store (i32.const 0) (i32.const 20))))
        (i32.load (i32.const 0))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 1);
    assert_eq!(ret.unwrap(), 10);
}

#[test]
fn store_in_loop() {
    // Loop stores to addresses 0, 4, 8 (all page 0). Only one fault.
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (local $i i32)
        (block $break
          (loop $loop
            (i32.store (local.get $i) (i32.const 42))
            (local.set $i (i32.add (local.get $i) (i32.const 4)))
            (br_if $loop (i32.lt_u (local.get $i) (i32.const 12)))))
        (i32.load (i32.const 8))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 1, "all stores on page 0, got {:?}", faults);
    assert_eq!(ret.unwrap(), 42);
}

#[test]
fn store_in_block() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (block
          (i32.store (i32.const 0) (i32.const 5)))
        (i32.load (i32.const 0))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 1);
    assert_eq!(ret.unwrap(), 5);
}

// ---------------------------------------------------------------------------
// Store from function call result (value on stack from call)
// ---------------------------------------------------------------------------

#[test]
fn store_call_result() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func $make_val (result i32) (i32.const 1234))
      (func (export "test") (result i32)
        (i32.store (i32.const 0) (call $make_val))
        (i32.load (i32.const 0))))"#;

    let config = default_config();
    let (faults, ret) = run_wat(wat, &config);
    assert_eq!(faults.len(), 1);
    assert_eq!(ret.unwrap(), 1234);
}

// ---------------------------------------------------------------------------
// Passive write tracking (dirty bit set, no faults)
// ---------------------------------------------------------------------------

fn dirty_tracking_config() -> TransformConfig {
    TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            passive_write_tracking: true,
            ..Features::default()
        },
        stores_only: false,
    }
}

/// Byte offsets within the per-page bitmap entry for each config variant.
/// These mirror PageLayout::new in config.rs.
mod bits {
    // passive_write_tracking only: 1 bpp, dirty=0
    pub const DIRTY_ONLY: u32 = 0;

    // missing + passive_write_tracking: 2 bpp, present=0, dirty=1
    pub const PRESENT_WITH_DIRTY: u32 = 0;
    #[allow(dead_code)]
    pub const DIRTY_WITH_MISSING: u32 = 1;

    // missing + passive_read_tracking + passive_write_tracking: 3 bpp
    pub const ACCESSED_WITH_BOTH: u32 = 1;
    pub const DIRTY_WITH_BOTH: u32 = 2;

    // missing + passive_read_tracking: 2 bpp, present=0, accessed=1
    pub const ACCESSED_WITH_MISSING: u32 = 1;
}

#[test]
fn dirty_bit_set_on_store() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test")
        (i32.store (i32.const 0) (i32.const 1))))"#;

    let config = dirty_tracking_config();
    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    assert!(
        inst.bitmap_bit(0, bits::DIRTY_ONLY),
        "page 0 dirty bit should be set after store"
    );
    assert!(
        !inst.bitmap_bit(1, bits::DIRTY_ONLY),
        "page 1 dirty bit should NOT be set (no store to page 1)"
    );
}

#[test]
fn dirty_bit_not_set_on_load() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.load (i32.const 0))))"#;

    let config = dirty_tracking_config();
    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    assert!(
        !inst.bitmap_bit(0, bits::DIRTY_ONLY),
        "dirty bit should NOT be set by a load"
    );
}

#[test]
fn dirty_bit_per_page_distinct() {
    // Store to pages 0, 2, 4; skip pages 1, 3.
    let wat = r#"(module
      (memory (export "memory") 2 10)
      (func (export "test")
        (i32.store (i32.const 0) (i32.const 1))
        (i32.store (i32.const 8192) (i32.const 2))
        (i32.store (i32.const 16384) (i32.const 3))))"#;

    let config = dirty_tracking_config();
    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    assert!(inst.bitmap_bit(0, bits::DIRTY_ONLY), "page 0 dirty");
    assert!(!inst.bitmap_bit(1, bits::DIRTY_ONLY), "page 1 clean");
    assert!(inst.bitmap_bit(2, bits::DIRTY_ONLY), "page 2 dirty");
    assert!(!inst.bitmap_bit(3, bits::DIRTY_ONLY), "page 3 clean");
    assert!(inst.bitmap_bit(4, bits::DIRTY_ONLY), "page 4 dirty");
}

#[test]
fn dirty_bit_all_store_widths() {
    // Each store type on a separate page.
    let wat = r#"(module
      (memory (export "memory") 2 10)
      (func (export "test")
        (i32.store   (i32.const 0)     (i32.const 1))
        (i32.store8  (i32.const 4096)  (i32.const 2))
        (i32.store16 (i32.const 8192)  (i32.const 3))
        (i64.store   (i32.const 12288) (i64.const 4))
        (f32.store   (i32.const 16384) (f32.const 5.0))
        (f64.store   (i32.const 20480) (f64.const 6.0))))"#;

    let config = dirty_tracking_config();
    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    for page in 0..6 {
        assert!(
            inst.bitmap_bit(page, bits::DIRTY_ONLY),
            "page {} dirty bit should be set",
            page
        );
    }
    assert!(
        !inst.bitmap_bit(6, bits::DIRTY_ONLY),
        "page 6 should be clean"
    );
}

#[test]
fn dirty_bit_memory_fill() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test")
        (memory.fill (i32.const 0) (i32.const 0xFF) (i32.const 8))))"#;

    let config = dirty_tracking_config();
    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    assert!(
        inst.bitmap_bit(0, bits::DIRTY_ONLY),
        "memory.fill should set dirty bit"
    );
}

#[test]
fn dirty_bit_memory_fill_multi_page() {
    // Fill 2 bytes spanning page boundary (4095..4097).
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test")
        (memory.fill (i32.const 4095) (i32.const 0xAA) (i32.const 2))))"#;

    let config = dirty_tracking_config();
    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    assert!(inst.bitmap_bit(0, bits::DIRTY_ONLY), "page 0 dirty");
    assert!(inst.bitmap_bit(1, bits::DIRTY_ONLY), "page 1 dirty");
    assert!(!inst.bitmap_bit(2, bits::DIRTY_ONLY), "page 2 clean");
}

#[test]
fn dirty_bit_memory_copy() {
    // Copy 4 bytes from page 0 to page 1.
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test")
        (memory.copy (i32.const 4096) (i32.const 0) (i32.const 4))))"#;

    let config = dirty_tracking_config();
    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    // Destination (page 1) is written → dirty.
    assert!(inst.bitmap_bit(1, bits::DIRTY_ONLY), "copy dst dirty");
    // Source (page 0) is only read → NOT dirty.
    assert!(!inst.bitmap_bit(0, bits::DIRTY_ONLY), "copy src not dirty");
}

// ---------------------------------------------------------------------------
// Passive read tracking (accessed bit)
// ---------------------------------------------------------------------------

#[test]
fn accessed_bit_set_on_load() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.load (i32.const 0))))"#;

    let config = TransformConfig {
        features: Features {
            missing: true,
            passive_read_tracking: true,
            ..Features::default()
        },
        ..default_config()
    };

    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    assert!(
        inst.bitmap_bit(0, bits::ACCESSED_WITH_MISSING),
        "accessed bit should be set after load"
    );
}

#[test]
fn accessed_bit_set_on_store() {
    // Writes should also set the accessed bit (a write is an access).
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test")
        (i32.store (i32.const 0) (i32.const 42))))"#;

    let config = TransformConfig {
        features: Features {
            missing: true,
            passive_read_tracking: true,
            ..Features::default()
        },
        ..default_config()
    };

    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    assert!(
        inst.bitmap_bit(0, bits::ACCESSED_WITH_MISSING),
        "store should set accessed bit too"
    );
}

#[test]
fn accessed_bit_not_set_on_untouched_page() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.load (i32.const 0))))"#;

    let config = TransformConfig {
        features: Features {
            missing: true,
            passive_read_tracking: true,
            ..Features::default()
        },
        ..default_config()
    };

    let mut inst = WatInstance::new(wat, &config);
    inst.call_test();

    assert!(inst.bitmap_bit(0, bits::ACCESSED_WITH_MISSING), "page 0 accessed");
    assert!(
        !inst.bitmap_bit(1, bits::ACCESSED_WITH_MISSING),
        "page 1 not accessed"
    );
}

// ---------------------------------------------------------------------------
// Combined: missing + read tracking + write tracking
// ---------------------------------------------------------------------------

#[test]
fn all_passive_bits_correct() {
    // Page 0: store (present + accessed + dirty)
    // Page 1: load  (present + accessed, not dirty)
    // Page 2: untouched (no bits)
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store (i32.const 0) (i32.const 99))
        (i32.load (i32.const 4096))))"#;

    let config = TransformConfig {
        features: Features {
            missing: true,
            passive_read_tracking: true,
            passive_write_tracking: true,
            ..Features::default()
        },
        ..default_config()
    };

    let mut inst = WatInstance::new(wat, &config);
    let (faults, _) = inst.call_test();

    // 3 bpp: present=0, accessed=1, dirty=2
    // Page 0: store faults, handler sets present. Codegen sets accessed + dirty.
    assert!(inst.bitmap_bit(0, bits::PRESENT_WITH_DIRTY), "page 0 present");
    assert!(inst.bitmap_bit(0, bits::ACCESSED_WITH_BOTH), "page 0 accessed");
    assert!(inst.bitmap_bit(0, bits::DIRTY_WITH_BOTH), "page 0 dirty");

    // Page 1: load faults, handler sets present. Codegen sets accessed. NOT dirty.
    assert!(inst.bitmap_bit(1, bits::PRESENT_WITH_DIRTY), "page 1 present");
    assert!(inst.bitmap_bit(1, bits::ACCESSED_WITH_BOTH), "page 1 accessed");
    assert!(!inst.bitmap_bit(1, bits::DIRTY_WITH_BOTH), "page 1 NOT dirty");

    // Page 2: untouched.
    assert!(!inst.bitmap_bit(2, bits::PRESENT_WITH_DIRTY), "page 2 not present");
    assert!(!inst.bitmap_bit(2, bits::ACCESSED_WITH_BOTH), "page 2 not accessed");
    assert!(!inst.bitmap_bit(2, bits::DIRTY_WITH_BOTH), "page 2 not dirty");

    // Two faults: page 0 (store) and page 1 (load).
    assert_eq!(faults.len(), 2);
    assert_eq!(faults[0], (0, 1));
    assert_eq!(faults[1], (4096, 0));
}

#[test]
fn dirty_without_missing_no_faults() {
    // passive_write_tracking only — no fault handler, just dirty bits.
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test")
        (i32.store (i32.const 0) (i32.const 1))
        (i32.store (i32.const 4096) (i32.const 2))))"#;

    let config = dirty_tracking_config();
    let mut inst = WatInstance::new(wat, &config);
    let (faults, _) = inst.call_test();

    assert_eq!(faults.len(), 0, "no faults with only passive tracking");
    assert!(inst.bitmap_bit(0, bits::DIRTY_ONLY), "page 0 dirty");
    assert!(inst.bitmap_bit(1, bits::DIRTY_ONLY), "page 1 dirty");
    assert!(!inst.bitmap_bit(2, bits::DIRTY_ONLY), "page 2 clean");
}
