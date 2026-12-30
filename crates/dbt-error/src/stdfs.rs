//! Filesystem operations with path-aware error context.

use std::path::Path;

use crate::{FsResult, LiftableResult};

/// Create a directory and its parents, retaining the path on failure.
pub fn create_dir_all<P: AsRef<Path>>(path: P) -> FsResult<()> {
    let path = path.as_ref();
    std::fs::create_dir_all(path).lift(ectx!("Failed to create directory: {}", path.display()))
}

/// Rename a file, retaining both paths on failure.
pub fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> FsResult<()> {
    let from = from.as_ref();
    let to = to.as_ref();
    std::fs::rename(from, to).lift(ectx!(
        "Failed to move file {} to {}",
        from.display(),
        to.display()
    ))
}

/// Create a file, retaining the path on failure.
pub fn create_file<P: AsRef<Path>>(path: P) -> FsResult<std::fs::File> {
    let path = path.as_ref();
    std::fs::File::create(path).lift(ectx!("Failed to create file: {}", path.display()))
}
