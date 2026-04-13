use walrus::{GlobalId, MemoryId, Module};

use crate::config::{BitmapMode, TransformConfig};

/// Information about where the bitmap lives, used during instrumentation.
pub struct BitmapInfo {
    /// The original module memory (loads/stores to this memory are instrumented).
    pub main_memory: MemoryId,
    /// The wasm memory that contains the bitmap.
    pub bitmap_memory: MemoryId,
    /// Byte offset within that memory where the bitmap starts.
    pub base_offset: u32,
    /// How many bytes original memory references are shifted (only nonzero for SameMemoryLow).
    pub memory_shift: u32,
    /// Mutable global holding the bitmap base (only for SameMemoryHigh, so the
    /// host can relocate the bitmap when memory grows).
    pub bitmap_base_global: Option<GlobalId>,
}

/// Compute the bitmap size in bytes for a given memory size.
fn bitmap_byte_size(initial_wasm_pages: u32, config: &TransformConfig) -> u32 {
    let initial_bytes = initial_wasm_pages * 65536;
    let num_pages = initial_bytes / config.page_size;
    num_pages * config.features.bytes_per_page()
}

/// Set up the bitmap storage. Returns info needed by the instrumenter.
pub fn setup_bitmap(module: &mut Module, config: &TransformConfig) -> anyhow::Result<BitmapInfo> {
    let main_memory = find_main_memory(module)?;
    let initial_wasm_pages = module.memories.get(main_memory).initial as u32;
    let bitmap_bytes = bitmap_byte_size(initial_wasm_pages, config);

    match config.bitmap_mode {
        BitmapMode::SeparateMemory => {
            let bitmap_wasm_pages = ((bitmap_bytes as u64) + 65535) / 65536;

            let bitmap_memory =
                module
                    .memories
                    .add_local(false, false, bitmap_wasm_pages, None, None);

            module.exports.add("__uffd_bitmap", bitmap_memory);

            Ok(BitmapInfo {
                main_memory,
                bitmap_memory,
                base_offset: 0,
                memory_shift: 0,
                bitmap_base_global: None,
            })
        }
        BitmapMode::SameMemoryLow => {
            let shift = align_up(bitmap_bytes, config.page_size);

            let extra_wasm_pages = (shift as u64 + 65535) / 65536;
            let mem = module.memories.get_mut(main_memory);
            mem.initial += extra_wasm_pages;
            if let Some(ref mut max) = mem.maximum {
                *max += extra_wasm_pages;
            }

            Ok(BitmapInfo {
                main_memory,
                bitmap_memory: main_memory,
                base_offset: 0,
                memory_shift: shift,
                bitmap_base_global: None,
            })
        }
        BitmapMode::SameMemoryHigh => {
            let original_bytes = initial_wasm_pages * 65536;
            let extra_wasm_pages = ((bitmap_bytes as u64) + 65535) / 65536;

            let mem = module.memories.get_mut(main_memory);
            mem.initial += extra_wasm_pages;
            if let Some(ref mut max) = mem.maximum {
                *max += extra_wasm_pages;
            }

            // Mutable global so the host can relocate the bitmap on grow.
            let global_id = module.globals.add_local(
                walrus::ValType::I32,
                true,
                false,
                walrus::ConstExpr::Value(walrus::ir::Value::I32(original_bytes as i32)),
            );
            module.exports.add("__uffd_bitmap_base", global_id);

            Ok(BitmapInfo {
                main_memory,
                bitmap_memory: main_memory,
                base_offset: original_bytes,
                memory_shift: 0,
                bitmap_base_global: Some(global_id),
            })
        }
    }
}

fn find_main_memory(module: &Module) -> anyhow::Result<MemoryId> {
    module
        .memories
        .iter()
        .next()
        .map(|m| m.id())
        .ok_or_else(|| anyhow::anyhow!("module has no memory"))
}

fn align_up(value: u32, alignment: u32) -> u32 {
    (value + alignment - 1) & !(alignment - 1)
}
