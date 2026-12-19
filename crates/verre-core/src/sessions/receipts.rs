use verre_proto::ThreadStatus;

use crate::{now, Core};

pub(crate) const MAX_PERSISTED_RECEIPTS: usize = 256;
pub(crate) const RESTART_INTERRUPTED_MESSAGE: &str =
    "Previous run was interrupted because Verre restarted.";

pub(crate) fn restart_failure_id(thread_id: &str) -> String {
    format!("restart:{thread_id}")
}

fn lease_status_str(status: ThreadStatus) -> Option<&'static str> {
    match status {
        ThreadStatus::Running => Some("running"),
        ThreadStatus::AwaitingInput => Some("awaiting_input"),
        _ => None,
    }
}

impl Core {
    /// Persists active turn leases and clears idle/finished ones so a crash or restart can
    /// reconcile interrupted sessions explicitly instead of losing state or resending prompts.
    pub(crate) fn sync_live_lease(&self, thread_id: &str, status: ThreadStatus, generation: u64) {
        if let Some(label) = lease_status_str(status) {
            self.interrupted_threads.lock().unwrap().remove(thread_id);
            if let Err(error) = self
                .store
                .upsert_live_lease(thread_id, label, generation, now())
            {
                self.home.log(&format!(
                    "Could not persist live lease for {thread_id}: {error}"
                ));
            }
        } else {
            self.clear_live_lease(thread_id);
        }
    }

    pub(crate) fn clear_live_lease(&self, thread_id: &str) {
        self.interrupted_threads.lock().unwrap().remove(thread_id);
        if let Err(error) = self.store.clear_live_lease(thread_id) {
            self.home.log(&format!(
                "Could not clear live lease for {thread_id}: {error}"
            ));
        }
    }

    pub(crate) fn is_interrupted_by_restart(&self, thread_id: &str) -> bool {
        self.interrupted_threads.lock().unwrap().contains(thread_id)
    }

    pub(crate) fn acknowledge_restart_interruption(
        &self,
        thread_id: &str,
        failure_id: &str,
    ) -> bool {
        if failure_id != restart_failure_id(thread_id) {
            return false;
        }
        let removed = self.interrupted_threads.lock().unwrap().remove(thread_id);
        if removed {
            if let Err(error) = self.store.clear_live_lease(thread_id) {
                self.home.log(&format!(
                    "Could not clear restart interruption for {thread_id}: {error}"
                ));
            }
        }
        removed
    }

    pub(crate) fn record_send_receipt(&self, thread_id: &str, key: &(String, String)) {
        if let Err(error) =
            self.store
                .record_send_receipt(thread_id, &key.0, &key.1, now(), MAX_PERSISTED_RECEIPTS)
        {
            self.home.log(&format!(
                "Could not persist send receipt for {thread_id}: {error}"
            ));
        }
    }

    pub(crate) fn has_send_receipt(&self, thread_id: &str, key: &(String, String)) -> bool {
        self.store
            .has_send_receipt(thread_id, &key.0, &key.1)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use verre_proto::{rpc::ThreadAcknowledgeFailureParams, ThreadStatus};

    use super::*;
    use crate::{
        home::Home, links::Projection, registry::Registry, sessions::new_summary, storage::Index,
    };

    #[test]
    fn hard_restart_reconciles_running_and_awaiting_leases_and_clears_on_acknowledge() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".verre");

        // Core #1: active turns are running/awaiting when process dies without graceful shutdown.
        {
            let home = Home::open(root.clone(), dir.path().into()).unwrap();
            let core = Core::new(home, Registry::default());
            let running = new_summary("claude", "run-1", "Running task".into(), None);
            let awaiting = new_summary("codex", "wait-1", "Awaiting approval".into(), None);
            let idle = new_summary("claude", "idle-1", "Finished task".into(), None);
            for summary in [&running, &awaiting, &idle] {
                core.store
                    .index(summary, None, &Projection::default(), &summary.title)
                    .unwrap();
            }

            core.sync_live_lease(&running.id, ThreadStatus::Running, 1);
            core.sync_live_lease(&awaiting.id, ThreadStatus::AwaitingInput, 2);
            core.sync_live_lease(&idle.id, ThreadStatus::Running, 1);
            core.clear_live_lease(&idle.id);
            // Drop Core #1 without calling shutdown(), simulating SIGKILL / crash.
        }

