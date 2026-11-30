//! The spool: files in one directory, named by a counter, removed when dropped. What it can
//! hold is its budget within the real free space of its disk, less a safety margin
//! (docs/plans/ingest-stall.md, spool admission).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pigeon_ingest::Error;
use pigeon_ingest::engine::{Spool, SpoolFile};

/// A spool in a directory with a byte budget. File names are a counter, never a source name.
pub struct DirSpool {
    dir: PathBuf,
    budget: u64,
    counter: AtomicU64,
    held: Arc<AtomicU64>,
    /// The largest file staged in memory, and the most bytes staged in memory at once.
    memory: Option<(u64, u64)>,
}

/// The most room kept free on the spool's disk: a full disk fails every write on it.
const MARGIN_BYTES: u64 = 1 << 30;

/// The room kept free on a disk of `total` usable bytes: a twentieth of it, at most
/// [`MARGIN_BYTES`].
fn margin(total: u64) -> u64 {
    (total / 20).min(MARGIN_BYTES)
}

/// Bytes an unprivileged writer may still use on the filesystem holding `dir`, if known.
fn disk_free(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a NUL-terminated string and `st` is written by a successful call.
    let st = unsafe {
        if libc::statvfs(path.as_ptr(), st.as_mut_ptr()) != 0 {
            return None;
        }
        st.assume_init()
    };
    #[allow(clippy::unnecessary_cast)]
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

impl DirSpool {
    /// Uses `dir` (made if missing) with room for `budget` bytes.
    pub fn new(dir: PathBuf, budget: u64) -> Result<Self, Error> {
        std::fs::create_dir_all(&dir)
            .map_err(|e| Error::Io(format!("cannot make the spool directory: {e}")))?;
        Ok(Self {
            dir,
            budget,
            counter: AtomicU64::new(0),
            held: Arc::new(AtomicU64::new(0)),
            memory: None,
        })
    }

    /// Stages files up to `limit` bytes in memory, at most `budget` bytes at once, instead of
    /// the engine's default (docs/plans/ingest-bytes.md).
    pub fn with_memory(mut self, limit: u64, budget: u64) -> Self {
        self.memory = Some((limit, budget));
        self
    }

    /// The spool directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Spool for DirSpool {
    fn create(&self) -> Result<Box<dyn SpoolFile>, Error> {
        let n = self.counter.fetch_add(1, Ordering::SeqCst);
        let path = self.dir.join(format!("spool-{n}.tmp"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| Error::Io(format!("cannot make a spool file: {e}")))?;
        Ok(Box::new(Handle {
            file,
            path,
            held: Arc::clone(&self.held),
            pos: 0,
            len: 0,
        }))
    }

    fn free_bytes(&self) -> u64 {
        self.capacity()
            .saturating_sub(self.held.load(Ordering::SeqCst))
    }

    /// The budget, within the disk's free space now plus what this spool's own files hold
    /// there less [`margin`]: what files written now can take, other users of the disk
    /// counted.
    fn capacity(&self) -> u64 {
        let held = self.held.load(Ordering::SeqCst);
        let disk = disk_free(&self.dir).map_or(u64::MAX, |free| {
            let room = free.saturating_add(held);
            room.saturating_sub(margin(room))
        });
        self.budget.min(disk)
    }

    fn memory_limit(&self) -> u64 {
        self.memory
            .map_or(pigeon_ingest::engine::MEMORY_BYTES, |(limit, _)| limit)
    }

    fn memory_budget(&self) -> u64 {
        self.memory.map_or(u64::MAX, |(_, budget)| budget)
    }
}

/// One spool file. Counts its length against the spool and deletes itself on drop.
struct Handle {
    file: File,
    path: PathBuf,
    held: Arc<AtomicU64>,
    pos: u64,
    len: u64,
}

impl Read for Handle {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for Handle {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(buf)?;
        self.pos += n as u64;
        if self.pos > self.len {
            self.held.fetch_add(self.pos - self.len, Ordering::SeqCst);
            self.len = self.pos;
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl Seek for Handle {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.pos = self.file.seek(to)?;
        Ok(self.pos)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.held.fetch_sub(self.len, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.path);
    }
}
