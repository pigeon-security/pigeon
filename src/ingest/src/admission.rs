//! Spool admission (docs/plans/ingest-stall.md, spool admission): before an object or an
//! archive member is written to the disk spool, its whole size is reserved against what the
//! spool can hold ([`crate::engine::Spool::capacity`]), so files staged at once never fill the
//! disk together. A reservation is a [`Ticket`]; it is given back when the last handle to it
//! drops (its spool file, or the task carrying it), on every path: success, failure, an early
//! return or a panic.
//!
//! Waiting is arranged so it cannot deadlock. Listed objects are admitted by the coordinator in
//! listing order and never wait inside a worker: an object that does not fit yet is simply not
//! sent until it does, and the objects before it, which hold the room, are decided first. An
//! archive's walk is the head of the order, so its members may wait, but only for room that is
//! sure to come back without the walk going on: a reservation is **pinned** while its file waits
//! on the walk (a listed object read and waiting for its decision, an archive being walked or
//! held for its members) and **releasing** otherwise (an upload in flight, a member waiting for
//! its decision). A member waits while releasing room would make it fit, and listed objects are
//! not admitted meanwhile; when only pinned room stands in its way it fails at once, unread.

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::Error;
use crate::engine::SpoolFile;

/// Reservations of one run.
#[derive(Default)]
pub struct Admission {
    state: Mutex<State>,
    freed: Condvar,
}

#[derive(Default)]
struct State {
    /// Bytes reserved now.
    reserved: u64,
    /// The pinned ones among them.
    pinned: u64,
    /// Walks waiting for room: listed objects are not admitted meanwhile.
    waiting: usize,
    /// The capacity last asked, for a file that grows past its reservation.
    capacity: u64,
    /// The most bytes reserved at once.
    peak: u64,
}

/// Why a member got no room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoRoom {
    /// Larger than the whole spool: it can never fit.
    TooLarge { size: u64, capacity: u64 },
    /// The room it needs is held by files that wait on this walk.
    Held { size: u64, free: u64 },
    /// The run is ending.
    Cancelled,
}

impl NoRoom {
    /// The error a member fails with.
    pub fn error(&self) -> Error {
        match self {
            NoRoom::TooLarge { size, capacity } => Error::Io(format!(
                "too large for scratch: {size} bytes > spool {capacity} bytes"
            )),
            NoRoom::Held { size, free } => Error::Io(format!(
                "no room in scratch: {size} bytes needed, {free} free while files wait on this archive"
            )),
            NoRoom::Cancelled => Error::Io("the run ended before there was room in scratch".into()),
        }
    }
}

impl Admission {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Bytes reserved now.
    pub fn reserved(&self) -> u64 {
        self.lock().reserved
    }

    /// The most bytes reserved at once so far.
    pub fn peak(&self) -> u64 {
        self.lock().peak
    }

    fn grant(self: &Arc<Self>, s: &mut State, size: u64, pinned: bool) -> Arc<Ticket> {
        s.reserved += size;
        if pinned {
            s.pinned += size;
        }
        s.peak = s.peak.max(s.reserved);
        Arc::new(Ticket {
            admission: Arc::clone(self),
            bytes: AtomicU64::new(size),
            pinned: AtomicBool::new(pinned),
        })
    }

    /// Reserves `size` bytes for a listed object, pinned until it is decided, if they fit in
    /// `capacity` now and no walk is waiting for room. Never waits.
    pub fn try_listed(self: &Arc<Self>, size: u64, capacity: u64) -> Option<Arc<Ticket>> {
        let mut s = self.lock();
        s.capacity = capacity;
        if s.waiting > 0 || s.reserved.saturating_add(size) > capacity {
            return None;
        }
        Some(self.grant(&mut s, size, true))
    }

    /// Reserves `size` bytes for an archive member (releasing), in `capacity()`; never waits.
    pub fn try_member(self: &Arc<Self>, size: u64, capacity: u64) -> Result<Arc<Ticket>, NoRoom> {
        let mut s = self.lock();
        s.capacity = capacity;
        if size > capacity {
            return Err(NoRoom::TooLarge { size, capacity });
        }
        if s.reserved.saturating_add(size) <= capacity {
            return Ok(self.grant(&mut s, size, false));
        }
        Err(NoRoom::Held {
            size,
            free: capacity.saturating_sub(s.reserved),
        })
    }

