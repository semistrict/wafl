//! Barrier overhead benchmarks.
//!
//! Measures the per-access cost of the instrumentation barrier by running
//! tight loops of memory accesses in wasmtime, comparing uninstrumented
//! baseline against various instrumented configs.

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use std::sync::{Arc, Mutex};
use wafl::config::{BitmapMode, Features, TransformConfig};

/// WAT module: a function that does N i32.stores to page 0 in a tight loop.
/// All accesses hit the same page, so after the first fault the rest are
/// hot-path bitmap checks. This isolates the barrier cost.
const STORE_LOOP: &str = r#"(module
  (memory (export "memory") 1 10)
  (func (export "run") (param $n i32)
    (local $i i32)
    (block $break
      (loop $loop
        (i32.store (i32.const 0) (local.get $i))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $loop (i32.lt_u (local.get $i) (local.get $n)))))))"#;

/// WAT module: tight loop of i32.loads from page 0.
const LOAD_LOOP: &str = r#"(module
  (memory (export "memory") 1 10)
  (func (export "run") (param $n i32)
    (local $i i32)
    (local $sink i32)
    (block $break
      (loop $loop
        (local.set $sink (i32.load (i32.const 0)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $loop (i32.lt_u (local.get $i) (local.get $n)))))))"#;

/// Mixed: alternating store then load, same page.
const STORE_LOAD_LOOP: &str = r#"(module
  (memory (export "memory") 1 10)
  (func (export "run") (param $n i32)
    (local $i i32)
    (local $sink i32)
    (block $break
      (loop $loop
        (i32.store (i32.const 0) (local.get $i))
        (local.set $sink (i32.load (i32.const 0)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $loop (i32.lt_u (local.get $i) (local.get $n)))))))"#;

/// Scatter stores across many pages (each iteration hits a different page).
/// This stresses the cold path (first fault) more than the hot path.
const SCATTER_STORE: &str = r#"(module
  (memory (export "memory") 256 256)
  (func (export "run") (param $n i32)
    (local $i i32)
    (local $addr i32)
    (block $break
      (loop $loop
        ;; addr = (i * 4096) & 0xFFFFFF — wraps within 16 MB
        (local.set $addr (i32.and (i32.mul (local.get $i) (i32.const 4096)) (i32.const 0xFFFFFF)))
        (i32.store (local.get $addr) (local.get $i))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $loop (i32.lt_u (local.get $i) (local.get $n)))))))"#;

/// Dirty tracking loop: stores only, passive_write_tracking, no faults.
const DIRTY_STORE_LOOP: &str = STORE_LOOP;

struct Instance {
    instance: wasmtime::Instance,
    store: wasmtime::Store<()>,
}

fn make_instance(wasm: &[u8]) -> Instance {
    make_instance_with_opt(wasm, wasmtime::OptLevel::Speed)
}

fn make_instance_no_opt(wasm: &[u8]) -> Instance {
    make_instance_with_opt(wasm, wasmtime::OptLevel::None)
}

fn make_instance_with_opt(wasm: &[u8], opt: wasmtime::OptLevel) -> Instance {
    let mut config = wasmtime::Config::new();
    config.cranelift_opt_level(opt);
    let engine = wasmtime::Engine::new(&config).unwrap();
    let module = wasmtime::Module::new(&engine, wasm).expect("compile");
    let mut store = wasmtime::Store::new(&engine, ());
    let mut linker = wasmtime::Linker::new(&engine);

    let fault_log: Arc<Mutex<Vec<(i32, i32)>>> = Arc::new(Mutex::new(Vec::new()));
    let log_clone = fault_log.clone();

    // These will only be called if the module imports them.
    let _ = linker.func_wrap(
        "uffd",
        "__uffd_fault",
        move |mut caller: wasmtime::Caller<'_, ()>, page_addr: i32, _is_store: i32| {
            log_clone.lock().unwrap().push((page_addr, _is_store));
            // Mark present in bitmap.
            let bitmap = caller
                .get_export("__uffd_bitmap")
                .and_then(|e| e.into_memory());
            if let Some(bm) = bitmap {
                let data = bm.data_mut(&mut caller);
                let pi = (page_addr as u32) / 4096;
                // Byte-per-page: present byte at pi * bpp.
                // For benchmarks, bpp varies but present is always at offset 0.
                let byte_idx = pi as usize; // works for bpp=1; for bpp>1 multiply
                if byte_idx < data.len() {
                    data[byte_idx] = 1;
                }
            }
        },
    );
    let _ = linker.func_wrap("uffd", "__uffd_wp_fault", |_: i32| {});
    let _ = linker.func_wrap("uffd", "__uffd_grow", |_: i32| -> i32 { -1 });

    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate");
    Instance { instance, store }
}

impl Instance {
    fn run(&mut self, n: i32) {
        let f = self
            .instance
            .get_typed_func::<(i32,), ()>(&mut self.store, "run")
            .expect("get run");
        f.call(&mut self.store, (n,)).expect("call run");
    }
}

fn compile_wat(wat: &str) -> Vec<u8> {
    wat::parse_str(wat).expect("parse wat")
}

fn transform(wasm: &[u8], config: &TransformConfig) -> Vec<u8> {
    wafl::transform(wasm, config).expect("transform")
}

