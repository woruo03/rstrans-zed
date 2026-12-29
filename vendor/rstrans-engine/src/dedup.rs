//! Single-flight in-flight deduplication table for concurrent translation requests.
//!
//! When multiple callers request the same key simultaneously, only one upstream task runs.
//! If *every* waiter cancels before completion, the upstream task's cancellation token is
//! triggered. Upstream tasks persist completed results to cache before publishing to waiters.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::error::EngineError;

/// Fixed-size BLAKE3 digest key used by [`SingleFlight`].
pub(crate) type FlightKey = [u8; 32];

struct Flight<V> {
    tx: watch::Sender<Option<Result<V, EngineError>>>,
    waiters: AtomicUsize,
    upstream_cancel: CancellationToken,
}

impl<V> fmt::Debug for Flight<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Flight")
            .field("waiters", &self.waiters.load(Ordering::Relaxed))
            .field("cancelled", &self.upstream_cancel.is_cancelled())
            .finish_non_exhaustive()
    }
}

struct TaskCleanupGuard<V> {
    key: FlightKey,
    map: Arc<DashMap<FlightKey, Arc<Flight<V>>>>,
    flight: Arc<Flight<V>>,
    completed: bool,
}

impl<V> Drop for TaskCleanupGuard<V> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        // Evict before publishing so newly arriving callers never join an aborted flight.
        self.map
            .remove_if(&self.key, |_, current| Arc::ptr_eq(current, &self.flight));
        let _ = self.flight.tx.send_if_modified(|slot| {
            if slot.is_none() {
                *slot = Some(Err(EngineError::InvalidResponse(
                    "single-flight task aborted".to_owned(),
                )));
                true
            } else {
                false
            }
        });
    }
}

struct WaiterGuard<'a, V> {
    key: FlightKey,
    map: &'a DashMap<FlightKey, Arc<Flight<V>>>,
    flight: Arc<Flight<V>>,
    completed: bool,
}

impl<V> Drop for WaiterGuard<'_, V> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if self.flight.waiters.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Atomically verify no new waiter joined before cancelling upstream and evicting.
            let removed = self.map.remove_if(&self.key, |_, current| {
                Arc::ptr_eq(current, &self.flight)
                    && self.flight.waiters.load(Ordering::Acquire) == 0
                    && self.flight.tx.borrow().is_none()
            });
            if removed.is_some() {
                self.flight.upstream_cancel.cancel();
            }
        }
    }
}

/// Deduplicates concurrent async operations keyed by a `Copy` 32-byte BLAKE3 digest.
#[derive(Debug)]
pub struct SingleFlight<V> {
    flights: Arc<DashMap<FlightKey, Arc<Flight<V>>>>,
}

impl<V> Clone for SingleFlight<V> {
    fn clone(&self) -> Self {
        Self {
            flights: Arc::clone(&self.flights),
        }
    }
}

impl<V> Default for SingleFlight<V> {
    fn default() -> Self {
        Self {
            flights: Arc::new(DashMap::new()),
        }
    }
}

