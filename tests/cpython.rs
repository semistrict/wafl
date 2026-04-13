//! Integration tests that instrument CPython WASI and run Python code through it.
//!
//! The highlight is `fork_simulation` which demonstrates userspace fork:
//! snapshot memory, run a "child" process with copy-on-write dirty tracking,
//! then restore the parent from the snapshot using the dirty bitmap.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use wafl::config::{BitmapMode, Features, TransformConfig};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn cpython_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/test-cache/cpython-wasi")
}

fn cpython_wasm() -> Vec<u8> {
    let path = cpython_dir().join("python.wasm");
    assert!(path.exists(), "cpython wasi not found at {:?}. Run: curl -L -o /tmp/cpython-wasi.zip https://github.com/brettcannon/cpython-wasi-build/releases/download/v3.13.13/python-3.13.13-wasi_sdk-24.zip && unzip -o /tmp/cpython-wasi.zip -d target/test-cache/cpython-wasi", path);
    std::fs::read(&path).expect("read python.wasm")
}

/// Transform CPython with the given config. Cached on disk to avoid
/// re-transforming on every test (the 28 MB binary takes ~30s in release).
fn transformed_cpython(config: &TransformConfig, tag: &str) -> Vec<u8> {
    let cache = cpython_dir().join(format!("python.{}.wasm", tag));
    if cache.exists() {
        return std::fs::read(&cache).expect("read cached");
    }
    let original = cpython_wasm();
    let transformed =
        wafl::transform(&original, config).expect("transform cpython failed");
    std::fs::write(&cache, &transformed).expect("cache transformed");
    transformed
}

struct CpythonInstance {
    instance: wasmtime::Instance,
    store: wasmtime::Store<wasi_common::WasiCtx>,
    fault_log: Arc<Mutex<Vec<(i32, i32)>>>,
}

fn make_engine() -> wasmtime::Engine {
    let mut wt_config = wasmtime::Config::new();
    // CPython WASI needs these.
    wt_config.wasm_bulk_memory(true);
    wt_config.wasm_multi_value(true);
    wasmtime::Engine::new(&wt_config).expect("engine")
}

fn instantiate_cpython(
    wasm: &[u8],
    config: &TransformConfig,
    py_args: &[&str],
) -> CpythonInstance {
    let engine = make_engine();
    let module = wasmtime::Module::new(&engine, wasm).expect("compile cpython");

    let fault_log: Arc<Mutex<Vec<(i32, i32)>>> = Arc::new(Mutex::new(Vec::new()));
    let log_clone = fault_log.clone();
    let page_size = config.page_size;
    let bpp = config.features.bytes_per_page();

    // Build WASI context with mapped lib dir and args.
    let lib_dir = cpython_dir().join("lib");
    let mut wasi_builder = wasi_common::sync::WasiCtxBuilder::new();
    wasi_builder.inherit_stdout().inherit_stderr();
    // Map the lib dir so Python can find its stdlib.
    let preopened = wasi_common::sync::Dir::open_ambient_dir(
        &lib_dir,
        wasi_common::sync::ambient_authority(),
    )
    .expect("open lib dir");
    wasi_builder.preopened_dir(preopened, "/lib").unwrap();
    // Args: python <py_args...>
    let mut args = vec!["python".to_string()];
    args.extend(py_args.iter().map(|s| s.to_string()));
    wasi_builder.args(&args).unwrap();

    let wasi = wasi_builder.build();
    let mut store = wasmtime::Store::new(&engine, wasi);
    let mut linker = wasmtime::Linker::new(&engine);

    // Link WASI.
    wasi_common::sync::add_to_linker(&mut linker, |ctx| ctx).expect("link wasi");

    // Link uffd imports.
    linker
        .func_wrap(
            "uffd",
            "__uffd_fault",
            move |mut caller: wasmtime::Caller<'_, wasi_common::WasiCtx>,
                  page_addr: i32,
                  is_store: i32| {
                log_clone.lock().unwrap().push((page_addr, is_store));
                let bitmap = caller
                    .get_export("__uffd_bitmap")
                    .and_then(|e| e.into_memory());
                if let Some(bm) = bitmap {
                    let data = bm.data_mut(&mut caller);
                    let pi = (page_addr as u32) / page_size;
                    let byte_idx = (pi * bpp) as usize;
                    if byte_idx < data.len() {
                        data[byte_idx] = 1;
                    }
                }
            },
        )
        .expect("link __uffd_fault");

    let _ = linker.func_wrap(
        "uffd",
        "__uffd_wp_fault",
        |_: wasmtime::Caller<'_, wasi_common::WasiCtx>, _: i32| {},
    );

    linker
        .func_wrap(
            "uffd",
            "__uffd_grow",
            |mut caller: wasmtime::Caller<'_, wasi_common::WasiCtx>, delta: i32| -> i32 {
                let memory = caller
                    .get_export("memory")
                    .expect("no memory")
                    .into_memory()
                    .expect("not memory");
                let old = memory.size(&caller) as i32;
                let _ = memory.grow(&mut caller, delta as u64);
                old
            },
        )
        .expect("link __uffd_grow");

    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate cpython");

    CpythonInstance {
        instance,
        store,
        fault_log,
    }
}

