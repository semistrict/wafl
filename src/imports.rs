use walrus::{FunctionId, Module, ValType};

use crate::config::Features;

/// Import IDs added to the module.
pub struct UffdImports {
    /// `__uffd_fault(page_addr: i32, is_store: i32) -> void`
    pub fault: Option<FunctionId>,
    /// `__uffd_wp_fault(page_addr: i32) -> void`
    pub wp_fault: Option<FunctionId>,
    /// `__uffd_grow(delta_pages: i32) -> i32` — always present.
    pub grow: FunctionId,
}

const MODULE: &str = "uffd";

pub fn add_imports(module: &mut Module, features: &Features) -> UffdImports {
    let fault = if features.missing {
        let ty = module.types.add(
            &[ValType::I32, ValType::I32],
            &[],
        );
        let (id, _) = module.add_import_func(MODULE, "__uffd_fault", ty);
        Some(id)
    } else {
        None
    };

    let wp_fault = if features.write_protect {
        let ty = module.types.add(&[ValType::I32], &[]);
        let (id, _) = module.add_import_func(MODULE, "__uffd_wp_fault", ty);
        Some(id)
    } else {
        None
    };

    // Always add grow interception if any feature is enabled (we need to
    // control memory expansion).
    let ty = module.types.add(&[ValType::I32], &[ValType::I32]);
    let (grow_id, _) = module.add_import_func(MODULE, "__uffd_grow", ty);

    UffdImports {
        fault,
        wp_fault,
        grow: grow_id,
    }
}
