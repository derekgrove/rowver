//! Atomic file replacement helper: writes to a staged sibling path, syncs, and renames over target.

use std::path::Path;

/// Runs `write` to populate `staged`, optionally fsyncs it, validates via `ready`, and renames it
/// over `target` (preserving permissions). Removes `staged` on any error.
pub(crate) fn in_place<E>(
    staged: &Path,
    target: &Path,
    sync: bool,
    write: impl FnOnce() -> Result<(), E>,
    ready: impl FnOnce() -> Result<(), E>,
    failed: impl Fn(&Path, std::io::Error) -> E,
) -> Result<(), E> {
    let put = write()
        .and_then(|()| {
            if sync {
                std::fs::File::open(staged)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| failed(staged, e))
            } else {
                Ok(())
            }
        })
        .and_then(|()| ready())
        .and_then(|()| {
            rowver::write::moved_over(
                staged,
                target,
                std::fs::metadata(target).ok().map(|was| was.permissions()),
            )
            .map_err(|e| failed(target, e))
        });
    if put.is_err() {
        let _ = std::fs::remove_file(staged);
    }
    put
}