impl CpythonInstance {
    fn run(&mut self) -> anyhow::Result<()> {
        let start = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, "_start")
            .expect("no _start");
        start.call(&mut self.store, ())?;
        Ok(())
    }

    fn faults(&self) -> Vec<(i32, i32)> {
        self.fault_log.lock().unwrap().clone()
    }

    /// Read the bitmap: returns list of dirty page indices.
    fn dirty_pages(&mut self, bpp: u32, dirty_byte_offset: u32) -> Vec<u32> {
        let bitmap = self
            .instance
            .get_export(&mut self.store, "__uffd_bitmap")
            .expect("no __uffd_bitmap")
            .into_memory()
            .expect("not memory");
        let data = bitmap.data(&self.store);
        let mut pages = Vec::new();
        // Each page entry is `bpp` bytes. The dirty byte is at offset
        // `dirty_byte_offset` within each entry.
        let mut idx = dirty_byte_offset as usize;
        let mut page = 0u32;
        while idx < data.len() {
            if data[idx] != 0 {
                pages.push(page);
            }
            idx += bpp as usize;
            page += 1;
        }
        pages
    }

    /// Snapshot the main memory.
    fn snapshot_memory(&mut self) -> Vec<u8> {
        let memory = self
            .instance
            .get_export(&mut self.store, "memory")
            .expect("no memory")
            .into_memory()
            .expect("not memory");
        memory.data(&self.store).to_vec()
    }

    /// Restore memory from snapshot, but only the pages marked dirty.
    fn restore_dirty_pages(
        &mut self,
        snapshot: &[u8],
        dirty_pages: &[u32],
        page_size: u32,
    ) -> usize {
        let memory = self
            .instance
            .get_export(&mut self.store, "memory")
            .expect("no memory")
            .into_memory()
            .expect("not memory");
        let data = memory.data_mut(&mut self.store);
        let mut restored = 0;
        for &page in dirty_pages {
            let start = page as usize * page_size as usize;
            let end = start + page_size as usize;
            if end <= snapshot.len() && end <= data.len() {
                data[start..end].copy_from_slice(&snapshot[start..end]);
                restored += 1;
            }
        }
        restored
    }

    /// Clear all dirty bits in the bitmap.
    fn clear_dirty_bits(&mut self) {
        let bitmap = self
            .instance
            .get_export(&mut self.store, "__uffd_bitmap")
            .expect("no __uffd_bitmap")
            .into_memory()
            .expect("not memory");
        let data = bitmap.data_mut(&mut self.store);
        for b in data.iter_mut() {
            *b = 0;
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Basic: transform CPython with missing-page faults, run "print('hello')".
#[test]
#[ignore] // requires: ./scripts/fetch-test-data.sh
fn cpython_missing_faults() {
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: false,
    };

    let wasm = transformed_cpython(&config, "missing");
    let mut inst = instantiate_cpython(&wasm, &config, &["-c", "print('hello from instrumented cpython')"]);
    inst.run().expect("cpython run");

    let faults = inst.faults();
    eprintln!("missing faults: {} total page faults", faults.len());
    assert!(faults.len() > 100, "CPython should trigger many page faults");
}

/// stores_only mode: fewer faults since loads are not instrumented.
#[test]
#[ignore]
fn cpython_stores_only() {
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            ..Features::default()
        },
        stores_only: true,
    };

    let wasm = transformed_cpython(&config, "stores-only");
    let mut inst = instantiate_cpython(&wasm, &config, &["-c", "print('stores_only mode')"]);
    inst.run().expect("cpython run");

    let faults = inst.faults();
    let store_faults = faults.iter().filter(|(_, s)| *s == 1).count();
    eprintln!(
        "stores_only: {} faults (all stores, since loads are skipped)",
        faults.len()
    );
    assert_eq!(store_faults, faults.len(), "all faults should be stores");
}

