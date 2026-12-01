//! Node-local sandbox and memory-pool services.
#![deny(missing_docs)]

pub mod api;
pub use image_maintenance::start_image_maintenance;
mod daemon;
mod image_maintenance;
mod image_repository;
mod memory_pool;
mod native;
mod pressure;
mod runtime;