    /// Reserves `size` bytes for an archive member (releasing), waiting while room that is sure
    /// to come back would make it fit; `capacity` is asked again each time. Fails at once when it
    /// is larger than the spool, or when pinned room stands in its way.
    pub fn member(
        self: &Arc<Self>,
        size: u64,
        capacity: &dyn Fn() -> u64,
        cancel: &AtomicBool,
    ) -> Result<Arc<Ticket>, NoRoom> {
        let mut s = self.lock();
        let mut counted = false;
        let out = loop {
            let cap = capacity();
            s.capacity = cap;
            if size > cap {
                break Err(NoRoom::TooLarge {
                    size,
                    capacity: cap,
                });
            }
            if s.reserved.saturating_add(size) <= cap {
                break Ok(self.grant(&mut s, size, false));
            }
            let releasing = s.reserved - s.pinned;
            if releasing == 0 || s.pinned.saturating_add(size) > cap {
                break Err(NoRoom::Held {
                    size,
                    free: cap.saturating_sub(s.reserved),
                });
            }
            if cancel.load(Ordering::SeqCst) {
                break Err(NoRoom::Cancelled);
            }
            if !counted {
                counted = true;
                s.waiting += 1;
            }
            s = match self.freed.wait_timeout(s, Duration::from_millis(100)) {
                Ok((s, _)) => s,
                Err(e) => e.into_inner().0,
            };
        };
        if counted {
            s.waiting -= 1;
        }
        out
    }
}

/// One reservation. Given back when the last handle to it drops.
pub struct Ticket {
    admission: Arc<Admission>,
    bytes: AtomicU64,
    pinned: AtomicBool,
}

impl Ticket {
    /// Bytes reserved.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::SeqCst)
    }

    /// Pins the reservation (its file waits on a walk) or lets it count as releasing.
    pub fn pin(&self, on: bool) {
        let mut s = self.admission.lock();
        if self.pinned.swap(on, Ordering::SeqCst) == on {
            return;
        }
        let bytes = self.bytes();
        if on {
            s.pinned += bytes;
        } else {
            s.pinned = s.pinned.saturating_sub(bytes);
            drop(s);
            self.admission.freed.notify_all();
        }
    }

    /// Reserves `more` bytes besides, if they fit now; never waits.
    fn grow(&self, more: u64) -> bool {
        let mut s = self.admission.lock();
        if s.reserved.saturating_add(more) > s.capacity {
            return false;
        }
        s.reserved += more;
        if self.pinned.load(Ordering::SeqCst) {
            s.pinned += more;
        }
        s.peak = s.peak.max(s.reserved);
        self.bytes.fetch_add(more, Ordering::SeqCst);
        true
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let bytes = *self.bytes.get_mut();
        let mut s = self.admission.lock();
        s.reserved = s.reserved.saturating_sub(bytes);
        if *self.pinned.get_mut() {
            s.pinned = s.pinned.saturating_sub(bytes);
        }
        drop(s);
        self.admission.freed.notify_all();
    }
}

/// A spool file written within its reservation: a write past it reserves more if it fits now,
/// else fails (an object longer than listed, a member inflating past its declared size). Holds
/// the ticket for as long as the file lives.
pub struct Admitted {
    inner: Box<dyn SpoolFile>,
    ticket: Arc<Ticket>,
    pos: u64,
}

impl Admitted {
    pub fn new(inner: Box<dyn SpoolFile>, ticket: Arc<Ticket>) -> Self {
        Self {
            inner,
            ticket,
            pos: 0,
        }
    }
}

impl Read for Admitted {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for Admitted {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let end = self.pos.saturating_add(buf.len() as u64);
        let have = self.ticket.bytes();
        if end > have && !self.ticket.grow(end - have) {
            return Err(std::io::Error::other(format!(
                "the scratch space reserved for this file ({have} bytes) is spent"
            )));
        }
        let n = self.inner.write(buf)?;
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for Admitted {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.pos = self.inner.seek(to)?;
        Ok(self.pos)
    }
}
