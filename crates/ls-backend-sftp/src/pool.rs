//! Pool of SSH connections. Slots are filled lazily; a broken connection is
//! replaced the next time its slot is used.

use crate::conn::{Conn, Shared};
use ls_vfs::Result;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

struct Slot {
    /// Leases currently using (or waiting for) this slot.
    load: AtomicUsize,
    /// Hint: the slot holds a connection (it may have died since).
    connected: AtomicBool,
    conn: tokio::sync::Mutex<Option<Arc<Conn>>>,
}

pub(crate) struct Pool {
    shared: Arc<Shared>,
    slots: Vec<Slot>,
    pick: Mutex<()>,
    opened: AtomicUsize,
}

/// One unit of `load` on a slot, given back when dropped (also when a
/// connection attempt is cancelled half way).
struct Reservation {
    pool: Arc<Pool>,
    slot: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.pool.slots[self.slot].load.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A connection borrowed from the pool; its slot counts as busy until dropped.
pub(crate) struct Lease {
    reservation: Reservation,
    pub conn: Arc<Conn>,
}

impl Lease {
    pub(crate) fn slot(&self) -> usize {
        self.reservation.slot
    }
}

impl Deref for Lease {
    type Target = Arc<Conn>;
    fn deref(&self) -> &Arc<Conn> {
        &self.conn
    }
}

impl Pool {
    pub(crate) fn new(shared: Arc<Shared>, size: usize) -> Arc<Self> {
        let slots = (0..size.max(1))
            .map(|_| Slot {
                load: AtomicUsize::new(0),
                connected: AtomicBool::new(false),
                conn: tokio::sync::Mutex::new(None),
            })
            .collect();
        Arc::new(Self { shared, slots, pick: Mutex::new(()), opened: AtomicUsize::new(0) })
    }

    pub(crate) fn size(&self) -> usize {
        self.slots.len()
    }

    /// Connections established over the pool's lifetime (replacements included).
    pub(crate) fn opened(&self) -> usize {
        self.opened.load(Ordering::Relaxed)
    }

    /// Connections currently held.
    pub(crate) fn connected(&self) -> usize {
        self.slots.iter().filter(|s| s.connected.load(Ordering::Relaxed)).count()
    }

    /// For bulk data: the least busy slot, opening a new connection rather
    /// than sharing a busy one while the pool has room.
    pub(crate) async fn data(self: &Arc<Self>) -> Result<Lease> {
        let reservation = self.reserve(false);
        self.lease(reservation).await
    }

    /// For metadata: reuse an existing connection instead of growing the pool.
    pub(crate) async fn meta(self: &Arc<Self>) -> Result<Lease> {
        let reservation = self.reserve(true);
        self.lease(reservation).await
    }

    fn reserve(self: &Arc<Self>, connected_only: bool) -> Reservation {
        // Picking the least loaded slot and counting ourselves in must be one step.
        let _g = self.pick.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| !connected_only || s.connected.load(Ordering::Relaxed))
            // Least loaded first; among equals prefer one that is already connected.
            .min_by_key(|(i, s)| (s.load.load(Ordering::Relaxed), !s.connected.load(Ordering::Relaxed), *i))
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.slots[slot].load.fetch_add(1, Ordering::Relaxed);
        Reservation { pool: self.clone(), slot }
    }

    async fn lease(self: &Arc<Self>, reservation: Reservation) -> Result<Lease> {
        let s = &self.slots[reservation.slot];
        // Holding the slot's lock while connecting makes others assigned to it wait for the same connection.
        let mut guard = s.conn.lock().await;
        if let Some(c) = guard.as_ref().filter(|c| c.alive()) {
            return Ok(Lease { reservation, conn: c.clone() });
        }
        if let Some(dead) = guard.take() {
            s.connected.store(false, Ordering::Relaxed);
            dead.shutdown().await;
        }
        let conn = Arc::new(Conn::open(&self.shared).await?);
        *guard = Some(conn.clone());
        s.connected.store(true, Ordering::Relaxed);
        self.opened.fetch_add(1, Ordering::Relaxed);
        Ok(Lease { reservation, conn })
    }

    /// Drop all connections. The pool stays usable; connections reopen on demand.
    pub(crate) async fn close(&self) {
        for s in &self.slots {
            if let Some(c) = s.conn.lock().await.take() {
                s.connected.store(false, Ordering::Relaxed);
                c.shutdown().await;
            }
        }
    }
}
