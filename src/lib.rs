pub(crate) mod bitmap;
pub mod config;
pub(crate) mod imports;
pub(crate) mod instrument;

use config::TransformConfig;

/// Transform a wasm binary to intercept memory accesses.
pub fn transform(wasm: &[u8], config: &TransformConfig) -> anyhow::Result<Vec<u8>> {
    config.validate()?;

    let mut module = walrus::Module::from_buffer(wasm)?;

    let imports = imports::add_imports(&mut module, &config.features);
    let bitmap = bitmap::setup_bitmap(&mut module, config)?;
    instrument::instrument_module(&mut module, config, &bitmap, &imports)?;

    Ok(module.emit_wasm())
}
