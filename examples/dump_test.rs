fn main() {
    let wat = r#"(module
      (memory (export "memory") 1 10)
      (func (export "test") (result i32)
        (i32.store (i32.const 0) (i32.const 42))
        (i32.load (i32.const 0))))"#;
    let wasm = wat::parse_str(wat).unwrap();
    let config = wafl::config::TransformConfig::default();
    let out = wafl::transform(&wasm, &config).unwrap();
    let text = wasmprinter::print_bytes(&out).unwrap();
    eprintln!("{}", text);
}
