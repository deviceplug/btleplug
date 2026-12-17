pub mod adapter_manager;
#[cfg(any(target_os = "windows", test))]
pub(crate) mod pending_query;
pub mod util;
