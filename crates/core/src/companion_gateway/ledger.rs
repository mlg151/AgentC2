//! The deployed v1 request-deduplication ledger (`gateway.cjs` `once`).
//!
//! Every mutating request is recorded under `{deviceId}/{requestId}` with a
//! signature over `[method, args]`. A repeated id with the same signature
//! replays the recorded outcome instead of running the mutation again, a
//! concurrent duplicate shares the running flight, and a different signature
//! under the same id is refused as a collision.
//!
//! The pending row is persisted before the mutation runs, so a crash or a
//! cancelled request leaves the retry the deployed "outcome is unknown"
//! refusal instead of a free re-run. A failed mutation is recorded the way
//! the deployed gateway stores it — unfinished, with its error — and the
//! error replays rather than the outcome. The ledger is bounded: expired
//! entries are pruned and 1,000 unexpired entries refuse new ones, as
//! deployed.
//!
//! The deployed ledger persists inside `remote-access.json`; the preview keeps
//! it in memory for the listener's lifetime, and the production gateway hands
//! it a persistence callback that writes the same entries into the deployed
//! file.

use std::{collections::HashMap, io, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use super::{Request, now_ms};

const WINDOW_MS: u64 = 86_400_000;
const MAX_ENTRIES: usize = 1_000;

/// One ledger row, in the shape the deployed `requests` array stores it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PersistedEntry {
    pub key: String,
    pub signature: String,
    pub at: u64,
    pub done: bool,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

impl PersistedEntry {
    fn from_entry(key: &str, entry: &Entry) -> Self {
        Self {
            key: key.to_owned(),
            signature: entry.signature.clone(),
            at: entry.at,
            done: entry.done,
            result: entry.result.clone(),
            error: entry.error.clone(),
        }
    }
}

#[derive(Clone)]
struct Entry {
    signature: String,
    at: u64,
    done: bool,
    result: Option<Value>,
    error: Option<String>,
}

/// The per-key execution locks: one flight per ledger key at a time, so a
/// concurrent duplicate waits for the running flight instead of running
/// the mutation a second time.
type FlightLocks = std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

/// The deployed `requests` writer: hands over the full snapshot and reports
/// write failures, so the caller can refuse the transition instead of
/// dropping the error.
type PersistRows = Arc<dyn Fn(Vec<PersistedEntry>) -> io::Result<()> + Send + Sync>;

/// Deployed `once` semantics. `run` executes at most once per key; every
/// later caller with the same id and signature receives the recorded outcome.
pub struct RequestLedger {
    entries: Mutex<HashMap<String, Entry>>,
    // One execution per key at a time: a concurrent duplicate waits for the
    // running flight, then replays its outcome from `entries`.
    flights: FlightLocks,
    // Durable transitions are serialized: each write snapshots under the
    // entries lock and replaces the whole file, so a later write can never
    // land behind an earlier snapshot and lose a committed transition.
    persist_write: Mutex<()>,
    persist: Option<PersistRows>,
}

impl RequestLedger {
    /// The preview ledger: in memory for the listener's lifetime.
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            flights: std::sync::Mutex::new(HashMap::new()),
            persist_write: Mutex::new(()),
            persist: None,
        }
    }

    /// The production ledger: every entry transition is handed to `persist`,
    /// which writes the deployed `requests` array so deduplication survives a
    /// restart and a crashed flight reports an unknown outcome.
    pub fn persistent(
        persist: impl Fn(Vec<PersistedEntry>) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            persist: Some(Arc::new(persist)),
            ..Self::new()
        }
    }

    /// Restore rows read from the deployed file. A row left unfinished by a
    /// crashed process stays unfinished, so its next retry gets the deployed
    /// "outcome is unknown" refusal instead of a blind re-run; a failure row
    /// the deployed gateway froze replays its recorded error.
    pub async fn restore(&self, rows: Vec<PersistedEntry>) {
        let mut entries = self.entries.lock().await;
        for row in rows {
            entries.insert(
                row.key.clone(),
                Entry {
                    signature: row.signature,
                    at: row.at,
                    done: row.done,
                    result: row.result,
                    error: row.error,
                },
            );
        }
    }

    async fn snapshot(&self) -> Vec<PersistedEntry> {
        let entries = self.entries.lock().await;
        let mut rows: Vec<_> = entries
            .iter()
            .map(|(key, entry)| PersistedEntry::from_entry(key, entry))
            .collect();
        rows.sort_by(|left, right| left.key.cmp(&right.key));
        rows
    }

    /// The deployed `once`: record, deduplicate, and at most run once. The
    /// pending row is persisted before the mutation runs, so a crash or a
    /// cancelled request leaves the retry the deployed unknown-outcome
    /// refusal instead of a free re-run. `run`'s `Ok` value is the reply
    /// recorded for replay; `Err` is recorded the way the deployed gateway
    /// stores failures — unfinished, with the error — and replayed identically.
    pub async fn once<F, Fut>(
        &self,
        device_id: &str,
        request: &Request,
        run: F,
    ) -> Result<Option<Value>, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, String>>,
    {
        let now = now_ms();
        let key = format!("{device_id}/{}", request.id);
        let signature = signature(&request.method, &request.args);
        // The deployed order: a reuse check runs before anything is recorded.
        // A live flight shares, a recorded error replays before the done
        // flag — the deployed gateway stores failures unfinished — and a
        // pending row without a flight is a crashed flight.
        {
            let entries = self.entries.lock().await;
            if let Some(entry) = entries
                .get(&key)
                .filter(|entry| entry.at > now.saturating_sub(WINDOW_MS))
            {
                if entry.signature != signature {
                    return Err("Request ID was already used".to_owned());
                }
                if !self.flights.lock().unwrap().contains_key(&key) {
                    if let Some(error) = &entry.error {
                        return Err(error.clone());
                    }
                    if !entry.done {
                        return Err(
                            "Previous request outcome is unknown. Refresh sessions before trying again."
                                .to_owned(),
                        );
                    }
                }
            }
        }
        // One execution per key: a concurrent duplicate waits here, then its
        // re-check replays the outcome the running flight recorded.
        let flight = {
            let mut flights = self.flights.lock().unwrap();
            Arc::clone(flights.entry(key.clone()).or_default())
        };
        let _guard = flight.lock().await;
        // The flight entry leaves with this scope on every exit — done,
        // error, or a cancelled request — so a dead flight never blocks a
        // later retry.
        let _cleanup = FlightCleanup {
            flights: &self.flights,
            key: key.clone(),
        };
        if let Some(outcome) = self.check(&key, &signature, now).await? {
            return outcome;
        }
        {
            let mut entries = self.entries.lock().await;
            entries.retain(|_, entry| entry.at > now.saturating_sub(WINDOW_MS));
            if entries.len() >= MAX_ENTRIES {
                return Err("Daily action limit reached".to_owned());
            }
            entries.insert(
                key.clone(),
                Entry {
                    signature: signature.clone(),
                    at: now,
                    done: false,
                    result: None,
                    error: None,
                },
            );
        }
        // The deployed order: the pending row reaches the file before the
        // mutation runs. A failed write propagates like the deployed
        // persist() throw — the row stays in place and the mutation never
        // runs, so a retry is refused instead of free to repeat.
        self.record().await.map_err(|error| error.to_string())?;
        let outcome = run().await;
        let recorded = match &outcome {
            Ok(result) => Entry {
                signature: signature.clone(),
                at: now,
                done: true,
                result: result.clone(),
                error: None,
            },
            // The deployed gateway stores a failure unfinished with its
            // error, and a retry replays the error rather than a result.
            Err(error) => Entry {
                signature: signature.clone(),
                at: now,
                done: false,
                result: None,
                error: Some(error.clone()),
            },
        };
        self.entries.lock().await.insert(key.clone(), recorded);
        self.record().await.map_err(|error| error.to_string())?;
        outcome
    }

    /// Hand the full snapshot to the persistence callback, serialized so a
    /// later transition can never land behind an earlier snapshot.
    async fn record(&self) -> io::Result<()> {
        let Some(persist) = &self.persist else {
            return Ok(());
        };
        let _write = self.persist_write.lock().await;
        let rows = self.snapshot().await;
        persist(rows)
    }

    /// The deployed reuse checks, in order: signature collision, then the
    /// recorded error, then the done flag. `None` means no reusable row
    /// exists yet.
    async fn check(
        &self,
        key: &str,
        signature: &str,
        now: u64,
    ) -> Result<Option<Result<Option<Value>, String>>, String> {
        let entries = self.entries.lock().await;
        let Some(entry) = entries
            .get(key)
            .filter(|entry| entry.at > now.saturating_sub(WINDOW_MS))
        else {
            return Ok(None);
        };
        if entry.signature != signature {
            return Err("Request ID was already used".to_owned());
        }
        // The deployed order: a recorded error replays before the done flag,
        // because the deployed gateway stores a failure unfinished.
        if let Some(error) = &entry.error {
            return Ok(Some(Err(error.clone())));
        }
        if !entry.done {
            // A crashed flight left the row unfinished; the deployed gateway
            // refuses the retry rather than replaying an uncertain outcome.
            return Err(
                "Previous request outcome is unknown. Refresh sessions before trying again."
                    .to_owned(),
            );
        }
        Ok(Some(Ok(entry.result.clone())))
    }
}

