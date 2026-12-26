//! Temporary directories, and outputs that appear only once they are complete.
//!
//! Two rules live here, and both exist because breaking them destroys somebody
//! else's files. This crate only ever deletes a directory it created itself,
//! under a name nobody else can have. And an output replaces what was there
//! after it has been written in full, never before.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::{Error, Result};

/// A directory this process created, removed when dropped.
#[derive(Debug)]
pub struct TempDir(PathBuf);

impl TempDir {
    /// Create a new, empty, uniquely named directory inside `parent`.
    pub fn new_in(parent: &Path) -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        std::fs::create_dir_all(parent)?;
        loop {
            let dir = parent.join(format!(
                ".voxelkloud-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            // `create_dir`, not `create_dir_all`: a directory left behind by a
            // killed process that had this pid is not ours to reuse.
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::Io(e)),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// Everything the writers put at the top of an output directory.
const CLOUD_ENTRIES: [&str; 9] = [
    "metadata.json",
    "hierarchy.bin",
    "octree.bin",
    "ept.json",
    "ept-data",
    "ept-hierarchy",
    "tileset.json",
    "content",
    ".DS_Store",
];

/// An output being written beside its destination.
#[derive(Debug)]
pub struct StagedOutput {
    dir: TempDir,
    staged: PathBuf,
    output: PathBuf,
}

impl StagedOutput {
    /// Check that `output` may be replaced, and make room to write it.
    ///
    /// Refuses, before anything is written, an output that is or contains one
    /// of the `inputs`, and an existing directory holding anything a converter
    /// did not put there.
    pub fn new(output: &Path, inputs: &[PathBuf]) -> Result<Self> {
        let name = output.file_name().ok_or_else(|| {
            Error::Source(format!(
                "{} does not name a file or directory",
                output.display()
            ))
        })?;
        if let Ok(existing) = output.canonicalize() {
            for input in inputs {
                if input.canonicalize().is_ok_and(|i| i.starts_with(&existing)) {
                    return Err(Error::Source(format!(
                        "writing {} would replace the input {}",
                        output.display(),
                        input.display()
                    )));
                }
            }
            if existing.is_dir() {
                for entry in std::fs::read_dir(&existing)? {
                    let entry = entry?.file_name();
                    if !CLOUD_ENTRIES.iter().any(|known| entry == *known) {
                        return Err(Error::Source(format!(
                            "{} holds {}, which is not part of a point cloud. Not replacing it; \
                             choose another output or empty the directory yourself.",
                            output.display(),
                            entry.to_string_lossy()
                        )));
                    }
                }
            }
        }
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = TempDir::new_in(parent)?;
        Ok(Self {
            staged: dir.path().join(name),
            dir,
            output: output.to_path_buf(),
        })
    }

    /// Where to write. Same file name as the destination, same filesystem.
    pub fn path(&self) -> &Path {
        &self.staged
    }

    /// Move the finished output into place, replacing what was there.
    pub fn publish(self) -> Result<()> {
        let previous = self.dir.path().join(".previous");
        let replaced = self.output.symlink_metadata().is_ok();
        if replaced {
            std::fs::rename(&self.output, &previous)?;
        }
        if let Err(e) = std::fs::rename(&self.staged, &self.output) {
            if replaced {
                std::fs::rename(&previous, &self.output)?;
            }
            return Err(Error::Io(e));
        }
        Ok(())
    }
}
