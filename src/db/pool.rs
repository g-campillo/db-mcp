//! A small async connection pool: at most `max` connections out at once, and
//! released connections kept for reuse until they have sat idle for
//! `idle_timeout`. An idle connection past its timeout is closed the next
//! time the pool is asked for one, rather than by a timer.

use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use tokio::sync::{Semaphore, SemaphorePermit};

/// The error for a pool used after [`Pool::close`].
const CLOSED: &str = "connection pool is closed";

/// Connections of type `C`, opened on demand by the caller's `connect`.
pub struct Pool<C> {
    /// Released connections and when each was released, oldest first.
    idle: Mutex<Vec<(C, Instant)>>,
    /// One permit per connection that may be out at once.
    permits: Semaphore,
    idle_timeout: Duration,
    /// Whether an idle connection is still worth handing out.
    reusable: fn(&C) -> bool,
    closed: AtomicBool,
}

/// A connection taken from a [`Pool`]. [`Pooled::release`] hands it back
/// for reuse; dropping it any other way closes it, so an error path never
/// returns a connection in an unknown state to the pool.
pub struct Pooled<'a, C> {
    pool: &'a Pool<C>,
    conn: Option<C>,
    _permit: SemaphorePermit<'a>,
}

impl<C: Send> Pool<C> {
    pub fn new(max: usize, idle_timeout: Duration) -> Self {
        Pool {
            idle: Mutex::new(Vec::new()),
            permits: Semaphore::new(max),
            idle_timeout,
            reusable: |_| true,
            closed: AtomicBool::new(false),
        }
    }

    /// Hands out an idle connection only when `reusable` says it still works;
    /// one that does not is closed instead.
    pub fn reuse_if(self, reusable: fn(&C) -> bool) -> Self {
        Pool { reusable, ..self }
    }

    /// Takes an idle connection (dropping ones idle longer than idle_timeout)
    /// or opens one with `connect`. Waits while `max` connections are out, for
    /// as long as that takes: a caller that needs a deadline sets its own, and
    /// dropping the future gives up its place or its slot. Fails once the pool
    /// is closed, also when that happens while `connect` runs.
    pub async fn get<F, Fut>(&self, connect: F) -> Result<Pooled<'_, C>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<C>>,
    {
        // close() closes the semaphore, which fails this wait.
        let Ok(permit) = self.permits.acquire().await else {
            bail!(CLOSED);
        };
        let conn = match self.take_idle() {
            Some(conn) => conn,
            None => {
                self.check_open()?;
                let conn = connect().await?;
                self.check_open()?;
                conn
            }
        };
        Ok(Pooled {
            pool: self,
            conn: Some(conn),
            _permit: permit,
        })
    }

    /// Marks the pool closed and drops its idle connections. Connections still
    /// out are dropped when they come back.
    pub fn close(&self) {
        let idle = {
            let mut idle = self.lock_idle();
            self.closed.store(true, Ordering::SeqCst);
            std::mem::take(&mut *idle)
        };
        self.permits.close();
        drop(idle);
    }

    fn check_open(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            bail!(CLOSED);
        }
        Ok(())
    }

    /// The most recently released idle connection that is still fresh and
    /// usable. Stale and unusable ones are dropped outside the lock.
    fn take_idle(&self) -> Option<C> {
        let mut discarded = Vec::new();
        let conn = {
            let mut idle = self.lock_idle();
            // Oldest first, so the expired ones are a prefix.
            let fresh = idle
                .iter()
                .position(|(_, since)| since.elapsed() <= self.idle_timeout)
                .unwrap_or(idle.len());
            discarded.extend(idle.drain(..fresh).map(|(conn, _)| conn));
            loop {
                match idle.pop() {
                    Some((conn, _)) if (self.reusable)(&conn) => break Some(conn),
                    Some((conn, _)) => discarded.push(conn),
                    None => break None,
                }
            }
        };
        drop(discarded);
        conn
    }
}

impl<C> Pool<C> {
    fn lock_idle(&self) -> MutexGuard<'_, Vec<(C, Instant)>> {
        // The list stays consistent whatever panicked while it was held.
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<C> Pooled<'_, C> {
    /// Back to the idle list (dropped instead if the pool is closed).
    pub fn release(mut self) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        let mut idle = self.pool.lock_idle();
        // Checked under the lock close() takes, so a connection released
        // while the pool closes is never left behind in the idle list.
        if !self.pool.closed.load(Ordering::SeqCst) {
            idle.push((conn, Instant::now()));
            return;
        }
        drop(idle);
        drop(conn);
    }
}

impl<C> Deref for Pooled<'_, C> {
    type Target = C;

    fn deref(&self) -> &C {
        self.conn
            .as_ref()
            .expect("a Pooled holds its connection until it is released")
    }
}

