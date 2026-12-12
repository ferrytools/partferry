//! Partferry engine – partition table model, parsers and (on Windows) live
//! disk enumeration. Exposed to the WinUI app through a small C ABI
//! (see [`ffi`]) that exchanges JSON strings.
//!
//! Nothing in this crate writes to a disk yet: the planner only simulates
//! operations; the elevated worker executes them via the Windows Storage API.

pub mod bootplan;
pub mod fat32;
pub mod ffi;
pub mod fs;
pub mod model;
pub mod mover;
pub mod plan;
pub mod table;
pub mod types;

// `pf_check` lets `cargo check` type-check the Windows backend on Linux CI/dev boxes.
#[cfg(any(windows, pf_check))]
pub mod windows;
#[cfg(any(windows, pf_check))]
pub mod windows_move;
#[cfg(any(windows, pf_check))]
pub mod windows_ops;

pub use model::{Disk, Partition, PartitionRole, PartitionStyle, Region};

/// Enumerate all disks of the running system.
pub fn enumerate_disks() -> Result<Vec<Disk>, String> {
    #[cfg(windows)]
    {
        windows::enumerate_disks()
    }
    #[cfg(not(windows))]
    {
        Err("live disk enumeration is only implemented on Windows".to_string())
    }
}

/// Read the partition layout of a raw disk image file.
pub fn inspect_image(path: &std::path::Path) -> Result<Disk, String> {
    let mut src = table::FileSource::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    table::read_disk(&mut src, &path.display().to_string(), None).map_err(|e| e.to_string())
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
