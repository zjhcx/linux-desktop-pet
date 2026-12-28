//! Library interface for pet-manager so desktop-pet can embed the scheduler directly.
pub mod config;
pub mod proc_scan;
pub mod runtime;
pub mod scheduler;
#[path = "../../engine/template.rs"]
pub mod template;