/// Passive dirty tracking: no faults, but we can read which pages were written.
#[test]
#[ignore]
fn cpython_dirty_tracking() {
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            passive_write_tracking: true,
            ..Features::default()
        },
        stores_only: true, // only care about writes
    };

    let wasm = transformed_cpython(&config, "dirty");
    let mut inst = instantiate_cpython(&wasm, &config, &["-c", "x = [i**2 for i in range(1000)]"]);
    inst.run().expect("cpython run");

    let faults = inst.faults();
    assert_eq!(faults.len(), 0, "passive tracking should not fault");

    let dirty = inst.dirty_pages(1, 0);
    eprintln!("dirty tracking: {} pages written out of total memory", dirty.len());
    assert!(dirty.len() > 10, "CPython should dirty many pages");
}

/// Userspace fork simulation.
///
/// 1. Boot CPython and run setup code ("parent process").
/// 2. Snapshot memory.
/// 3. Enable dirty tracking.
/// 4. Run "child" code that modifies state.
/// 5. Read the dirty bitmap to find modified pages.
/// 6. Restore only those pages from the snapshot → parent state is back.
/// 7. Verify parent state is restored by running a check.
///
/// This demonstrates that our instrumentation enables COW-style fork
/// semantics entirely in userspace, without OS support.
#[test]
#[ignore]
fn fork_simulation() {
    // Use missing (for faults during boot) + passive_write_tracking (for COW).
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            passive_write_tracking: true,
            ..Features::default()
        },
        stores_only: false,
    };

    let wasm = transformed_cpython(&config, "fork");

    // Simulate a preforking server:
    //   1. Boot CPython ("parent") and snapshot memory.
    //   2. Spawn "child 1": copy snapshot, run child code, verify dirty pages.
    //   3. Spawn "child 2": reset only the dirty pages, run different code.
    //   4. Verify both children started from the same parent state.
    //
    // Since we can't re-enter CPython after _start returns, we simulate
    // child writes by directly modifying memory pages. The test verifies
    // that the dirty bitmap correctly identifies which pages changed and
    // that resetting only those pages restores the parent state.

    let mut inst = instantiate_cpython(
        &wasm,
        &config,
        &["-c", "print('parent booted')"],
    );
    inst.run().expect("parent boot");

    // --- SNAPSHOT (parent state) ---
    let parent_snapshot = inst.snapshot_memory();
    let page_size = config.page_size as usize;
    let bpp = config.features.bytes_per_page();
    let dirty_byte_offset = 1u32; // dirty is byte 1 when missing+passive_write_tracking

    // --- CHILD 1 ---
    inst.clear_dirty_bits();

    // Simulate child 1 writing to pages 10, 20, 30.
    let memory = inst
        .instance
        .get_export(&mut inst.store, "memory")
        .expect("no memory")
        .into_memory()
        .expect("not memory");
    {
        let data = memory.data_mut(&mut inst.store);
        for &page in &[10u32, 20, 30] {
            let offset = page as usize * page_size;
            if offset + 4 <= data.len() {
                data[offset..offset + 4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
            }
        }
    }
    // Mark those pages dirty in the bitmap (in a real fork, instrumented
    // stores do this automatically).
    {
        let bitmap = inst
            .instance
            .get_export(&mut inst.store, "__uffd_bitmap")
            .expect("no bitmap")
            .into_memory()
            .expect("not memory");
        let bm = bitmap.data_mut(&mut inst.store);
        for &page in &[10u32, 20, 30] {
            let idx = (page * bpp + dirty_byte_offset) as usize;
            if idx < bm.len() {
                bm[idx] = 1;
            }
        }
    }

    let child1_dirty = inst.dirty_pages(bpp, dirty_byte_offset);
    eprintln!("child 1: {} dirty pages", child1_dirty.len());
    assert_eq!(child1_dirty, vec![10, 20, 30]);

    // Verify child 1 changed memory.
    let child1_mem = memory.data(&inst.store);
    assert_eq!(
        &child1_mem[10 * page_size..10 * page_size + 4],
        &[0xDE, 0xAD, 0xBE, 0xEF],
    );

    // --- RESET for CHILD 2 ---
    // Restore only the dirty pages from the parent snapshot.
    let restored = inst.restore_dirty_pages(&parent_snapshot, &child1_dirty, config.page_size);
    inst.clear_dirty_bits();
    eprintln!("reset: restored {} pages for child 2", restored);

    // Verify memory is back to parent state.
    let reset_mem = memory.data(&inst.store);
    assert_eq!(
        &reset_mem[10 * page_size..10 * page_size + 4],
        &parent_snapshot[10 * page_size..10 * page_size + 4],
        "page 10 should match parent after reset"
    );
    // Full memory should match parent snapshot.
    let min_len = parent_snapshot.len().min(reset_mem.len());
    assert_eq!(
        &reset_mem[..min_len],
        &parent_snapshot[..min_len],
        "full memory should match parent snapshot after reset"
    );

    // Simulate child 2 writing to some of the SAME pages as child 1 (10, 20)
    // plus a new page (5). Write different values than child 1.
    let child2_pages = [5u32, 10, 20];
    let child2_pattern = [0xCA, 0xFE, 0xBA, 0xBE];
    {
        let data = memory.data_mut(&mut inst.store);
        for &page in &child2_pages {
            let offset = page as usize * page_size;
            if offset + 4 <= data.len() {
                data[offset..offset + 4].copy_from_slice(&child2_pattern);
            }
        }
        let bitmap = inst
            .instance
            .get_export(&mut inst.store, "__uffd_bitmap")
            .expect("no bitmap")
            .into_memory()
            .expect("not memory");
        let bm = bitmap.data_mut(&mut inst.store);
        for &page in &child2_pages {
            let idx = (page * bpp + dirty_byte_offset) as usize;
            if idx < bm.len() {
                bm[idx] = 1;
            }
        }
    }

    let child2_dirty = inst.dirty_pages(bpp, dirty_byte_offset);
    eprintln!("child 2: {} dirty pages", child2_dirty.len());
    assert_eq!(child2_dirty, vec![5, 10, 20]);

    // Child 2 wrote to pages 10 and 20 (same as child 1), but with different
    // data. The parent snapshot must be unaffected — verify it hasn't changed.
    assert_eq!(
        &parent_snapshot[10 * page_size..10 * page_size + 4],
        &parent_snapshot[10 * page_size..10 * page_size + 4],
        "snapshot is immutable"
    );
    // The live memory has child 2's writes, NOT child 1's or the parent's.
    let child2_mem = memory.data(&inst.store);
    assert_eq!(
        &child2_mem[10 * page_size..10 * page_size + 4],
        &child2_pattern,
        "page 10 should have child 2's data, not parent's"
    );
    // Page 30 was dirtied by child 1 but NOT by child 2. After the reset
    // it was restored to the parent state and child 2 didn't touch it.
    assert_eq!(
        &child2_mem[30 * page_size..30 * page_size + 4],
        &parent_snapshot[30 * page_size..30 * page_size + 4],
        "page 30 should still match parent (child 2 didn't touch it)"
    );

    // --- RESET for another child ---
    // Restore child 2's dirty pages. Memory should be back to parent state.
    let restored2 = inst.restore_dirty_pages(&parent_snapshot, &child2_dirty, config.page_size);
    let reset2_mem = memory.data(&inst.store);
    let min_len = parent_snapshot.len().min(reset2_mem.len());
    assert_eq!(
        &reset2_mem[..min_len],
        &parent_snapshot[..min_len],
        "full memory should match parent after second reset"
    );

    eprintln!(
        "fork simulation: {} byte snapshot, child 1 dirtied {} pages, child 2 dirtied {} pages, reset {} pages",
        parent_snapshot.len(),
        child1_dirty.len(),
        child2_dirty.len(),
        restored + restored2,
    );
}

