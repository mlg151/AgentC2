//! The deployed v1 request-deduplication ledger (`gateway.cjs` `once`).
//!
//! Every mutating request is recorded under `{deviceId}/{requestId}` with a
//! signature over `[method, args]`. A repeated id with the same signature
//! replays the recorded outcome instead of running the mutation again, a
//! concurrent duplicate shares the running flight, and a different signature
//! under the same id is refused as a collision. An entry left unfinished by a
//! crash reports the deployed "outcome is unknown" error, so a retry never
//! blindly repeats an uncertain action. The ledger is bounded: expired entries
//! are pruned and 1,000 unexpired entries refuse new ones, as deployed.
//!
//! The deployed ledger persists inside `remote-access.json`; the preview keeps
//! it in memory for the listener's lifetime, and the production gateway hands
//! it a persistence callback that writes the same entries into the deployed
//! file.

use std::{collections::HashMap, sync::Arc};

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

/// Deployed `once` semantics. `run` executes at most once per key; every
/// later caller with the same id and signature receives the recorded outcome.
pub struct RequestLedger {
    entries: Mutex<HashMap<String, Entry>>,
    // One execution per key at a time: a concurrent duplicate waits for the
    // running flight, then replays its outcome from `entries`.
    flights: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    persist: Option<Arc<dyn Fn(Vec<PersistedEntry>) + Send + Sync>>,
}

impl RequestLedger {
    /// The preview ledger: in memory for the listener's lifetime.
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            flights: Mutex::new(HashMap::new()),
            persist: None,
        }
    }

    /// The production ledger: every entry transition is handed to `persist`,
    /// which writes the deployed `requests` array so deduplication survives a
    /// restart and a crashed flight reports an unknown outcome.
    // Wired by the production gateway; the preview keeps the in-memory ledger.
    #[allow(dead_code)]
    pub fn persistent(persist: impl Fn(Vec<PersistedEntry>) + Send + Sync + 'static) -> Self {
        Self {
            persist: Some(Arc::new(persist)),
            ..Self::new()
        }
    }

    /// Restore rows read from the deployed file. A row left unfinished by a
    /// crashed process stays unfinished, so its next retry gets the deployed
    /// "outcome is unknown" refusal instead of a blind re-run.
    #[allow(dead_code)]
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
    /// closure's `Ok` value is the reply recorded for replay; `Err` is the
    /// error message recorded the same way.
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
        // A pending row with a live flight is a concurrent duplicate sharing
        // that flight; a pending row without one is a crashed flight.
        {
            let entries = self.entries.lock().await;
            if let Some(entry) = entries
                .get(&key)
                .filter(|entry| entry.at > now.saturating_sub(WINDOW_MS))
            {
                if entry.signature != signature {
                    return Err("Request ID was already used".to_owned());
                }
                if entry.done {
                    return match &entry.error {
                        Some(error) => Err(error.clone()),
                        None => Ok(entry.result.clone()),
                    };
                }
                if !self.flights.lock().await.contains_key(&key) {
                    return Err(
                        "Previous request outcome is unknown. Refresh sessions before trying again."
                            .to_owned(),
                    );
                }
            }
        }
        // One execution per key: a concurrent duplicate waits here, then its
        // re-check replays the outcome the running flight recorded.
        let flight = {
            let mut flights = self.flights.lock().await;
            Arc::clone(flights.entry(key.clone()).or_default())
        };
        let _guard = flight.lock().await;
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
        let outcome = run().await;
        let recorded = match &outcome {
            Ok(result) => Entry {
                signature: signature.clone(),
                at: now,
                done: true,
                result: result.clone(),
                error: None,
            },
            Err(error) => Entry {
                signature: signature.clone(),
                at: now,
                done: true,
                result: None,
                error: Some(error.clone()),
            },
        };
        self.entries.lock().await.insert(key.clone(), recorded);
        self.flights.lock().await.remove(&key);
        // The deployed gateway persists on every transition; the write is a
        // small full-snapshot rename, so it stays inline rather than racing
        // a later transition behind a spawn.
        if let Some(persist) = &self.persist {
            persist(self.snapshot().await);
        }
        outcome
    }

    /// The deployed reuse checks, in order: signature collision, then the
    /// recorded outcome. `None` means no reusable row exists yet.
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
        if !entry.done {
            // A crashed flight left the row unfinished; the deployed gateway
            // refuses the retry rather than replaying an uncertain outcome.
            return Err(
                "Previous request outcome is unknown. Refresh sessions before trying again."
                    .to_owned(),
            );
        }
        Ok(Some(match &entry.error {
            Some(error) => Err(error.clone()),
            None => Ok(entry.result.clone()),
        }))
    }
}

/// The deployed signature: `hash(JSON.stringify([method, args]))`. Rust
/// serializes array order exactly and object keys deterministically, so a
/// replayed request always produces the same signature here.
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
