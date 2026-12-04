#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};

use unvi_core::{
    AbiStatus, ImplementationState, ModuleClass, SymbolId, classify_module, find_binding,
};
use unvi_diagnostics::{Severity, record};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynamicResolution {
    Redirect { alias: &'static str },
    Pending { reason: &'static str },
    NativePassthrough,
    Unknown,
    Ambiguous { logical_modules: Vec<String> },
}

#[derive(Default)]
pub struct DynamicModuleRegistry {
    handles: Mutex<HashMap<usize, BTreeSet<String>>>,
}

impl DynamicModuleRegistry {
    /// Records the logical DLL name that produced a native module handle.
    /// Several Xbox DLL names may resolve to the same unvi.dll HMODULE.
    pub fn record_load(&self, handle: usize, logical_module: &str) -> Result<(), &'static str> {
        if handle == 0 {
            return Err("module handle is null");
        }
        let module = unvi_core::normalize_module(logical_module);
        if module.is_empty() {
            return Err("logical module name is empty");
        }
        self.handles
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(handle)
            .or_default()
            .insert(module);
        Ok(())
    }

    /// Removes a logical reference when the caller can identify which source
    /// DLL was released. A plain FreeLibrary(HMODULE) hook cannot infer this
    /// identity when multiple source DLLs share unvi.dll's handle.
    pub fn record_unload(&self, handle: usize, logical_module: &str) -> bool {
        let module = unvi_core::normalize_module(logical_module);
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(modules) = handles.get_mut(&handle) else {
            return false;
        };
        let removed = modules.remove(&module);
        if modules.is_empty() {
            handles.remove(&handle);
        }
        removed
    }

    /// Resolves a GetProcAddress-style lookup only when the handle still has
    /// one unambiguous logical source module.
    pub fn resolve_handle(&self, handle: usize, symbol: &SymbolId) -> DynamicResolution {
        let handles = self
            .handles
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(modules) = handles.get(&handle) else {
            return DynamicResolution::Unknown;
        };
        if modules.len() != 1 {
            return DynamicResolution::Ambiguous {
                logical_modules: modules.iter().cloned().collect(),
            };
        }
        let Some(module) = modules.iter().next() else {
            return DynamicResolution::Unknown;
        };
        resolve_dynamic(module, symbol)
    }
}

#[derive(Debug)]
pub struct RuntimeState {
    initialized: bool,
}

fn state() -> &'static RuntimeState {
    static STATE: OnceLock<RuntimeState> = OnceLock::new();
    STATE.get_or_init(|| {
        record(Severity::Info, "runtime", "UnVI runtime initialized");
        RuntimeState { initialized: true }
    })
}

pub fn initialize() -> bool {
    state().initialized
}

pub fn resolve_dynamic(module: &str, symbol: &SymbolId) -> DynamicResolution {
    let Some(binding) = find_binding(module, symbol) else {
        return match classify_module(module) {
            ModuleClass::WindowsNative => DynamicResolution::NativePassthrough,
            ModuleClass::NativeRuntime => DynamicResolution::NativePassthrough,
            ModuleClass::XboxRuntime => DynamicResolution::Pending {
                reason: "Xbox export has no verified implementation registered",
            },
            ModuleClass::GameProvided => DynamicResolution::NativePassthrough,
            ModuleClass::Unknown => DynamicResolution::Unknown,
        };
    };
    if binding.redirectable() {
        return DynamicResolution::Redirect {
            alias: binding.alias,
        };
    }
    match (binding.state, binding.abi) {
        (ImplementationState::Stubbed, AbiStatus::Provisional) => DynamicResolution::Pending {
            reason: "stub exists, ABI and behavior are not verified",
        },
        _ => DynamicResolution::Pending {
            reason: "export is not approved for redirection",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_resolver_fails_closed_for_provisional_dsp() {
        assert_eq!(
            resolve_dynamic("chad.dll", &SymbolId::Name("XDspActivate".into())),
            DynamicResolution::Pending {
                reason: "stub exists, ABI and behavior are not verified"
            }
        );
    }

    #[test]
    fn xmem_symbols_with_provisional_abi_are_not_redirected() {
        assert_eq!(
            resolve_dynamic("xmem.dll", &SymbolId::Name("XMemAlloc".into())),
            DynamicResolution::Pending {
                reason: "export is not approved for redirection"
            }
        );
    }

    #[test]
    fn dynamic_handle_keeps_the_logical_module_identity() {
        let registry = DynamicModuleRegistry::default();
        registry.record_load(0x1000, "chad.dll").unwrap();
        assert!(matches!(
            registry.resolve_handle(0x1000, &SymbolId::Name("XDspActivate".into())),
            DynamicResolution::Pending { .. }
        ));
        assert!(registry.record_unload(0x1000, "chad.dll"));
        assert_eq!(
            registry.resolve_handle(0x1000, &SymbolId::Name("XDspActivate".into())),
            DynamicResolution::Unknown
        );
    }

    #[test]
    fn shared_unvi_handle_fails_closed_when_source_modules_collide() {
        let registry = DynamicModuleRegistry::default();
        registry.record_load(0x2000, "chad.dll").unwrap();
        registry.record_load(0x2000, "xmem.dll").unwrap();
        assert_eq!(
            registry.resolve_handle(0x2000, &SymbolId::Name("XMemAlloc".into())),
            DynamicResolution::Ambiguous {
                logical_modules: vec!["chad.dll".into(), "xmem.dll".into()]
            }
        );
    }

    #[test]
    fn xg_symbols_with_provisional_abi_are_not_redirected() {
        assert_eq!(
            resolve_dynamic(
                "xg_xs.dll",
                &SymbolId::Name("XGCreateTextureComputer".into())
            ),
            DynamicResolution::Pending {
                reason: "export is not approved for redirection"
            }
        );
    }

    #[test]
    fn dstorage_factory_with_provisional_abi_is_not_redirected() {
        assert_eq!(
            resolve_dynamic("xcrdapi.dll", &SymbolId::Name("DStorageGetFactory".into())),
            DynamicResolution::Pending {
                reason: "export is not approved for redirection"
            }
        );
    }
}
