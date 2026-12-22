// SPDX-License-Identifier: MPL-2.0

//! A queue of what a client sends, counted in bytes. Its reader may wait on the VM meanwhile,
//! and neither a data channel nor the broker's stream can be left unread for that long (the
//! media and the end of the user's access come the same way): what waits is kept, up to a limit.
//! Past it, the queue takes nothing more and its reader is told: the session ends rather than
//! the server's memory.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{mpsc, watch};

/// What an item counts for beyond its bytes: its place in the queue and its allocation, so that
/// many small or empty messages count too.
const ITEM: usize = 128;

/// The queue is over its limit, now or earlier.
#[derive(Debug, PartialEq, Eq)]
pub struct Full;

struct Count {
    waiting: AtomicUsize,
    limit: usize,
    overflowed: watch::Sender<bool>,
}

pub struct Sender<T> {
    items: mpsc::UnboundedSender<(T, usize)>,
    count: Arc<Count>,
}

// Not derived: that would ask `T: Clone`.
impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            items: self.items.clone(),
            count: self.count.clone(),
        }
    }
}

pub struct Receiver<T> {
    items: mpsc::UnboundedReceiver<(T, usize)>,
    count: Arc<Count>,
}

/// A queue whose items wait within `limit` bytes.
pub fn channel<T>(limit: usize) -> (Sender<T>, Receiver<T>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let count = Arc::new(Count {
        waiting: AtomicUsize::new(0),
        limit,
        overflowed: watch::Sender::new(false),
    });
    (
        Sender {
            items: sender,
            count: count.clone(),
        },
        Receiver {
            items: receiver,
            count,
        },
    )
}

impl<T> Sender<T> {
    /// Queue `item`, which holds `bytes`. Once it does not fit, nothing does any more.
    pub fn send(&self, item: T, bytes: usize) -> Result<(), Full> {
        if *self.count.overflowed.borrow() {
            return Err(Full);
        }
        let bytes = bytes.saturating_add(ITEM);
        let before = self.count.waiting.fetch_add(bytes, Ordering::AcqRel);
        if before.saturating_add(bytes) > self.count.limit {
            self.count.waiting.fetch_sub(bytes, Ordering::AcqRel);
            self.count.overflowed.send_replace(true);
            return Err(Full);
        }
        // The reader gone, the session is already ending.
        let _ = self.items.send((item, bytes));
        Ok(())
    }

    /// The bytes that wait now.
    pub fn waiting(&self) -> usize {
        self.count.waiting.load(Ordering::Acquire)
    }
}

impl<T> Receiver<T> {
    /// The next item; `None` once the senders are gone. Cancel-safe.
    pub async fn recv(&mut self) -> Option<T> {
        let (item, bytes) = self.items.recv().await?;
        self.count.waiting.fetch_sub(bytes, Ordering::AcqRel);
        Some(item)
    }

    #[cfg(test)]
    pub fn try_recv(&mut self) -> Option<T> {
        let (item, bytes) = self.items.try_recv().ok()?;
        self.count.waiting.fetch_sub(bytes, Ordering::AcqRel);
        Some(item)
    }

    /// Resolves when the queue went over its limit, whether its items are read or not.
    pub fn overflowed(&self) -> impl Future<Output = ()> + Send + use<T> {
        let mut overflowed = self.count.overflowed.subscribe();
        async move {
            if overflowed.wait_for(|over| *over).await.is_err() {
                std::future::pending().await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    /// Items wait up to the limit, and what is read makes room.
    #[tokio::test]
    async fn read_items_make_room() {
        let (tx, mut rx) = channel(2 * (ITEM + 100));
        for round in 0..10 {
            assert_eq!(tx.send(round, 100), Ok(()));
            assert_eq!(tx.send(round, 100), Ok(()));
            assert_eq!(rx.recv().await, Some(round));
            assert_eq!(rx.recv().await, Some(round));
            assert_eq!(tx.waiting(), 0);
        }
        assert!(rx.overflowed().now_or_never().is_none());
    }

    /// Past the limit nothing more is taken, even with room again, and the reader is told
    /// without reading. What fitted is still there.
    #[tokio::test]
    async fn an_overflow_is_final() {
        let (tx, mut rx) = channel(ITEM + 100);
        let overflowed = rx.overflowed();
        assert_eq!(tx.send(1, 100), Ok(()));
        assert_eq!(tx.send(2, 0), Err(Full));
        assert!(overflowed.now_or_never().is_some());
        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(tx.send(3, 0), Err(Full));
        // Told as well to who asks later, the senders gone.
        drop(tx);
        assert!(rx.overflowed().now_or_never().is_some());
        assert_eq!(rx.recv().await, None);
    }

    /// Empty items count: they do not pile up for free.
    #[test]
    fn empty_items_count() {
        let (tx, _rx) = channel(10 * ITEM);
        let taken = (0..1000).take_while(|_| tx.send((), 0).is_ok()).count();
        assert_eq!(taken, 10);
    }
}
