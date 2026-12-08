/*
Copyright 2025 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

//! AsyncQueue - A multi-producer, single-consumer async queue using mpsc channels.
//!
//! This queue allows multiple producers to push items and a single consumer
//! to pop items asynchronously. It uses Tokio's mpsc channel internally for
//! efficient async notification without busy-waiting. Callers must ensure
//! that only one `pop` is pending across all clones.

use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Default capacity for the internal mpsc channel.
const DEFAULT_CAPACITY: usize = 256;

/// A multi-producer, single-consumer async queue.
///
/// The queue is backed by a Tokio mpsc channel, providing efficient
/// async notification when items are available.
///
/// # Example
///
/// ```ignore
/// let queue = AsyncQueue::new();
///
/// // Producer side (can be cloned and shared)
/// queue.push(item).await;
///
/// // Consumer side
/// while let Some(item) = queue.pop().await {
///     // process item
/// }
/// ```
#[derive(Clone)]
pub struct AsyncQueue<T> {
    inner: Arc<AsyncQueueInner<T>>,
}

struct AsyncQueueInner<T> {
    /// Sender half of the mpsc channel (used for push).
    tx: mpsc::Sender<T>,
    /// Receiver half, shared across clones and locked only while polling or closing.
    rx: Mutex<mpsc::Receiver<T>>,
}

impl<T> Default for AsyncQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> AsyncQueue<T> {
    /// Creates a new AsyncQueue with default capacity.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// Creates a new AsyncQueue with the specified capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        Self {
            inner: Arc::new(AsyncQueueInner {
                tx,
                rx: Mutex::new(rx),
            }),
        }
    }

    /// Pushes an item to the back of the queue.
    ///
    /// Waits if the queue is at capacity. Returns `Ok(())` on success,
    /// or `Err(item)` if the queue is closed.
    pub async fn push(&self, item: T) -> Result<(), T> {
        self.inner.tx.send(item).await.map_err(|error| error.0)
    }

    /// Tries to push an item without waiting.
    ///
    /// Returns `Ok(())` if the item was pushed, or `Err(item)` if the queue
    /// is full or closed.
    pub fn try_push(&self, item: T) -> Result<(), T> {
        self.inner
            .tx
            .try_send(item)
            .map_err(|error| error.into_inner())
    }

    /// Pops an item from the front of the queue, waiting until one is available.
    /// Returns buffered items after closure, then `None` when the queue is empty.
    ///
    /// Callers must not call `pop` concurrently on clones of this queue.
    pub async fn pop(&self) -> Option<T> {
        // Poll with the receiver lock held briefly so close can acquire it even
        // while a consumer is waiting. The sender's closed future wakes that
        // consumer when the receiver is closed.
        tokio::select! {
            biased;
            _ = self.inner.tx.closed() => {},
            item = std::future::poll_fn(|cx| self.inner.rx.lock().unwrap().poll_recv(cx)) => return item,
        }
        std::future::poll_fn(|cx| self.inner.rx.lock().unwrap().poll_recv(cx)).await
    }

    /// Closes the queue, rejecting new items and waking blocked operations.
    /// Existing items can still be popped until the queue is empty.
    pub fn close(&self) {
        self.inner.rx.lock().unwrap().close();
    }

    /// Returns true if the queue is closed. Buffered items may still be popped.
    pub fn is_closed(&self) -> bool {
        self.inner.tx.is_closed()
    }

    /// Waits for closure, regardless of buffered items.
    pub async fn closed(&self) {
        self.inner.tx.closed().await;
    }

    /// Returns the approximate number of items currently in the queue.
    /// The queue may be modified concurrently.
    pub fn len(&self) -> usize {
        self.inner.tx.max_capacity() - self.inner.tx.capacity()
    }
    /// Returns true if the queue is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_consumer_does_not_strand_next_consumer() {
        let queue = AsyncQueue::new();
        let first_queue = queue.clone();
        let first = tokio::spawn(async move { first_queue.pop().await });
        tokio::task::yield_now().await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let second_queue = queue.clone();
        let second = tokio::spawn(async move { second_queue.pop().await });
        queue.push(42).await.unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), second)
                .await
                .unwrap()
                .unwrap(),
            Some(42)
        );
    }

    #[tokio::test]
    async fn close_wakes_all_blocked_producers() {
        let full = AsyncQueue::with_capacity(1);
        full.push(0).await.unwrap();
        let mut producers = Vec::new();
        for value in 1..=4 {
            let queue = full.clone();
            producers.push(tokio::spawn(async move { queue.push(value).await }));
        }
        tokio::task::yield_now().await;
        full.close();
        for producer in producers {
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(1), producer)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
        }
        assert_eq!(full.pop().await, Some(0));
        assert_eq!(full.pop().await, None);
    }

    #[tokio::test]
    async fn close_wakes_waiters_and_drains_buffer() {
        let queue = AsyncQueue::with_capacity(1);
        queue.push(1).await.unwrap();
        let producer_queue = queue.clone();
        let producer = tokio::spawn(async move { producer_queue.push(2).await });
        tokio::task::yield_now().await;
        queue.close();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), producer)
                .await
                .unwrap()
                .unwrap(),
            Err(2)
        );
        assert_eq!(queue.pop().await, Some(1));
        assert_eq!(queue.pop().await, None);
        assert!(queue.is_closed());
        assert_eq!(queue.try_push(3), Err(3));

        let empty = AsyncQueue::<i32>::new();
        let consumer_queue = empty.clone();
        let consumer = tokio::spawn(async move { consumer_queue.pop().await });
        tokio::task::yield_now().await;
        empty.close();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), consumer)
                .await
                .unwrap()
                .unwrap(),
            None
        );
        empty.closed().await;
    }

    #[tokio::test]
    async fn test_push_pop() {
        let queue = AsyncQueue::new();

        queue.push(1).await.unwrap();
        queue.push(2).await.unwrap();
        queue.push(3).await.unwrap();

        assert_eq!(queue.pop().await, Some(1));
        assert_eq!(queue.pop().await, Some(2));
        assert_eq!(queue.pop().await, Some(3));
    }

    #[tokio::test]
    async fn test_try_push() {
        let queue: AsyncQueue<i32> = AsyncQueue::with_capacity(2);

        assert!(queue.try_push(1).is_ok());
        assert!(queue.try_push(2).is_ok());
        // Queue is full
        assert!(queue.try_push(3).is_err());

        // Pop one and try again
        assert_eq!(queue.pop().await, Some(1));
        assert!(queue.try_push(3).is_ok());
    }

    #[tokio::test]
    async fn test_clone_and_push() {
        let queue = AsyncQueue::new();
        let queue2 = queue.clone();

        queue.push(1).await.unwrap();
        queue2.push(2).await.unwrap();

        assert_eq!(queue.pop().await, Some(1));
        assert_eq!(queue.pop().await, Some(2));
    }

    #[tokio::test]
    async fn test_async_wait() {
        let queue = AsyncQueue::new();
        let queue_clone = queue.clone();

        // Spawn a task that pushes after a delay
        let handle = tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            queue_clone.push(42).await.unwrap();
        });

        // This should wait until the item is available
        let item = queue.pop().await;
        assert_eq!(item, Some(42));

        handle.await.unwrap();
    }
}