impl<C> DerefMut for Pooled<'_, C> {
    fn deref_mut(&mut self) -> &mut C {
        self.conn
            .as_mut()
            .expect("a Pooled holds its connection until it is released")
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::atomic::{AtomicU32, AtomicUsize};

    use futures_util::poll;

    use super::*;

    /// A connection that counts its drops, to see what the pool closes.
    struct Tracked<'a> {
        drops: &'a AtomicUsize,
    }

    impl Drop for Tracked<'_> {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn reuses_a_released_connection() {
        let opened = AtomicU32::new(0);
        let connect = || async { Ok(opened.fetch_add(1, Ordering::SeqCst) + 1) };
        let pool = Pool::new(5, MINUTE);
        let first = pool.get(connect).await.unwrap();
        assert_eq!(*first, 1);
        first.release();
        let again = pool.get(connect).await.unwrap();
        assert_eq!(*again, 1);
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_dropped_connection_is_not_reused() {
        let opened = AtomicU32::new(0);
        let connect = || async { Ok(opened.fetch_add(1, Ordering::SeqCst) + 1) };
        let pool = Pool::new(5, MINUTE);
        drop(pool.get(connect).await.unwrap());
        assert_eq!(*pool.get(connect).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn the_most_recently_released_connection_is_reused_first() {
        let opened = AtomicU32::new(0);
        let connect = || async { Ok(opened.fetch_add(1, Ordering::SeqCst) + 1) };
        let pool = Pool::new(5, MINUTE);
        let one = pool.get(connect).await.unwrap();
        let two = pool.get(connect).await.unwrap();
        two.release();
        one.release();
        assert_eq!(*pool.get(connect).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn idle_connections_older_than_the_timeout_are_discarded() {
        let opened = AtomicU32::new(0);
        let connect = || async { Ok(opened.fetch_add(1, Ordering::SeqCst) + 1) };
        let pool = Pool::new(5, Duration::from_millis(10));
        pool.get(connect).await.unwrap().release();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*pool.get(connect).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn an_idle_connection_that_fails_the_reuse_check_is_discarded() {
        let opened = AtomicU32::new(0);
        let connect = || async { Ok(opened.fetch_add(1, Ordering::SeqCst) + 1) };
        let pool = Pool::new(5, MINUTE).reuse_if(|c: &u32| *c != 1);
        let one = pool.get(connect).await.unwrap();
        let two = pool.get(connect).await.unwrap();
        one.release();
        two.release();
        // 2 is reused; 1 is then found unusable and replaced by a new one.
        let first = pool.get(connect).await.unwrap();
        let second = pool.get(connect).await.unwrap();
        assert_eq!((*first, *second), (2, 3));
    }

    #[tokio::test]
    async fn at_most_max_connections_are_out_at_once() {
        let opened = AtomicU32::new(0);
        let connect = || async { Ok(opened.fetch_add(1, Ordering::SeqCst) + 1) };
        let pool = Pool::new(5, MINUTE);
        let mut held = Vec::new();
        for _ in 0..5 {
            held.push(pool.get(connect).await.unwrap());
        }
        let mut sixth = pin!(pool.get(connect));
        assert!(poll!(&mut sixth).is_pending(), "a sixth get must wait");
        assert!(poll!(&mut sixth).is_pending(), "and keep waiting");
        held.pop().unwrap().release();
        let sixth = sixth.await.unwrap();
        assert_eq!(*sixth, 5, "it takes the connection just released");
        assert_eq!(opened.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn a_failed_connect_gives_its_slot_back() {
        let pool: Pool<u32> = Pool::new(1, MINUTE);
        let err = pool
            .get(|| async { Err(anyhow::anyhow!("refused")) })
            .await
            .err()
            .unwrap();
        assert_eq!(err.to_string(), "refused");
        assert_eq!(*pool.get(|| async { Ok(7) }).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn close_drops_idle_connections_and_any_released_after() {
        let drops = AtomicUsize::new(0);
        let connect = || async { Ok(Tracked { drops: &drops }) };
        let pool = Pool::new(5, MINUTE);
        let idle = pool.get(connect).await.unwrap();
        let out = pool.get(connect).await.unwrap();
        idle.release();
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        pool.close();
        assert_eq!(drops.load(Ordering::SeqCst), 1, "the idle one is closed");
        out.release();
        assert_eq!(
            drops.load(Ordering::SeqCst),
            2,
            "a release after close drops it"
        );
    }

    #[tokio::test]
    async fn get_fails_once_the_pool_is_closed() {
        let pool = Pool::new(5, MINUTE);
        pool.close();
        let err = pool.get(|| async { Ok(1) }).await.err().unwrap();
        assert_eq!(err.to_string(), "connection pool is closed");
    }

    #[tokio::test]
    async fn closing_fails_a_waiting_get() {
        let pool = Pool::new(1, MINUTE);
        let _held = pool.get(|| async { Ok(1) }).await.unwrap();
        let mut waiting = pin!(pool.get(|| async { Ok(2) }));
        assert!(poll!(&mut waiting).is_pending());
        pool.close();
        assert_eq!(waiting.await.err().unwrap().to_string(), CLOSED);
    }

    #[tokio::test]
    async fn a_connection_opened_while_the_pool_closes_is_dropped() {
        let drops = AtomicUsize::new(0);
        let pool = Pool::new(1, MINUTE);
        let opened = pool.get(|| async {
            pool.close();
            Ok(Tracked { drops: &drops })
        });
        assert_eq!(opened.await.err().unwrap().to_string(), CLOSED);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_abandoned_get_gives_its_slot_back() {
        let pool: Pool<u32> = Pool::new(1, MINUTE);
        {
            let mut connecting = pin!(pool.get(std::future::pending));
            assert!(poll!(&mut connecting).is_pending());
            let mut waiting = pin!(pool.get(|| async { Ok(1) }));
            assert!(poll!(&mut waiting).is_pending());
        }
        assert_eq!(*pool.get(|| async { Ok(2) }).await.unwrap(), 2);
    }
}