        // Core #2: restarts against the same data directory.
        let home = Home::open(root.clone(), dir.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        assert!(core.is_interrupted_by_restart("claude:run-1"));
        assert!(core.is_interrupted_by_restart("codex:wait-1"));
        assert!(!core.is_interrupted_by_restart("claude:idle-1"));

        // Overlay surfaces the interruption explicitly as Error + unseen_failure_id.
        let overlaid =
            core.overlay_with_live(new_summary("claude", "run-1", "Running task".into(), None));
        assert_eq!(overlaid.status, ThreadStatus::Error);
        assert_eq!(
            overlaid.unseen_failure_id.as_deref(),
            Some("restart:claude:run-1")
        );

        // Acknowledging clears both memory and SQLite lease cleanly.
        assert!(core.acknowledge_restart_interruption("claude:run-1", "restart:claude:run-1"));
        assert!(!core.is_interrupted_by_restart("claude:run-1"));
        assert!(!core
            .store
            .interrupted_leases()
            .unwrap()
            .contains("claude:run-1"));

        // Acknowledging via Core::acknowledge_failure works even when thread is indexed-only.
        let acked = core
            .acknowledge_failure(ThreadAcknowledgeFailureParams {
                thread_id: "codex:wait-1".into(),
                failure_id: "restart:codex:wait-1".into(),
            })
            .unwrap();
        assert_eq!(acked.status, ThreadStatus::Idle);
        assert_eq!(acked.unseen_failure_id, None);
    }

    #[test]
    fn send_receipts_survive_core_restart_stay_bounded_and_clean_up_on_remove() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".verre");

        {
            let home = Home::open(root.clone(), dir.path().into()).unwrap();
            let core = Core::new(home, Registry::default());
            let summary = new_summary("claude", "t1", "Task".into(), None);
            core.store
                .index(&summary, None, &Projection::default(), &summary.title)
                .unwrap();
            core.sync_live_lease("claude:t1", ThreadStatus::Running, 1);
            core.record_send_receipt("claude:t1", &("local".into(), "msg-42".into()));
            assert!(core.has_send_receipt("claude:t1", &("local".into(), "msg-42".into())));
        }

        // Restart Core #2 and verify receipt survives for recover_only / dedupe.
        let home = Home::open(root.clone(), dir.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        assert!(core.has_send_receipt("claude:t1", &("local".into(), "msg-42".into())));
        assert!(!core.has_send_receipt("claude:t1", &("local".into(), "msg-99".into())));

        // Removing the thread deletes its persisted lease and send receipts as well.
        core.store.remove(vec!["claude:t1".into()]).unwrap();
        assert!(!core.has_send_receipt("claude:t1", &("local".into(), "msg-42".into())));
        assert!(!core
            .store
            .interrupted_leases()
            .unwrap()
            .contains("claude:t1"));

        // Verify bounded retention cap.
        let index = Index::temporary();
        for i in 0..300 {
            index
                .record_send_receipt("claude:t1", "local", &format!("m-{i}"), 1_000 + i, 256)
                .unwrap();
        }
        assert!(!index.has_send_receipt("claude:t1", "local", "m-0").unwrap());
        assert!(!index
            .has_send_receipt("claude:t1", "local", "m-43")
            .unwrap());
        assert!(index
            .has_send_receipt("claude:t1", "local", "m-44")
            .unwrap());
        assert!(index
            .has_send_receipt("claude:t1", "local", "m-299")
            .unwrap());
    }
}
