# wafl

Transforms wasm binaries to intercept memory accesses with [userfaultfd](https://www.kernel.org/doc/html/latest/admin-guide/mm/userfaultfd.html)-style semantics.

Load and store instructions are rewritten to check a per-page bitmap before the access. When a page hasn't been seen before, the runtime calls a host-provided fault handler. This enables:

- **Missing-page faults** &mdash; lazy memory initialization, demand paging
- **Write protection** &mdash; copy-on-write, snapshotting
- **Passive dirty tracking** &mdash; incremental checkpointing, migration
- **Passive access tracking** &mdash; working-set estimation

Works with any wasm runtime (wasmtime, wasmer, V8, etc.) since the instrumentation is pure wasm &mdash; no runtime-specific hooks needed.

## Usage

```
wafl [OPTIONS] --output <OUTPUT> <INPUT>

Options:
  -o, --output <OUTPUT>            Output wasm file
      --page-size <PAGE_SIZE>      Page size in bytes (power of two, >= 16) [default: 4096]
      --bitmap-mode <BITMAP_MODE>  Bitmap storage mode: separate, same-low, same-high [default: separate]
      --missing                    Enable missing-page fault interception
      --write-protect              Enable write-protect fault interception
      --track-reads                Enable passive read-access tracking
      --track-writes               Enable passive write-access tracking
      --stores-only                Only instrument stores (skip loads entirely)
```

### As a library

```rust
use wafl::config::{BitmapMode, Features, TransformConfig};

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

let instrumented = wafl::transform(&original_wasm, &config)?;
```

The transformed module imports three functions from the `"uffd"` module that the host must provide:

| Import | Signature | Called when |
|--------|-----------|------------|
| `__uffd_fault` | `(page_addr: i32, is_store: i32)` | First access to an unmapped page |
| `__uffd_wp_fault` | `(page_addr: i32)` | Write to a write-protected page |
| `__uffd_grow` | `(delta: i32) -> i32` | `memory.grow` (replaces the original) |

The bitmap is exported as `__uffd_bitmap` (a separate wasm memory in the default `separate` mode).

## How it works

The bitmap uses **one byte per page per feature** (inspired by [JVM card tables](http://psy-lob-saw.blogspot.com/2014/10/the-jvm-write-barrier-card-marking.html)). No bit manipulation &mdash; the present check is a single byte load + test-for-zero, and the dirty mark is a single byte store.

Each load/store instruction is rewritten with an **inline barrier**:

```
original:  i32.store offset=0 (addr) (value)

rewritten: save value, save addr
           page_index = addr >> 12
           if bitmap[page_index] == 0:                    ;; byte load + eqz
               call __uffd_fault(page_index << 12, 1)     ;; cold path only
           bitmap[page_index + dirty_offset] = 1          ;; byte store, no load needed
           restore addr, value
           i32.store offset=0
```

The present check is fully inlined at every memory access site &mdash; the host fault handler is only called on the cold path (first access to each page). This is the same strategy hardware MMUs and garbage collectors use for write barriers.

Bulk memory operations (`memory.fill`, `memory.copy`, `memory.init`) are also instrumented with a range-checking loop that covers all affected pages.

## Performance

Measured on Apple M5, 100K iterations per benchmark, wasmtime 43. Numbers are for the **hot path** (page already present / bytes already set):

| Configuration | Overhead vs baseline | Per-access cost |
|---|---|---|
| `missing` (fault on first access) | 2.0x | ~0.24 ns |
| `missing` + `stores_only` | 1.8x | ~0.21 ns |
| `passive_write_tracking` only | 2.6x | ~0.40 ns |
| `missing` + `passive_write_tracking` (fork) | 1.9x | ~0.23 ns |

The `stores_only` flag skips load instrumentation entirely, reducing code size overhead for workloads that only need write tracking (COW, dirty pages).

### Binary size and transform time

Tested on pyodide (CPython compiled to wasm, 8.2 MB):

| Mode | Output size | Overhead | Transform time |
|---|---|---|---|
| Full (loads + stores) | 16 MB | +95% | ~2s |
| Stores only | 12 MB | +46% | ~1s |

The size increase comes from inlining the barrier at every memory access site (~10 wasm instructions per access). This is the cost of avoiding function call overhead on the hot path.

## Example: userspace fork with CPython

Unix `fork()` creates a child process that shares the parent's memory via copy-on-write: pages are shared read-only, and the kernel copies a page only when the child (or parent) writes to it. This is how preforking servers (gunicorn, unicorn, PHP-FPM) share a warmed-up interpreter across workers without duplicating the entire heap.

WebAssembly has no `fork()`, no virtual memory, and no MMU. wafl provides the building blocks to implement the same semantics in userspace: the dirty bitmap tells you exactly which pages a child modified, so you can restore the parent's state by copying back only those pages.

The `fork_simulation` test demonstrates this with CPython WASI:

1. Boot CPython (instrumented with `missing` + `passive_write_tracking`)
2. Run setup code &mdash; this is the "parent" state
3. Snapshot the linear memory (20 MB) &mdash; this is the shared baseline
4. Clear the dirty bitmap
5. Run "child" code that modifies state
6. Read the dirty bitmap &mdash; only 3 pages out of 5,120 were written
7. To spawn another child, restore those 3 dirty pages from the snapshot instead of copying the full 20 MB

Each subsequent child starts from the same clean snapshot. The dirty bitmap makes reset O(pages changed) instead of O(total memory).

## Testing

Fast tests (no downloads, runs in under a second):

```sh
cargo test
```

Full test suite including pyodide and CPython WASI (downloads ~40 MB on first run):

```sh
./scripts/fetch-test-data.sh
cargo test --release -- --ignored
```

Benchmarks:

```sh
cargo bench --bench barrier
```

### Test coverage

- **`tests/wat.rs`** (36 tests) &mdash; WAT-based tests covering all store widths (i32, i64, f32, f64 + sub-word variants), static/dynamic offsets, page boundaries, control flow (if/else, loops, blocks), bulk memory ops, `stores_only` mode, passive dirty/accessed byte verification
- **`tests/integration.rs`** (10 tests) &mdash; end-to-end tests using `wasm-encoder`, bug regression tests, pyodide transform+validate
- **`tests/cpython.rs`** (5 tests) &mdash; CPython WASI: missing faults, stores-only, dirty tracking, compute-heavy workloads, userspace fork simulation
