//! Provider-neutral comparison of individual save files. Use this on a worker.
//! The store's account and project namespace are selected by the host.
//! No networking, automatic overwrites or deletion.

use std::{collections::BTreeMap, io};

/// A replica stores complete files by name. Creation must be conditional and atomic.
/// A provider that cannot guarantee this should return an unsupported-operation error.
pub trait Replica {
    /// Return the account's filenames for this game, including remote-only slots.
    ///
    /// # Errors
    /// Transport or permission failure.
    fn list(&self) -> io::Result<Vec<String>>;
    /// Fetch one object. Only a confirmed absence is `Ok(None)`.
    ///
    /// # Errors
    /// Transport, permission or integrity failures.
    fn get(&self, name: &str) -> io::Result<Option<Vec<u8>>>;
    /// Publish only if the key does not exist. Return false on a conflicting create.
    ///
    /// # Errors
    /// Quota, transport or permission failure.
    fn create(&mut self, name: &str, data: &[u8]) -> io::Result<bool>;
}

/// A conservative sync decision. A conflict requires an explicit user choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// No remote object yet.
    LocalOnly,
    /// Published and read back.
    Uploaded,
    /// The files are identical.
    Equal,
    /// Both replicas contain different data.
    Conflict,
}

/// Inspect one slot or publish it if missing. Never uploads backups or temporary files.
/// The caller owns the choice of whether to publish. A local file alone cannot prove
/// that a prior remote file has been deleted, so this is for explicit operations.
///
/// # Errors
/// Invalid slot names, damaged saves, provider errors or mismatched readback.
///
/// ```
/// use engine_save::cloud::{MemoryReplica, sync};
/// let mut remote = MemoryReplica::new(1_048_576);
/// assert!(sync(&mut remote, "slot.save.tmp", b"", true).is_err());
/// ```
pub fn sync(
    remote: &mut impl Replica,
    name: &str,
    local: &[u8],
    publish: bool,
) -> io::Result<Status> {
    if name.contains('/')
        || !name.to_ascii_lowercase().ends_with(".save")
        || super::user_path(std::path::Path::new(""), &format!("user://{name}")).is_none()
    {
        return Err(io::Error::other("expected a single .save filename"));
    }
    super::decode(local).map_err(io::Error::other)?;
    if let Some(other) = remote.get(name)? {
        return Ok(if other == local {
            Status::Equal
        } else {
            Status::Conflict
        });
    }
    if !publish {
        return Ok(Status::LocalOnly);
    }
    if !remote.create(name, local)? {
        return Ok(Status::Conflict);
    }
    if remote.get(name)?.as_deref() != Some(local) {
        return Err(io::Error::other("replica readback failed"));
    }
    Ok(Status::Uploaded)
}

/// An isolated in-memory replica for testing without a platform account.
#[derive(Debug)]
pub struct MemoryReplica {
    files: BTreeMap<String, Vec<u8>>,
    remaining: usize,
}
impl MemoryReplica {
    /// Start empty with a byte quota.
    pub fn new(quota: usize) -> Self {
        Self {
            files: BTreeMap::new(),
            remaining: quota,
        }
    }
}
impl Replica for MemoryReplica {
    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.files.keys().cloned().collect())
    }
    fn get(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.files.get(name).cloned())
    }
    fn create(&mut self, name: &str, data: &[u8]) -> io::Result<bool> {
        if self.files.contains_key(name) {
            return Ok(false);
        }
        self.remaining = self
            .remaining
            .checked_sub(data.len())
            .ok_or_else(|| io::Error::other("replica quota exhausted"))?;
        self.files.insert(name.to_owned(), data.to_vec());
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_then_publish_then_diverge() -> io::Result<()> {
        let save = |tick| {
            crate::text_file(
                &format!("[save version=1 tick={tick}]\n"),
                &crate::SaveHeader::default(),
            )
            .map_err(io::Error::other)
        };
        let a = save(1)?;
        let b = save(2)?;
        let mut r = MemoryReplica::new(a.len());
        let n = "quick.save";
        assert_eq!(sync(&mut r, n, &a, false)?, Status::LocalOnly);
        assert_eq!(sync(&mut r, n, &a, true)?, Status::Uploaded);
        assert_eq!(sync(&mut r, n, &a, true)?, Status::Equal);
        assert_eq!(sync(&mut r, n, &b, true)?, Status::Conflict);
        assert!(sync(&mut r, "another.save", &b, true).is_err());
        assert_eq!(r.list()?, vec![n]);
        assert_eq!(r.get(n)?.as_deref(), Some(a.as_slice()));
        for invalid in ["x.save.bak", "x.save.tmp", "../x.save", "a\\x.save"] {
            assert!(sync(&mut r, invalid, &a, true).is_err());
        }
        assert!(sync(&mut r, n, b"broken", true).is_err());
        Ok(())
    }
}
