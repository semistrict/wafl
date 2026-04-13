/// Where the page-state bitmap is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitmapMode {
    /// A second wasm memory (`__uffd_bitmap`) holds the bitmap.
    SeparateMemory,
    /// Bitmap at the start of the module's linear memory (offset 0).
    /// All original memory references are shifted up by the bitmap size.
    SameMemoryLow,
    /// Bitmap appended after the original memory region.
    SameMemoryHigh,
}

/// Which uffd-like features to enable.
#[derive(Debug, Clone, Copy, Default)]
pub struct Features {
    /// Fault on first access to an unmapped page.
    pub missing: bool,
    /// Fault on writes to write-protected pages.
    pub write_protect: bool,
    /// Passively track read accesses (set byte, no fault).
    pub passive_read_tracking: bool,
    /// Passively track write accesses (set byte, no fault).
    pub passive_write_tracking: bool,
}

impl Features {
    /// Number of bytes per page in the bitmap.
    /// Each feature gets its own byte — no bit packing.
    pub fn bytes_per_page(self) -> u32 {
        PageLayout::new(&self).bytes_per_page
    }
}

/// Byte offsets within the per-page bitmap entry.
/// Each feature gets a dedicated byte — the barrier code never needs
/// bit manipulation, just byte load/store.
pub(crate) struct PageLayout {
    pub bytes_per_page: u32,
    /// Byte offset of the present flag (0 = not present, non-zero = present).
    pub present: Option<u32>,
    /// Byte offset of the writable flag.
    pub writable: Option<u32>,
    /// Byte offset of the accessed flag.
    pub accessed: Option<u32>,
    /// Byte offset of the dirty flag.
    pub dirty: Option<u32>,
}

impl PageLayout {
    pub fn new(f: &Features) -> Self {
        let mut pos = 0;
        let present = if f.missing || f.write_protect {
            let p = pos;
            pos += 1;
            Some(p)
        } else {
            None
        };
        let writable = if f.write_protect {
            let p = pos;
            pos += 1;
            Some(p)
        } else {
            None
        };
        let accessed = if f.passive_read_tracking {
            let p = pos;
            pos += 1;
            Some(p)
        } else {
            None
        };
        let dirty = if f.passive_write_tracking {
            let p = pos;
            pos += 1;
            Some(p)
        } else {
            None
        };
        PageLayout {
            bytes_per_page: pos,
            present,
            writable,
            accessed,
            dirty,
        }
    }
}

/// Configuration for the wasm transformation.
#[derive(Debug, Clone)]
pub struct TransformConfig {
    /// Page size in bytes. Must be a power of two.
    pub page_size: u32,
    /// Where to store the bitmap.
    pub bitmap_mode: BitmapMode,
    /// Which features to enable.
    pub features: Features,
    /// Only instrument store instructions (not loads).
    /// Useful for write-tracking and copy-on-write patterns where reads
    /// should pass through without any overhead.
    pub stores_only: bool,
}

impl Default for TransformConfig {
    fn default() -> Self {
        Self {
            page_size: 4096,
            bitmap_mode: BitmapMode::SeparateMemory,
            features: Features {
                missing: true,
                ..Features::default()
            },
            stores_only: false,
        }
    }
}

impl TransformConfig {
    /// log2 of page_size, used for shifting addresses to page indices.
    pub fn page_shift(&self) -> u32 {
        self.page_size.trailing_zeros()
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.page_size.is_power_of_two() && self.page_size >= 16,
            "page_size must be a power of two >= 16, got {}",
            self.page_size
        );
        let f = &self.features;
        anyhow::ensure!(
            f.missing || f.write_protect || f.passive_read_tracking || f.passive_write_tracking,
            "at least one feature must be enabled"
        );
        if f.write_protect {
            anyhow::ensure!(
                f.missing,
                "write_protect requires missing (need present bit)"
            );
        }
        Ok(())
    }
}