impl<V: Clone + Send + Sync + 'static> SingleFlight<V> {
    /// Create an empty single-flight table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Execute `work` once for `key` across concurrent callers.
    ///
    /// Followers attach to the active flight. If all waiters cancel via `cancel`,
    /// the token passed to `work` is cancelled.
    pub async fn execute<F, Fut>(
        &self,
        key: [u8; 32],
        cancel: &CancellationToken,
        work: F,
    ) -> Result<V, EngineError>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, EngineError>> + Send + 'static,
    {
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }

        let (flight, is_leader) = match self.flights.entry(key) {
            Entry::Occupied(existing) => {
                let entry = Arc::clone(existing.get());
                entry.waiters.fetch_add(1, Ordering::AcqRel);
                (entry, false)
            }
            Entry::Vacant(slot) => {
                let (tx, _rx) = watch::channel(None);
                let entry = Arc::new(Flight {
                    tx,
                    waiters: AtomicUsize::new(1),
                    upstream_cancel: CancellationToken::new(),
                });
                slot.insert(Arc::clone(&entry));
                (entry, true)
            }
        };

        let mut rx = flight.tx.subscribe();
        let mut guard = WaiterGuard {
            key,
            map: &self.flights,
            flight: Arc::clone(&flight),
            completed: false,
        };
        if is_leader {
            let task_map = Arc::clone(&self.flights);
            let task_flight = Arc::clone(&flight);
            let upstream_cancel = flight.upstream_cancel.clone();
            tokio::spawn(async move {
                let mut cleanup = TaskCleanupGuard {
                    key,
                    map: task_map,
                    flight: task_flight,
                    completed: false,
                };
                let result = work(upstream_cancel).await;
                cleanup.completed = true;
                // Evict from the map BEFORE publishing so new arrivals never join a finished error flight.
                cleanup.map.remove_if(&cleanup.key, |_, current| {
                    Arc::ptr_eq(current, &cleanup.flight)
                });
                let _ = cleanup.flight.tx.send(Some(result));
            });
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(EngineError::Cancelled),
            res = rx.wait_for(Option::is_some) => {
                guard.completed = true;
                match res {
                    Ok(value_ref) => value_ref
                        .as_ref()
                        .cloned()
                        .unwrap_or(Err(EngineError::Cancelled)),
                    Err(_) => Err(EngineError::Cancelled),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    fn key(label: &str) -> FlightKey {
        *blake3::hash(label.as_bytes()).as_bytes()
    }

    #[tokio::test]
    async fn concurrent_callers_share_single_upstream_execution() {
        let sf: SingleFlight<String> = SingleFlight::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());
        let cancel = CancellationToken::new();

        let mut handles = Vec::new();
        for _ in 0..4 {
            let sf = sf.clone();
            let runs = Arc::clone(&runs);
            let gate = Arc::clone(&gate);
            let cancel = cancel.clone();
            handles.push(tokio::spawn(async move {
                sf.execute(key("same-key"), &cancel, move |_upstream| async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    gate.notified().await;
                    Ok("translated".to_owned())
                })
                .await
            }));
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.notify_waiters();

        for handle in handles {
            let res = handle
                .await
                .expect("join waiter")
                .expect("single-flight result");
            assert_eq!(res, "translated", "all waiters must receive shared output");
        }
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "upstream work must execute exactly once for concurrent identical keys"
        );
    }

    #[tokio::test]
    async fn pre_cancelled_caller_returns_immediately_without_running_work() {
        let sf: SingleFlight<String> = SingleFlight::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_bg = Arc::clone(&runs);
        let cancel = CancellationToken::new();
        cancel.cancel();

        let err = sf
            .execute(key("k"), &cancel, move |_| async move {
                runs_bg.fetch_add(1, Ordering::SeqCst);
                Ok("never".to_owned())
            })
            .await
            .expect_err("pre-cancelled call must fail");

        assert!(
            matches!(err, EngineError::Cancelled),
            "expected Cancelled, got {err:?}"
        );
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "pre-cancelled call must not spawn upstream work"
        );
    }

    #[tokio::test]
    async fn cancelling_sole_waiter_cancels_upstream_and_evicts_key() {
        let sf: SingleFlight<String> = SingleFlight::new();
        let upstream_cancelled = Arc::new(Notify::new());
        let upstream_cancelled_bg = Arc::clone(&upstream_cancelled);
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            cancel_trigger.cancel();
        });

        let err = sf
            .execute(key("evict-me"), &cancel, move |upstream| async move {
                upstream.cancelled().await;
                upstream_cancelled_bg.notify_one();
                Err(EngineError::Cancelled)
            })
            .await
            .expect_err("cancelled sole waiter must return error");
        assert!(
            matches!(err, EngineError::Cancelled),
            "expected Cancelled, got {err:?}"
        );

        tokio::time::timeout(Duration::from_secs(1), upstream_cancelled.notified())
            .await
            .expect("upstream token must be cancelled when last waiter leaves");

        let fresh = sf
            .execute(key("evict-me"), &CancellationToken::new(), |_| async {
                Ok("fresh-run".to_owned())
            })
            .await
            .expect("subsequent call after eviction must succeed");
        assert_eq!(
            fresh, "fresh-run",
            "key must be reusable after cancellation"
        );
    }

    #[tokio::test]
    async fn cancelling_one_of_two_waiters_keeps_upstream_alive() {
        let sf: SingleFlight<String> = SingleFlight::new();
        let started = Arc::new(Notify::new());
        let started_bg = Arc::clone(&started);
        let cancel_a = CancellationToken::new();
        let cancel_b = CancellationToken::new();

        let sf_a = sf.clone();
        let cancel_a_task = cancel_a.clone();
        let task_a = tokio::spawn(async move {
            sf_a.execute(key("shared"), &cancel_a_task, move |upstream| async move {
                started_bg.notify_one();
                tokio::select! {
                    () = upstream.cancelled() => Err(EngineError::Cancelled),
                    () = tokio::time::sleep(Duration::from_millis(40)) => Ok("completed".to_owned()),
                }
            })
            .await
        });

        started.notified().await;
        let sf_b = sf.clone();
        let task_b = tokio::spawn(async move {
            sf_b.execute(key("shared"), &cancel_b, |_| async {
                Ok("should-not-run".to_owned())
            })
            .await
        });

        tokio::time::sleep(Duration::from_millis(10)).await;
        cancel_a.cancel();

        let res_a = task_a.await.expect("join a");
        assert!(
            matches!(res_a, Err(EngineError::Cancelled)),
            "cancelled waiter a should receive Cancelled, got {res_a:?}"
        );
        let res_b = task_b.await.expect("join b").expect("waiter b succeeds");
        assert_eq!(
            res_b, "completed",
            "remaining waiter b must still receive upstream result"
        );
    }

    #[tokio::test]
    async fn dropping_leader_future_cancels_upstream_and_evicts_flight() {
        let sf: SingleFlight<String> = SingleFlight::new();
        let started = Arc::new(Notify::new());
        let started_bg = Arc::clone(&started);
        let upstream_cancelled = Arc::new(Notify::new());
        let upstream_cancelled_bg = Arc::clone(&upstream_cancelled);
        let cancel = CancellationToken::new();

        {
            let mut fut = std::pin::pin!(sf.execute(
                key("dropped-leader"),
                &cancel,
                move |upstream| async move {
                    started_bg.notify_one();
                    upstream.cancelled().await;
                    upstream_cancelled_bg.notify_one();
                    Err(EngineError::Cancelled)
                },
            ));

            tokio::select! {
                _ = &mut fut => panic!("leader future must not finish before drop"),
                () = started.notified() => {}
            }
        }

        tokio::time::timeout(Duration::from_secs(1), upstream_cancelled.notified())
            .await
            .expect("dropping leader future must cancel upstream via WaiterGuard");

        let recovered = sf
            .execute(
                key("dropped-leader"),
                &CancellationToken::new(),
                |_| async { Ok("recovered".to_owned()) },
            )
            .await
            .expect("key must be evicted and reusable after leader drop");
        assert_eq!(recovered, "recovered");
    }

    #[tokio::test]
    async fn concurrent_callers_share_error_outcome_and_subsequent_call_retries_fresh() {
        let sf: SingleFlight<String> = SingleFlight::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());
        let cancel = CancellationToken::new();

        let mut handles = Vec::new();
        for _ in 0..4 {
            let sf_c = sf.clone();
            let runs_c = Arc::clone(&runs);
            let gate_c = Arc::clone(&gate);
            let cancel_c = cancel.clone();
            handles.push(tokio::spawn(async move {
                sf_c.execute(key("err-key"), &cancel_c, move |_| async move {
                    runs_c.fetch_add(1, Ordering::SeqCst);
                    gate_c.notified().await;
                    Err(EngineError::RateLimited429 {
                        retry_after: Some(Duration::from_secs(7)),
                    })
                })
                .await
            }));
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.notify_waiters();

        for h in handles {
            let err = h
                .await
                .expect("join error waiter")
                .expect_err("shared error must propagate to every waiter");
            assert!(
                matches!(
                    err,
                    EngineError::RateLimited429 {
                        retry_after: Some(d)
                    } if d == Duration::from_secs(7)
                ),
                "unexpected error: {err:?}"
            );
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Next call after failed flight must run a brand new flight (not receive cached error).
        let fresh = sf
            .execute(key("err-key"), &cancel, |_| async {
                Ok("recovered-after-err".to_owned())
            })
            .await
            .expect("sequential call after failed flight should succeed");
        assert_eq!(fresh, "recovered-after-err");
    }

    #[tokio::test]
    async fn cancelling_all_multiple_waiters_cancels_upstream_and_evicts_immediately() {
        let sf: SingleFlight<String> = SingleFlight::new();
        let started = Arc::new(Notify::new());
        let started_bg = Arc::clone(&started);
        let upstream_cancelled = Arc::new(Notify::new());
        let upstream_cancelled_bg = Arc::clone(&upstream_cancelled);

        let c1 = CancellationToken::new();
        let c2 = CancellationToken::new();
        let c3 = CancellationToken::new();

        let sf1 = sf.clone();
        let c1_t = c1.clone();
        let t1 = tokio::spawn(async move {
            sf1.execute(key("all-cancel"), &c1_t, move |upstream| async move {
                started_bg.notify_one();
                upstream.cancelled().await;
                upstream_cancelled_bg.notify_one();
                Err(EngineError::Cancelled)
            })
            .await
        });

        started.notified().await;
        let sf2 = sf.clone();
        let c2_t = c2.clone();
        let t2 = tokio::spawn(async move {
            sf2.execute(key("all-cancel"), &c2_t, |_| async {
                Ok("unused-2".to_owned())
            })
            .await
        });
        let sf3 = sf.clone();
        let c3_t = c3.clone();
        let t3 = tokio::spawn(async move {
            sf3.execute(key("all-cancel"), &c3_t, |_| async {
                Ok("unused-3".to_owned())
            })
            .await
        });

        tokio::time::sleep(Duration::from_millis(15)).await;
        // Cancel leader and first follower -> upstream must NOT cancel yet while waiter 3 remains.
        c1.cancel();
        c2.cancel();
        assert!(matches!(
            t1.await.expect("join t1"),
            Err(EngineError::Cancelled)
        ));
        assert!(matches!(
            t2.await.expect("join t2"),
            Err(EngineError::Cancelled)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), upstream_cancelled.notified())
                .await
                .is_err(),
            "upstream must stay alive while 1 waiter remains"
        );

        // Now cancel final waiter -> upstream MUST cancel and flight evict.
        c3.cancel();
        assert!(matches!(
            t3.await.expect("join t3"),
            Err(EngineError::Cancelled)
        ));
        tokio::time::timeout(Duration::from_secs(1), upstream_cancelled.notified())
            .await
            .expect("upstream must cancel once all waiters have cancelled");

        let fresh = sf
            .execute(key("all-cancel"), &CancellationToken::new(), |_| async {
                Ok("fresh-after-all-cancel".to_owned())
            })
            .await
            .expect("evicted key must start fresh flight");
        assert_eq!(fresh, "fresh-after-all-cancel");
    }

    #[tokio::test]
    async fn sequential_calls_start_fresh_flights_and_distinct_keys_run_concurrently() {
        let sf: SingleFlight<usize> = SingleFlight::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();

        for expected in 1..=3 {
            let runs_c = Arc::clone(&runs);
            let out = sf
                .execute(key("seq"), &cancel, move |_| async move {
                    Ok(runs_c.fetch_add(1, Ordering::SeqCst) + 1)
                })
                .await
                .expect("sequential flight");
            assert_eq!(out, expected);
        }

        // Distinct keys must execute concurrently (verified with a 2-party barrier).
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let sf_a = sf.clone();
        let sf_b = sf.clone();
        let bar_a = Arc::clone(&barrier);
        let bar_b = Arc::clone(&barrier);
        let c_a = cancel.clone();
        let c_b = cancel.clone();

        let (ra, rb) = tokio::time::timeout(Duration::from_secs(1), async move {
            tokio::join!(
                sf_a.execute(key("key-a"), &c_a, move |_| async move {
                    bar_a.wait().await;
                    Ok(10)
                }),
                sf_b.execute(key("key-b"), &c_b, move |_| async move {
                    bar_b.wait().await;
                    Ok(20)
                }),
            )
        })
        .await
        .expect("distinct keys must not block one another");

        assert_eq!(ra.expect("key-a"), 10);
        assert_eq!(rb.expect("key-b"), 20);
        assert!(format!("{sf:?}").contains("SingleFlight"));
    }

    #[tokio::test]
    async fn dropping_follower_keeps_leader_alive_and_flight_debug_works() {
        let sf: SingleFlight<String> = SingleFlight::new();
        let started = Arc::new(Notify::new());
        let started_bg = Arc::clone(&started);
        let release = Arc::new(Notify::new());
        let release_bg = Arc::clone(&release);

        let sf_leader = sf.clone();
        let leader = tokio::spawn(async move {
            sf_leader
                .execute(
                    key("drop-follower"),
                    &CancellationToken::new(),
                    move |u| async move {
                        started_bg.notify_one();
                        release_bg.notified().await;
                        if u.is_cancelled() {
                            Err(EngineError::Cancelled)
                        } else {
                            Ok("leader-ok".to_owned())
                        }
                    },
                )
                .await
        });

        started.notified().await;
        {
            let cancel = CancellationToken::new();
            let mut follower =
                std::pin::pin!(sf.execute(key("drop-follower"), &cancel, |_| async {
                    Ok("never".to_owned())
                },));
            // Poll once so follower attaches to flight, then drop it.
            let _ = tokio::time::timeout(Duration::from_millis(10), &mut follower).await;
            let dbg = format!("{sf:?}");
            assert!(dbg.contains("Flight"));
        }

        release.notify_one();
        let out = leader.await.expect("join leader").expect("leader succeeds");
        assert_eq!(out, "leader-ok");
    }
}