fn bench_store_loop(c: &mut Criterion) {
    let original = compile_wat(STORE_LOOP);

    let missing_config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features { missing: true, ..Features::default() },
        stores_only: false,
    };
    let stores_only_config = TransformConfig {
        stores_only: true,
        ..missing_config.clone()
    };
    let dirty_config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features { passive_write_tracking: true, ..Features::default() },
        stores_only: true,
    };
    let fork_config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features { missing: true, passive_write_tracking: true, ..Features::default() },
        stores_only: false,
    };

    let instrumented_missing = transform(&original, &missing_config);
    let instrumented_stores_only = transform(&original, &stores_only_config);
    let instrumented_dirty = transform(&original, &dirty_config);
    let instrumented_fork = transform(&original, &fork_config);

    let n = 100_000i32;

    let mut group = c.benchmark_group("store_loop");
    group.bench_function("baseline", |b| {
        let mut inst = make_instance(&original);
        // Warm up: first iteration triggers any lazy init.
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.bench_function("missing", |b| {
        let mut inst = make_instance(&instrumented_missing);
        inst.run(1); // trigger fault for page 0
        b.iter(|| inst.run(n));
    });
    group.bench_function("missing_stores_only", |b| {
        let mut inst = make_instance(&instrumented_stores_only);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.bench_function("dirty_only", |b| {
        let mut inst = make_instance(&instrumented_dirty);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.bench_function("fork_missing+dirty", |b| {
        let mut inst = make_instance(&instrumented_fork);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.finish();
}

fn bench_load_loop(c: &mut Criterion) {
    let original = compile_wat(LOAD_LOOP);
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features { missing: true, ..Features::default() },
        stores_only: false,
    };
    let instrumented = transform(&original, &config);

    let n = 100_000i32;

    let mut group = c.benchmark_group("load_loop");
    group.bench_function("baseline", |b| {
        let mut inst = make_instance(&original);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.bench_function("missing", |b| {
        let mut inst = make_instance(&instrumented);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.finish();
}

fn bench_store_load_loop(c: &mut Criterion) {
    let original = compile_wat(STORE_LOAD_LOOP);
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features { missing: true, ..Features::default() },
        stores_only: false,
    };
    let instrumented = transform(&original, &config);

    let n = 100_000i32;

    let mut group = c.benchmark_group("store_load_loop");
    group.bench_function("baseline", |b| {
        let mut inst = make_instance(&original);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.bench_function("missing", |b| {
        let mut inst = make_instance(&instrumented);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.finish();
}

fn bench_scatter(c: &mut Criterion) {
    let original = compile_wat(SCATTER_STORE);
    let config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features { missing: true, ..Features::default() },
        stores_only: true,
    };
    let instrumented = transform(&original, &config);

    // Fewer iterations since scatter touches many pages.
    let n = 4096i32; // 4096 distinct pages

    let mut group = c.benchmark_group("scatter_store");
    group.bench_function("baseline", |b| {
        let mut inst = make_instance(&original);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.bench_function("missing_stores_only", |b| {
        let mut inst = make_instance(&instrumented);
        // Warm up all pages first so benchmark measures hot path.
        inst.run(n);
        b.iter(|| inst.run(n));
    });
    group.finish();
}

/// Same store loop but with cranelift optimizations disabled.
fn bench_store_loop_no_opt(c: &mut Criterion) {
    let original = compile_wat(STORE_LOOP);

    let missing_config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features { missing: true, ..Features::default() },
        stores_only: false,
    };
    let fork_config = TransformConfig {
        page_size: 4096,
        bitmap_mode: BitmapMode::SeparateMemory,
        features: Features { missing: true, passive_write_tracking: true, ..Features::default() },
        stores_only: false,
    };

    let instrumented_missing = transform(&original, &missing_config);
    let instrumented_fork = transform(&original, &fork_config);
    let n = 100_000i32;

    let mut group = c.benchmark_group("store_loop_no_opt");
    group.bench_function("baseline", |b| {
        let mut inst = make_instance_no_opt(&original);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.bench_function("missing", |b| {
        let mut inst = make_instance_no_opt(&instrumented_missing);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.bench_function("fork_missing+dirty", |b| {
        let mut inst = make_instance_no_opt(&instrumented_fork);
        inst.run(1);
        b.iter(|| inst.run(n));
    });
    group.finish();
}

/// Measure the cost of a wasm function call itself (call a no-op function).
fn bench_call_overhead(c: &mut Criterion) {
    // Module with a no-op function that's called in a loop.
    let with_call = wat::parse_str(r#"(module
      (func $noop (param i32))
      (func (export "run") (param $n i32)
        (local $i i32)
        (block $break
          (loop $loop
            (call $noop (local.get $i))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $loop (i32.lt_u (local.get $i) (local.get $n)))))))"#)
    .unwrap();

    let without_call = wat::parse_str(r#"(module
      (func (export "run") (param $n i32)
        (local $i i32)
        (block $break
          (loop $loop
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $loop (i32.lt_u (local.get $i) (local.get $n)))))))"#)
    .unwrap();

    let n = 100_000i32;
    let mut group = c.benchmark_group("call_overhead");
    group.bench_function("loop_only", |b| {
        let mut inst = make_instance(&without_call);
        b.iter(|| inst.run(n));
    });
    group.bench_function("loop_with_noop_call", |b| {
        let mut inst = make_instance(&with_call);
        b.iter(|| inst.run(n));
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_store_loop,
    bench_store_loop_no_opt,
    bench_load_loop,
    bench_store_load_loop,
    bench_scatter,
    bench_call_overhead,
);
criterion_main!(benches);