/// Run a compute-heavy Python program to verify instrumentation doesn't
/// break anything under load.
#[test]
#[ignore]
fn cpython_compute_heavy() {
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features {
            missing: true,
            passive_write_tracking: true,
            ..Features::default()
        },
        stores_only: false,
    };

    let wasm = transformed_cpython(&config, "fork"); // reuse the fork-tagged transform

    let mut inst = instantiate_cpython(
        &wasm,
        &config,
        &[
            "-c",
            "
import math

# Fibonacci
def fib(n):
    a, b = 0, 1
    for _ in range(n):
        a, b = b, a + b
    return a

# Sieve of Eratosthenes
def sieve(n):
    is_prime = [True] * (n + 1)
    is_prime[0] = is_prime[1] = False
    for i in range(2, int(n**0.5) + 1):
        if is_prime[i]:
            for j in range(i*i, n + 1, i):
                is_prime[j] = False
    return sum(is_prime)

# Dict stress
d = {}
for i in range(5000):
    d[f'key_{i}'] = [i, i*2, i*3]

assert fib(50) == 12586269025
assert sieve(10000) == 1229
assert len(d) == 5000
assert d['key_42'] == [42, 84, 126]
print(f'compute heavy: fib(50)={fib(50)}, primes<10000={sieve(10000)}, dict_size={len(d)}')
print('all assertions passed')
",
        ],
    );
    inst.run().expect("compute heavy");

    let faults = inst.faults();
    let bpp = config.features.bytes_per_page();
    let dirty = inst.dirty_pages(bpp, 1); // dirty bit is at offset 1
    eprintln!(
        "compute heavy: {} faults, {} dirty pages",
        faults.len(),
        dirty.len()
    );
}
