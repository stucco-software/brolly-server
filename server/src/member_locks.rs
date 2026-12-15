//! One write at a time per member, pod included (stage 4b, H6).
//!
//! The pod write follows the repo commit and runs outside the head's
//! compare-and-set, so two writes from one member could reach the pod out of
//! order: a create committed at rev 1 and a delete at rev 2 whose `remove`
//! runs before the `put` leave a deleted post public, with nothing to repair
//! it. `xrpc::commit_write` and `xrpc::commit_built` — the only callers of
//! `perform_write` — hold this member's lock from before the commit until
//! the pod write is done. RocksDB lets one process open a pod, so
//! in-process is enough. Members never wait on each other.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

/// One async lock per member, created the first time they write. Never
/// evicted: an entry is one `Arc` per member who has written, bounded by the
/// member count.
#[derive(Default)]
pub struct MemberLocks(Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>);

impl MemberLocks {
    /// Wait for `member`'s lock and hold it until the guard drops.
    ///
    /// The map's `std` mutex is held only to find or create the entry, and
    /// released before the `.await`, so no thread blocks on another member.
    pub async fn lock(&self, member: Uuid) -> OwnedMutexGuard<()> {
        let lock = {
            // A poisoned map is still a correct map: inserting an `Arc` cannot
            // be left half done.
            let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(locks.entry(member).or_default())
        };
        lock.lock_owned().await
    }

    /// `member`'s lock if nobody holds it now, else `None`: for work that
    /// can wait for a later turn rather than queue behind a write (the
    /// recovery pass's relocations, stage 4c, H10).
    pub fn try_lock(&self, member: Uuid) -> Option<OwnedMutexGuard<()>> {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(locks.entry(member).or_default())
        };
        lock.try_lock_owned().ok()
    }
}

/// Run `work` to the end in its own task, holding `serial` until it is done,
/// whether or not anyone awaits the handle (stage 4b, H6).
///
/// For a write from its commit to its pod copy — the commit, its
/// announcement and the pod copy — none of which may be lost when the
/// handler's future is dropped (a client disconnect), nor overtaken by the
/// member's next write.
///
/// Detached, not immortal: a runtime shutting down cancels the task
/// silently, wherever it is. The member's dirty row (stage 4c, H4) outlives
/// it: the recovery pass announces a commit whose event was not recorded and
/// catches up a pod copy that did not land.
pub fn finish_holding<T: Send + 'static>(
    serial: OwnedMutexGuard<()>,
    work: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    tokio::spawn(async move {
        let finished = work.await;
        drop(serial);
        finished
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use uuid::Uuid;

    const BRIEFLY: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn the_follow_through_finishes_holding_the_lock_when_nobody_waits_for_it() {
        // A client that disconnects drops the handler that awaits the
        // follow-through; the follow-through itself must run to the end, and
        // the member's next write must wait for it.
        let locks = MemberLocks::default();
        let alice = Uuid::new_v4();
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();

        let handler = {
            let serial = locks.lock(alice).await;
            // What the handler awaits: dropping it is the disconnect.
            finish_holding(serial, async move {
                let _ = wait.await;
                let _ = done.send(());
            })
        };
        // The handler is dropped mid-flight, before the work has finished.
        assert!(tokio::time::timeout(BRIEFLY, handler).await.is_err());

        assert!(
            tokio::time::timeout(BRIEFLY, locks.lock(alice))
                .await
                .is_err(),
            "the lock is held until the follow-through is done"
        );
        go.send(()).unwrap();
        assert!(
            tokio::time::timeout(BRIEFLY, finished).await.is_ok(),
            "the follow-through ran to the end with nobody waiting"
        );
        assert!(
            tokio::time::timeout(BRIEFLY, locks.lock(alice))
                .await
                .is_ok(),
            "then the member writes again"
        );
    }

    #[tokio::test]
    async fn try_lock_takes_a_free_lock_and_never_waits_for_a_held_one() {
        let locks = MemberLocks::default();
        let (alice, bob) = (Uuid::new_v4(), Uuid::new_v4());
        let held = locks.lock(alice).await;
        assert!(locks.try_lock(alice).is_none(), "held: not taken");
        let bobs = locks.try_lock(bob).expect("free: taken");
        assert!(
            tokio::time::timeout(BRIEFLY, locks.lock(bob))
                .await
                .is_err(),
            "and held like any other"
        );
        drop((held, bobs));
        assert!(locks.try_lock(alice).is_some(), "released: taken");
    }

    #[tokio::test]
    async fn one_members_writes_wait_on_each_other_and_nobody_elses_do() {
        let locks = MemberLocks::default();
        let (alice, bob) = (Uuid::new_v4(), Uuid::new_v4());

        let held = locks.lock(alice).await;
        assert!(
            tokio::time::timeout(BRIEFLY, locks.lock(alice))
                .await
                .is_err(),
            "a second write from alice must wait for the first"
        );
        assert!(
            tokio::time::timeout(BRIEFLY, locks.lock(bob)).await.is_ok(),
            "bob must not wait on alice"
        );
        drop(held);
        assert!(
            tokio::time::timeout(BRIEFLY, locks.lock(alice))
                .await
                .is_ok(),
            "released, alice writes again"
        );
    }
}
