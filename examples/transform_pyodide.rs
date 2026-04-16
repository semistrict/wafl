fn main() {
    let wasm = std::fs::read("target/test-cache/pyodide.asm.wasm").expect("read pyodide");
    let config = wafl::config::TransformConfig::default();
    let _out = wafl::transform(&wasm, &config).expect("transform");
}
