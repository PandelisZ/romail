//! Push: `IDLE` (RFC 2177) on the Inbox, on a connection of its own.
//!
//! The connection stays selected on the Inbox between calls. Each call
//! first asks (`NOOP`) for what happened while nobody was idling, then
//! idles until the server announces a change, the timeout passes or the
//! caller cancels. `IDLE` is ended and issued again before the server's
//! 30-minute limit, which also proves the connection is still alive.
//!
//! The wait sleeps in the kernel (`poll(2)` in [`crate::net::LineIo`]): an
//! idle account costs no wake-ups until the server speaks, the refresh or
//! the caller's timeout comes, the caller cancels (through the token's
//! hook) or the backend is closed (through the connection's waker).

use crate::backend::ImapBackend;
use crate::conn::{Conn, ImapError};
use crate::proto::{Cmd, Untagged};
use rumomail_core::account::ConnectionErrorKind;
use rumomail_core::backend::PushSignal;
use rumomail_core::{CancelToken, Error, Result};
use std::time::{Duration, Instant};

fn is_change(u: &Untagged) -> bool {
    matches!(
        u,
        Untagged::Exists(_)
            | Untagged::Expunge(_)
            | Untagged::Fetch { .. }
            | Untagged::Vanished { .. }
    )
}

impl ImapBackend {
    pub(crate) fn wait_for_push_impl(
        &self,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<PushSignal> {
        cancel.check()?;
        let mut slot = self.idle.lock();
        let epoch = self.pool.epoch();
        let mut conn = match slot.take() {
            Some(conn) => conn,
            None => self.open_conn(Some(cancel))?,
        };
        // This call's token wakes the wait (a kept connection may still
        // carry the previous call's), and `close` can wake it too.
        conn.set_cancel(Some(cancel.clone()));
        *self.idle_waker.lock() = Some(conn.waker());
        let provider = self.settings.provider;
        let result = self.idle_once(&mut conn, timeout, cancel, epoch);
        *self.idle_waker.lock() = None;
        conn.set_cancel(None);
        match result {
            Ok(signal) => {
                if self.pool.epoch() == epoch {
                    *slot = Some(conn);
                } else {
                    conn.shutdown();
                }
                Ok(signal)
            }
            Err(IdleEnd::Cancelled(clean)) => {
                if clean && self.pool.epoch() == epoch {
                    *slot = Some(conn);
                } else {
                    conn.shutdown();
                }
                Err(Error::Cancelled)
            }
            Err(IdleEnd::Unsupported) => {
                *slot = Some(conn);
                Err(Error::unsupported("push"))
            }
            Err(IdleEnd::Failed(e)) => {
                conn.shutdown();
                Err(e.into_error(provider, self.account_id))
            }
        }
    }

    fn idle_once(
        &self,
        conn: &mut Conn,
        timeout: Duration,
        cancel: &CancelToken,
        epoch: u64,
    ) -> std::result::Result<PushSignal, IdleEnd> {
        if !conn.has("IDLE") {
            return Err(IdleEnd::Unsupported);
        }
        let deadline = Instant::now() + timeout;
        let on_inbox = conn.selected.as_ref().is_some_and(|s| s.name == "INBOX");
        if on_inbox {
            // What happened since the last call ended.
            let response = conn.run(Cmd::new("NOOP"))?;
            if response.untagged.iter().any(is_change) {
                return Ok(PushSignal::Changed);
            }
        } else {
            conn.select("INBOX", None)?;
        }
        loop {
            let (tag, early) = conn.idle_start()?;
            if early.iter().any(is_change) {
                conn.idle_done(&tag).map_err(ImapError::Fail)?;
                return Ok(PushSignal::Changed);
            }
            let refresh_at = Instant::now() + self.tuning.idle_refresh;
            loop {
                let now = Instant::now();
                if now >= deadline || self.pool.epoch() != epoch {
                    let late = conn.idle_done(&tag).map_err(ImapError::Fail)?;
                    return Ok(if late.iter().any(is_change) {
                        PushSignal::Changed
                    } else {
                        PushSignal::Quiet
                    });
                }
                if now >= refresh_at {
                    let late = conn.idle_done(&tag).map_err(ImapError::Fail)?;
                    if late.iter().any(is_change) {
                        return Ok(PushSignal::Changed);
                    }
                    break;
                }
                // One sleep until the server speaks, the next deadline, a
                // cancellation or `close`; never a polling slice.
                let wait = deadline.min(refresh_at).saturating_duration_since(now);
                match conn.idle_poll(wait) {
                    Ok(Some(u)) if is_change(&u) => {
                        conn.idle_done(&tag).map_err(ImapError::Fail)?;
                        return Ok(PushSignal::Changed);
                    }
                    Ok(_) => {}
                    Err(fail) if fail.kind == ConnectionErrorKind::Cancelled => {
                        return Err(IdleEnd::Cancelled(false));
                    }
                    Err(fail) => return Err(IdleEnd::Failed(ImapError::Fail(fail))),
                }
                if cancel.is_cancelled() {
                    return Err(IdleEnd::Cancelled(false));
                }
            }
        }
    }
}

enum IdleEnd {
    /// Cancelled; whether `DONE` completed, leaving the connection usable.
    Cancelled(bool),
    Unsupported,
    Failed(ImapError),
}

impl From<ImapError> for IdleEnd {
    fn from(e: ImapError) -> Self {
        IdleEnd::Failed(e)
    }
}
