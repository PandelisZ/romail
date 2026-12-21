//! A small bounded pool of signed-in connections for one account.
//!
//! The pool only stores and counts connections; opening them and probing
//! stale ones is the backend's business. A connection the caller reports
//! as broken is dropped instead of returned, and [`Pool::close`] makes every
//! connection that is out on lease be dropped when it comes back.

use crate::conn::Conn;
use parking_lot::{Condvar, Mutex};

struct Inner {
    idle: Vec<Conn>,
    /// Connections that exist (idle or leased).
    live: usize,
    epoch: u64,
}

pub struct Pool {
    inner: Mutex<Inner>,
    freed: Condvar,
    max: usize,
}

/// What [`Pool::acquire`] hands out.
// A short-lived return value, moved once into the caller's `Conn`; boxing
// it would add an allocation to every checkout to save a few stack bytes.
#[allow(clippy::large_enum_variant)]
pub enum Slot {
    /// An idle connection.
    Reuse(Conn),
    /// Permission to open a new one (already counted).
    Open,
}

impl Pool {
    pub fn new(max: usize) -> Self {
        Pool {
            inner: Mutex::new(Inner {
                idle: Vec::new(),
                live: 0,
                epoch: 0,
            }),
            freed: Condvar::new(),
            max: max.max(1),
        }
    }

    pub fn max(&self) -> usize {
        self.max
    }

    /// An idle connection (preferring one that has `prefer` selected), or
    /// permission to open one. Blocks while the pool is at its limit.
    pub fn acquire(&self, prefer: Option<&str>) -> (Slot, u64) {
        let mut inner = self.inner.lock();
        loop {
            if !inner.idle.is_empty() {
                let at = prefer
                    .and_then(|name| {
                        inner
                            .idle
                            .iter()
                            .position(|c| c.selected.as_ref().is_some_and(|s| s.name == name))
                    })
                    .or_else(|| {
                        // Otherwise disturb a connection with nothing
                        // selected rather than one parked on a mailbox.
                        inner.idle.iter().position(|c| c.selected.is_none())
                    })
                    .unwrap_or(inner.idle.len() - 1);
                let conn = inner.idle.swap_remove(at);
                return (Slot::Reuse(conn), inner.epoch);
            }
            if inner.live < self.max {
                inner.live += 1;
                return (Slot::Open, inner.epoch);
            }
            self.freed.wait(&mut inner);
        }
    }

    /// Give a leased slot back: `Some` to keep the connection, `None` when
    /// it broke or was never opened.
    pub fn release(&self, conn: Option<Conn>, epoch: u64) {
        let mut inner = self.inner.lock();
        match conn {
            Some(conn) if epoch == inner.epoch => inner.idle.push(conn),
            Some(mut conn) => {
                conn.shutdown();
                inner.live = inner.live.saturating_sub(1);
            }
            None => inner.live = inner.live.saturating_sub(1),
        }
        drop(inner);
        self.freed.notify_one();
    }

    pub fn epoch(&self) -> u64 {
        self.inner.lock().epoch
    }

    /// Connections that currently exist.
    pub fn live(&self) -> usize {
        self.inner.lock().live
    }

    /// Close idle connections now and leased ones as they return.
    pub fn close(&self) {
        let mut inner = self.inner.lock();
        inner.epoch += 1;
        let idle = std::mem::take(&mut inner.idle);
        inner.live = inner.live.saturating_sub(idle.len());
        drop(inner);
        for mut conn in idle {
            conn.shutdown();
        }
        self.freed.notify_all();
    }
}
