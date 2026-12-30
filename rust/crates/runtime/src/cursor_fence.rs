//! Legacy storage adapter for the shared Nexus A2A reader. Stream receivers
//! use VFS read receipts directly and never enter this adapter.

use std::io;

use crate::fs_backend::{FsBackend, VersionToken, WriteOutcome};

pub use a2a::legacy::CursorGuarantee;

pub(crate) type RegisterCursor = a2a::legacy::Cursor<dyn FsBackend>;

impl a2a::legacy::Storage for dyn FsBackend + '_ {
    fn fenced_locks(&self) -> bool {
        FsBackend::fenced_locks(self)
    }

    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        FsBackend::read(self, path)
    }

    fn write(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        FsBackend::write(self, path, bytes)
    }

    fn write_atomic(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        if let Some((dir, _)) = path.rsplit_once('/') {
            FsBackend::create_dir_all(self, dir)?;
        }
        FsBackend::write_atomic(self, path, bytes)
    }

    fn read_versioned(&self, path: &str) -> io::Result<Option<(Vec<u8>, VersionToken)>> {
        FsBackend::read_versioned(self, path)
    }

    fn write_if_version(
        &self,
        path: &str,
        expected: Option<&VersionToken>,
        bytes: &[u8],
    ) -> io::Result<WriteOutcome> {
        FsBackend::write_if_version(self, path, expected, bytes)
    }

    fn warn(&self, path: &str, error: &str) {
        tracing::warn!(%path, %error, "legacy mailbox delivery history unavailable");
    }
}