/// Removes the flight entry on every exit path — done, error, or a
/// cancelled request — so a dead flight never blocks a later retry.
struct FlightCleanup<'a> {
    flights: &'a FlightLocks,
    key: String,
}

impl Drop for FlightCleanup<'_> {
    fn drop(&mut self) {
        if let Ok(mut flights) = self.flights.lock() {
            flights.remove(&self.key);
        }
    }
}

/// The deployed signature: `hash(JSON.stringify([method, args]))`. The
/// `preserve_order` feature keeps object keys in the wire's order, the way
/// the deployed JSON parser does, so a replayed request — and a row the
/// deployed gateway froze — always produces the same signature here.
fn signature(method: &str, args: &[Value]) -> String {
    let canonical = json!([method, args]).to_string();
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str, method: &str, args: Value) -> Request {
        Request {
            id: id.to_owned(),
            method: method.to_owned(),
            args: args.as_array().cloned().unwrap_or_default(),
        }
    }

    #[tokio::test]
    async fn a_repeated_request_id_replays_the_recorded_outcome() {
        let ledger = RequestLedger::new();
        let request = request("req-1", "stop", json!(["unit"]));
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let first = ledger
            .once("device", &request, || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(None) }
            })
            .await;
        assert_eq!(first, Ok(None));
        let second = ledger
            .once("device", &request, || async {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(None)
            })
            .await;
        assert_eq!(second, Ok(None));
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_replayed_error_is_identical_to_the_original() {
        let ledger = RequestLedger::new();
        let request = request("req-2", "interrupt", json!([]));
        let first = ledger
            .once("device", &request, || async {
                Err("The session could not be interrupted".to_owned())
            })
            .await;
        assert_eq!(
            first,
            Err("The session could not be interrupted".to_owned())
        );
        let second = ledger
            .once("device", &request, || async {
                panic!("must not run again")
            })
            .await;
        assert_eq!(
            second,
            Err("The session could not be interrupted".to_owned())
        );
    }

    #[tokio::test]
    async fn a_different_payload_under_the_same_id_is_a_collision() {
        let ledger = RequestLedger::new();
        let first = request("req-3", "stop", json!(["unit-a"]));
        let second = request("req-3", "stop", json!(["unit-b"]));
        assert_eq!(
            ledger.once("device", &first, || async { Ok(None) }).await,
            Ok(None)
        );
        assert_eq!(
            ledger
                .once("device", &second, || async { panic!("must not run") })
                .await,
            Err("Request ID was already used".to_owned())
        );
    }

    #[tokio::test]
    async fn request_ids_are_scoped_per_device() {
        let ledger = RequestLedger::new();
        let request = request("req-4", "stop", json!([]));
        assert_eq!(
            ledger
                .once("device-a", &request, || async { Ok(None) })
                .await,
            Ok(None)
        );
        // Another device reuses the id freely; the keys never collide.
        assert_eq!(
            ledger
                .once("device-b", &request, || async { Ok(None) })
                .await,
            Ok(None)
        );
    }

    #[tokio::test]
    async fn a_crashed_flight_reports_an_unknown_outcome() {
        let ledger = RequestLedger::new();
        let request = request("req-5", "stop", json!([]));
        let signature = signature(&request.method, &request.args);
        ledger
            .restore(vec![PersistedEntry {
                key: "device/req-5".to_owned(),
                signature,
                at: now_ms(),
                done: false,
                result: None,
                error: None,
            }])
            .await;
        assert_eq!(
            ledger
                .once("device", &request, || async { panic!("must not run") })
                .await,
            Err(
                "Previous request outcome is unknown. Refresh sessions before trying again."
                    .to_owned()
            )
        );
    }

    #[tokio::test]
    async fn an_electron_failure_row_replays_its_error() {
        // The deployed gateway stores a failed mutation unfinished with its
        // error; the retry replays that error, not an unknown outcome.
        let ledger = RequestLedger::new();
        let request = request("req-fail", "stop", json!([]));
        ledger
            .restore(vec![PersistedEntry {
                key: "device/req-fail".to_owned(),
                signature: signature(&request.method, &request.args),
                at: now_ms(),
                done: false,
                result: None,
                error: Some("The session could not be stopped".to_owned()),
            }])
            .await;
        assert_eq!(
            ledger
                .once("device", &request, || async { panic!("must not run") })
                .await,
            Err("The session could not be stopped".to_owned())
        );
    }

    #[tokio::test]
    async fn a_frozen_electron_row_matches_object_argument_key_order() {
        // The deployed signature hashes JSON.stringify([method, args]), which
        // keeps the wire's key order; the ledger must agree or a legitimate
        // retry of an object-argument request collides as "already used".
        let ledger = RequestLedger::new();
        let request = request("req-order", "create", json!([{"zeta": 1, "alpha": 2}]));
        let electron_signature = format!(
            "{:x}",
            Sha256::digest(br#"["create",[{"zeta":1,"alpha":2}]]"#)
        );
        ledger
            .restore(vec![PersistedEntry {
                key: "device/req-order".to_owned(),
                signature: electron_signature,
                at: now_ms(),
                done: true,
                result: Some(json!("created")),
                error: None,
            }])
            .await;
        assert_eq!(
            ledger
                .once("device", &request, || async { panic!("must not run") })
                .await,
            Ok(Some(json!("created")))
        );
    }

    #[tokio::test]
    async fn a_crash_during_the_flight_leaves_the_restart_refused() {
        // The "file" the persistence callback writes.
        let rows: Arc<std::sync::Mutex<Vec<PersistedEntry>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let ledger = Arc::new(RequestLedger::persistent({
            let rows = Arc::clone(&rows);
            move |entries| {
                *rows.lock().unwrap() = entries;
                Ok(())
            }
        }));
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Start the flight; the mutation is dispatched and then the task is
        // cancelled exactly where a crash would land.
        let runs_in_flight = Arc::clone(&runs);
        let mut flight = {
            let ledger = Arc::clone(&ledger);
            tokio::spawn(async move {
                let request = request("req-crash", "stop", json!([]));
                ledger
                    .once("device", &request, move || {
                        runs_in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async {
                            std::future::pending::<()>().await;
                            Ok(None)
                        }
                    })
                    .await
            })
        };
        // Wait for the dispatch to land; the pending row reached the file
        // before it, exactly where the deployed `once` persists it.
        for _ in 0..500 {
            if runs.load(std::sync::atomic::Ordering::SeqCst) == 1
                && !rows.lock().unwrap().is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(rows.lock().unwrap().len(), 1);
        flight.abort();
        let _ = (&mut flight).await;

        // A restart restores the unfinished row; the retry is refused instead
        // of repeating the action.
        let restarted = RequestLedger::new();
        let frozen = rows.lock().unwrap().clone();
        restarted.restore(frozen).await;
        let retry_request = request("req-crash", "stop", json!([]));
        let retry = restarted
            .once("device", &retry_request, || async {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(None)
            })
            .await;
        assert_eq!(
            retry,
            Err(
                "Previous request outcome is unknown. Refresh sessions before trying again."
                    .to_owned()
            )
        );
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the mutation ran exactly once"
        );
    }

    #[tokio::test]
    async fn queued_remote_mutations_recheck_the_peer_at_commit() {
        use super::super::control::{Peer, RemoteControl};
        use crate::remote_access::RemoteAccessStore;
        use std::{future::Future, task::Context};
        use tokio::sync::mpsc;

        for method in ["remote:save", "remote:revoke"] {
            for loss in ["revoked", "stopped", "expired"] {
                let fixture: Value = serde_json::from_slice(include_bytes!(
                    "../../../../tests/fixtures/companion-access-v1.json"
                ))
                .unwrap();
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("remote-access.json");
                let mut saved = fixture["saved"].clone();
                let caller = saved["devices"][0]["id"].as_str().unwrap().to_owned();
                let target = "6e5a64bc-2222-4333-9444-555555555555";
                let mut second = saved["devices"][0].clone();
                second["id"] = json!(target);
                second["secretHash"] = json!("b".repeat(64));
                saved["devices"].as_array_mut().unwrap().push(second);
                std::fs::write(&path, saved.to_string()).unwrap();
                let store = Arc::new(RemoteAccessStore::open(&path).unwrap());
                let control = RemoteControl::new(
                    store.clone(),
                    dir.path().to_owned(),
                    Arc::default(),
                    mpsc::unbounded_channel().0,
                );
                let (_, stopped) = control.prepare();
                control.set_running(true);
                control.revocation().register(&caller, false);
                let ledger = control.ledger().await;
                let request = request("queued", method, json!([target]));
                let disable = json!({"enabled": false, "url": saved["url"], "port": saved["port"]});
                let update = json!({"enabled": true, "url": saved["url"], "port": 43219});
                let peer = Peer {
                    device_id: &caller,
                    expires_at: if loss == "expired" {
                        now_ms() + 30
                    } else {
                        u64::MAX
                    },
                    stopped: &stopped,
                };
                // Poll exactly as far as the pending-row write. The handler
                // must not decide authorization before this queued point.
                let writing = ledger.persist_write.lock().await;
                let mut queued = std::pin::pin!(ledger.once(&caller, &request, || async {
                    if method == "remote:save" {
                        control.save_for(&peer, &update)
                    } else {
                        control.revoke_for(&peer, target)
                    }
                    .map(Some)
                }));
                assert!(
                    queued
                        .as_mut()
                        .poll(&mut Context::from_waker(std::task::Waker::noop()))
                        .is_pending()
                );
                assert!(ledger.entries.lock().await.values().any(|row| !row.done));
                match loss {
                    "revoked" => {
                        control.revoke(&caller).unwrap();
                    }
                    "stopped" => {
                        control.save(&disable).unwrap();
                        // A successor generation cannot reauthorize queued work.
                        control.save(&saved).unwrap();
                        control.prepare();
                        control.set_running(true);
                    }
                    _ => {
                        while now_ms() < peer.expires_at {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    }
                }
                drop(writing);
                let error = queued.await.unwrap_err();
                assert!(error.contains(loss), "{method}/{loss}: {error}");
                let reopened = RemoteAccessStore::open(&path).unwrap();
                assert_eq!(reopened.status(false)["port"], saved["port"]);
                assert!(
                    reopened.status(false)["devices"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["id"] == target)
                );
                let rows = reopened.ledger_rows();
                assert_eq!(rows.len(), 1);
                assert!(!rows[0].done);
                assert_eq!(rows[0].error.as_deref(), Some(error.as_str()));
            }
        }
    }

    #[tokio::test]
    async fn a_failed_pending_write_refuses_the_mutation() {
        let ledger =
            RequestLedger::persistent(|_entries| Err(io::Error::other("the disk is gone")));
        let first_request = request("req-write", "stop", json!([]));
        let retry_request = request("req-write", "stop", json!([]));
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let outcome = ledger
            .once("device", &first_request, || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(None) }
            })
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the mutation never ran"
        );
        // The pending row stays in place, so the retry is refused instead of
        // free to repeat — exactly where the deployed persist() throw behaves.
        let retry = ledger
            .once("device", &retry_request, || async {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(None)
            })
            .await;
        assert_eq!(
            retry,
            Err(
                "Previous request outcome is unknown. Refresh sessions before trying again."
                    .to_owned()
            )
        );
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_daily_cap_refuses_new_mutations_and_prunes_expired_rows() {
        let ledger = RequestLedger::new();
        let stale = PersistedEntry {
            key: "device/stale".to_owned(),
            signature: "stale".to_owned(),
            at: now_ms().saturating_sub(WINDOW_MS + 1),
            done: true,
            result: None,
            error: None,
        };
        ledger.restore(vec![stale]).await;
        for index in 0..MAX_ENTRIES {
            let request = request(&format!("req-{index}"), "stop", json!([]));
            let outcome = ledger.once("device", &request, || async { Ok(None) }).await;
            assert_eq!(outcome, Ok(None), "entry {index}");
        }
        // The pruned stale row freed nothing: 1,000 live entries refuse #1001.
        let request = request("req-over", "stop", json!([]));
        assert_eq!(
            ledger
                .once("device", &request, || async { panic!("must not run") })
                .await,
            Err("Daily action limit reached".to_owned())
        );
    }

    #[tokio::test]
    async fn a_concurrent_duplicate_shares_one_execution() {
        let ledger = Arc::new(RequestLedger::new());
        let request = Arc::new(request("req-6", "stop", json!([])));
        let started = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&started);
        let first = {
            let ledger = Arc::clone(&ledger);
            let request = Arc::clone(&request);
            tokio::spawn(async move {
                ledger
                    .once("device", &request, || async {
                        signal.notify_one();
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        Ok(None)
                    })
                    .await
            })
        };
        started.notified().await;
        // The duplicate arrives while the first flight runs: it waits for the
        // flight, then replays the recorded outcome instead of running again.
        let second = ledger
            .once("device", &request, || async { panic!("must not run") })
            .await;
        assert_eq!(second, Ok(None));
        assert_eq!(first.await.unwrap(), Ok(None));
    }

    #[test]
    fn the_signature_matches_the_deployed_canonical_form() {
        // JS `JSON.stringify(["stop", []])` and the Rust canonical form agree
        // for arrays; the hash is what the deployed ledger records.
        let canonical = json!(["stop", []]).to_string();
        assert_eq!(canonical, r#"["stop",[]]"#);
        let signature = signature("stop", &[]);
        assert_eq!(signature.len(), 64);
        assert!(signature.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
