//! Dump the native code wasmtime generates for the barrier functions.
//! Run with: cargo bench --bench dump_asm -- --profile-time=1
//!
//! Actually, this is simpler as a test binary. Let's just dump the wasm
//! text of the instrumented module so we can count instructions precisely.

use wafl::config::{BitmapMode, Features, TransformConfig};

fn main() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "run") (param $n i32)
        (local $i i32)
        (block $break
          (loop $loop
            (i32.store (i32.const 0) (local.get $i))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $loop (i32.lt_u (local.get $i) (local.get $n)))))))"#;

    let original = wat::parse_str(wat).expect("parse wat");

    let configs: Vec<(&str, TransformConfig)> = vec![
        ("missing", TransformConfig {
            page_size: 4096,
            bitmap_mode: BitmapMode::SeparateMemory,
            features: Features { missing: true, ..Features::default() },
            stores_only: false,
        }),
        ("dirty_only", TransformConfig {
            page_size: 4096,
            bitmap_mode: BitmapMode::SeparateMemory,
            features: Features { passive_write_tracking: true, ..Features::default() },
            stores_only: true,
        }),
        ("fork", TransformConfig {
            page_size: 4096,
            bitmap_mode: BitmapMode::SeparateMemory,
            features: Features { missing: true, passive_write_tracking: true, ..Features::default() },
            stores_only: false,
        }),
    ];

    for (name, config) in &configs {
        let transformed = wafl::transform(&original, config).expect("transform");
        let wat_text = wasmprinter::print_bytes(&transformed).expect("print wasm");

        eprintln!("=== {} ({} bytes wasm) ===", name, transformed.len());
        // Print just the check_write and check_read functions.
        let mut in_func = false;
        let mut func_name = String::new();
        let mut depth = 0i32;
        for line in wat_text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("(func $__uffd_check_") {
                in_func = true;
                func_name = trimmed.split_whitespace().nth(1).unwrap_or("?").to_string();
                depth = 1;
                eprintln!("{}", line);
                continue;
            }
            if in_func {
                depth += trimmed.matches('(').count() as i32;
                depth -= trimmed.matches(')').count() as i32;
                eprintln!("{}", line);
                if depth <= 0 {
                    in_func = false;
                    eprintln!();
                }
            }
        }
    }
}
