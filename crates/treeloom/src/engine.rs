//! IO-free base-aware LWW sync state machine.
//!
//! Each platform drives [`Engine`] from its own transport (`ureq`, `fetch`, CloudKit, or
//! [`crate::memory::MemoryServer`]). Because backends store whole records, saves merge local
//! state with the last-seen backend `base` and attach its `etag` so conditional saves never
//! overwrite concurrent writes or drop tombstoned history.

use std::collections::HashMap;
use std::fmt::Display;
use std::hash::Hash;
use std::marker::PhantomData;
use std::str::FromStr;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::wire::{ChangeBatch, Envelope, SaveResult, WireEnvelope};

/// A replicated record supporting deterministic LWW merge and optional 3-way conflict extraction.
pub trait SyncRecord: Clone + PartialEq {
    /// Commutative, associative, idempotent merge of two record versions.
    fn merge(&self, other: &Self) -> Self;

    /// Returns `(field_name, losing_value)` pairs where `local` and `remote` both modified
    /// the same field since `self` (the last-seen `base`) with different values.
    fn lost_values(&self, _local: &Self, _remote: &Self) -> Vec<(&'static str, String)> {
        Vec::new()
    }
}

impl SyncRecord for () {
    fn merge(&self, _other: &Self) -> Self {}
}

/// Local storage interface consumed by [`Engine`].
pub trait RecordStore<Id, Rec, Aux = ()> {
    /// Record ids modified locally and not yet saved to the backend, up to `limit`.
    fn unsent(&self, limit: usize) -> Vec<Id>;
    /// Current local version of `id` (live record, tombstone, or `None`).
    fn local(&self, id: &Id) -> Option<Rec>;
    /// Applies records merged with local versions into local storage.
    fn apply(&mut self, records: Vec<Rec>);
    /// Clears `id` from the outbox once its save has been acknowledged.
    fn clear_unsent(&mut self, id: &Id);
    /// Last-seen backend `(etag, record)` base for `id`.
    fn base(&self, id: &Id) -> Option<(String, Rec)>;
    /// Updates the last-seen backend `(etag, record)` base for `id`.
    fn set_base(&mut self, id: &Id, etag: String, record: Rec);
    /// Pull cursor where the last fetch left off.
    fn cursor(&self) -> Option<String>;
    /// Updates the pull cursor.
    fn set_cursor(&mut self, cursor: String);
    /// Records a losing conflict value noticed during 3-way merge.
    fn keep_lost(&mut self, _id: &Id, _field: &str, _value: String) {}

    /// Whether the optional singleton auxiliary record (e.g. preferences) has unsent changes.
    fn aux_unsent(&self) -> bool {
        false
    }
    /// Local version of the singleton auxiliary record.
    fn local_aux(&self) -> Aux
    where
        Aux: Default,
    {
        Aux::default()
    }
    /// Applies the merged singleton auxiliary record.
    fn apply_aux(&mut self, _merged: Aux) {}
    /// Clears the singleton auxiliary record's unsent flag.
    fn clear_aux_unsent(&mut self) {}
    /// Last-seen backend `(etag, aux)` base.
    fn aux_base(&self) -> Option<(String, Aux)> {
        None
    }
    /// Updates the last-seen backend `(etag, aux)` base.
    fn set_aux_base(&mut self, _etag: String, _record: Aux) {}
}

/// Translates between domain records and wire [`Envelope`] values.
pub trait EnvelopeCodec<Id, Rec, Aux, Env> {
    /// Serializes a primary record into a wire envelope.
    fn encode_record(&self, id: &Id, record: &Rec, etag: Option<String>) -> Env;
    /// Decodes a primary record and its `Id` from a wire envelope.
    fn decode_record(&self, env: &Env) -> Option<(Id, Rec)>;
    /// Parses a string record id from a save result or envelope.
    fn parse_id(&self, raw: &str) -> Option<Id>;

    /// Returns `true` if `raw` is the singleton auxiliary record id.
    fn is_aux_id(&self, _raw: &str) -> bool {
        false
    }
    /// Returns `true` if `env` carries the singleton auxiliary record.
    fn is_aux_envelope(&self, _env: &Env) -> bool {
        false
    }
    /// Serializes the singleton auxiliary record into a wire envelope.
    fn encode_aux(&self, _aux: &Aux, _etag: Option<String>) -> Option<Env> {
        None
    }
    /// Decodes the singleton auxiliary record from a wire envelope.
    fn decode_aux(&self, _env: &Env) -> Option<Aux> {
        None
    }
}

/// Default JSON codec for primary records encoded in [`Envelope<String>`].
#[derive(Debug, Clone)]
pub struct JsonRecordCodec<Id> {
    /// Kind discriminant placed on outgoing envelopes and matched on incoming ones.
    pub kind: String,
    _marker: PhantomData<fn() -> Id>,
}

impl<Id> JsonRecordCodec<Id> {
    /// Creates a JSON codec matching `kind`.
    pub fn new(kind: impl Into<String>) -> Self {
        Self { kind: kind.into(), _marker: PhantomData }
    }
}

impl<Id, Rec> EnvelopeCodec<Id, Rec, (), Envelope<String>> for JsonRecordCodec<Id>
where
    Id: Display + FromStr,
    Rec: Serialize + DeserializeOwned,
{
    fn encode_record(&self, id: &Id, record: &Rec, etag: Option<String>) -> Envelope<String> {
        Envelope::from_payload(self.kind.clone(), id.to_string(), etag, record).expect("record is serializable JSON")
    }

    fn decode_record(&self, env: &Envelope<String>) -> Option<(Id, Rec)> {
        if env.kind != self.kind {
            return None;
        }
        let id = env.id.parse().ok()?;
        let rec = env.decode_payload()?;
        Some((id, rec))
    }

    fn parse_id(&self, raw: &str) -> Option<Id> {
        raw.parse().ok()
    }
}

/// Pull/push backend transport interface.
pub trait Backend<Env = Envelope<String>> {
    /// Conditionally saves envelopes against their `etag`s.
    fn modify(&mut self, saves: Vec<Env>) -> Result<Vec<SaveResult<Env>>, String>;
    /// Fetches envelopes saved after `cursor`, oldest first, up to `limit`.
    fn changes(&mut self, cursor: Option<&str>, limit: usize) -> Result<ChangeBatch<Env>, String>;
    /// Sets optional long-polling wait duration for [`Backend::changes`].
    fn set_wait(&mut self, _wait: std::time::Duration) {}
    /// Returns whether a binary blob named `name` is already stored.
    fn has_blob(&mut self, _name: &str) -> Result<bool, String> {
        Err("this backend keeps no blobs".into())
    }
    /// Stores binary blob `bytes` under `name`.
    fn put_blob(&mut self, _name: &str, _bytes: Vec<u8>) -> Result<(), String> {
        Err("this backend keeps no blobs".into())
    }
    /// Retrieves binary blob `name`, or `None` if absent.
    fn get_blob(&mut self, _name: &str) -> Result<Option<Vec<u8>>, String> {
        Err("this backend keeps no blobs".into())
    }
}

/// Summary of one [`sync_once`] round.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Number of envelopes sent to [`Backend::modify`].
    pub sent: usize,
    /// Number of primary records applied from [`Backend::changes`].
    pub received: usize,
    /// Whether the outbox and auxiliary record have nothing left to send.
    pub settled: bool,
}

/// Per-store sync state machine tracking in-flight saves.
#[derive(Debug)]
pub struct Engine<Id, Rec, Aux = ()> {
    in_flight: HashMap<Id, Rec>,
    aux_in_flight: Option<Aux>,
}

impl<Id, Rec, Aux> Default for Engine<Id, Rec, Aux> {
    fn default() -> Self {
        Self { in_flight: HashMap::new(), aux_in_flight: None }
    }
}

impl<Id, Rec, Aux> Engine<Id, Rec, Aux>
where
    Id: Clone + Eq + Hash,
    Rec: SyncRecord,
    Aux: SyncRecord + Default,
{
    /// Creates a new idle sync engine.
    pub fn new() -> Self {
        Self::default()
    }

    /// Produces up to `limit` base-merged envelopes ready to save, marking them in flight.
    pub fn next_saves<Env>(
        &mut self,
        store: &dyn RecordStore<Id, Rec, Aux>,
        codec: &dyn EnvelopeCodec<Id, Rec, Aux, Env>,
        limit: usize,
    ) -> Vec<Env> {
        let mut out = Vec::new();
        if limit > 0 && store.aux_unsent() && self.aux_in_flight.is_none() {
            let (etag, record) = match store.aux_base() {
                Some((etag, base)) => (Some(etag), store.local_aux().merge(&base)),
                None => (None, store.local_aux()),
            };
            if let Some(env) = codec.encode_aux(&record, etag) {
                out.push(env);
                self.aux_in_flight = Some(record);
            }
        }
        for id in store.unsent(limit + self.in_flight.len()) {
            if out.len() == limit {
                break;
            }
            if self.in_flight.contains_key(&id) {
                continue;
            }
            let local = store.local(&id);
            let (etag, record) = match (store.base(&id), local) {
                (Some((etag, base)), Some(local)) => (Some(etag), local.merge(&base)),
                (Some((etag, base)), None) => (Some(etag), base),
                (None, Some(local)) => (None, local),
                (None, None) => continue,
            };
            out.push(codec.encode_record(&id, &record, etag));
            self.in_flight.insert(id, record);
        }
        out
    }

    /// Processes backend save outcomes, clearing covered outbox items and merging conflicts.
    pub fn on_saved<Env: WireEnvelope>(
        &mut self,
        store: &mut dyn RecordStore<Id, Rec, Aux>,
        codec: &dyn EnvelopeCodec<Id, Rec, Aux, Env>,
        results: Vec<SaveResult<Env>>,
    ) {
        let mut batch = Batch::default();
        for result in results {
            match result {
                SaveResult::Saved { id, etag } if codec.is_aux_id(&id) => {
                    let Some(sent) = self.aux_in_flight.take() else {
                        continue;
                    };
                    if store.local_aux().merge(&sent) == sent {
                        store.clear_aux_unsent();
                    }
                    store.set_aux_base(etag, sent);
                }
                SaveResult::Saved { id, etag } => {
                    let Some(id) = codec.parse_id(&id) else {
                        continue;
                    };
                    let Some(sent) = self.in_flight.remove(&id) else {
                        continue;
                    };
                    if batch.touches(&id) {
                        std::mem::take(&mut batch).flush(store);
                    }
                    let covered = store.local(&id).is_none_or(|local| local.merge(&sent) == sent);
                    if covered {
                        store.clear_unsent(&id);
                    }
                    store.set_base(&id, etag, sent);
                }
                SaveResult::Conflict { server } if codec.is_aux_envelope(&server) => {
                    self.aux_in_flight = None;
                    self.take_aux(store, codec, &server);
                }
                SaveResult::Conflict { server } => {
                    let Some(id) = codec.parse_id(server.id()) else {
                        continue;
                    };
                    self.in_flight.remove(&id);
                    self.take(store, codec, &mut batch, &server);
                }
                SaveResult::Failed { id, .. } if codec.is_aux_id(&id) => {
                    self.aux_in_flight = None;
                }
                SaveResult::Failed { id, .. } => {
                    if let Some(id) = codec.parse_id(&id) {
                        self.in_flight.remove(&id);
                    }
                }
            }
        }
        batch.flush(store);
    }

    /// Applies a fetched [`ChangeBatch`] and advances the store cursor.
    ///
    /// The whole batch reaches the store in one [`RecordStore::apply`] call, followed by its
    /// bases, so a store that derives a view from its records (a tree's children and
    /// reachability) derives it once per batch rather than once per record.
    ///
    /// Returns the ids of primary records that were updated (skipping echoes whose `etag`
    /// already matches the stored base).
    pub fn on_fetched<Env: WireEnvelope>(
        &mut self,
        store: &mut dyn RecordStore<Id, Rec, Aux>,
        codec: &dyn EnvelopeCodec<Id, Rec, Aux, Env>,
        batch: ChangeBatch<Env>,
    ) -> Vec<Id> {
        let mut merged = Batch::default();
        let ids = batch.records.iter().filter_map(|e| self.take(store, codec, &mut merged, e)).collect();
        merged.flush(store);
        store.set_cursor(batch.cursor);
        ids
    }

    fn take_aux<Env: WireEnvelope>(
        &mut self,
        store: &mut dyn RecordStore<Id, Rec, Aux>,
        codec: &dyn EnvelopeCodec<Id, Rec, Aux, Env>,
        envelope: &Env,
    ) {
        let Some(remote) = codec.decode_aux(envelope) else {
            return;
        };
        if envelope.etag().is_some() && store.aux_base().is_some_and(|(etag, _)| envelope.etag() == Some(etag.as_str())) {
            return;
        }
        store.apply_aux(store.local_aux().merge(&remote));
        if let Some(etag) = envelope.etag() {
            store.set_aux_base(etag.to_string(), remote);
        }
    }

    /// Merge one fetched or conflicting record into `batch`, which the caller applies.
    fn take<Env: WireEnvelope>(
        &mut self,
        store: &mut dyn RecordStore<Id, Rec, Aux>,
        codec: &dyn EnvelopeCodec<Id, Rec, Aux, Env>,
        batch: &mut Batch<Id, Rec>,
        envelope: &Env,
    ) -> Option<Id> {
        if codec.is_aux_envelope(envelope) {
            self.take_aux(store, codec, envelope);
            return None;
        }
        let (id, remote) = codec.decode_record(envelope)?;
        let base = batch.base(store, &id);
        if envelope.etag().is_some() && base.as_ref().is_some_and(|(etag, _)| envelope.etag() == Some(etag.as_str())) {
            return None;
        }
        let merged = match batch.local(store, &id) {
            Some(local) => {
                if let Some((_, base)) = &base {
                    for (field, value) in base.lost_values(&local, &remote) {
                        store.keep_lost(&id, field, value);
                    }
                }
                local.merge(&remote)
            }
            None => remote.clone(),
        };
        batch.put(id.clone(), merged);
        if let Some(etag) = envelope.etag() {
            batch.set_base(id.clone(), etag.to_string(), remote);
        }
        Some(id)
    }
}

/// Records merged from one fetch or save answer, waiting to reach the store together.
/// A record that comes twice merges with its first version here, not with the store's.
struct Batch<Id, Rec> {
    merged: Vec<Rec>,
    merged_at: HashMap<Id, usize>,
    bases: Vec<(Id, String, Rec)>,
    base_at: HashMap<Id, usize>,
}

impl<Id, Rec> Default for Batch<Id, Rec> {
    fn default() -> Self {
        Self { merged: Vec::new(), merged_at: HashMap::new(), bases: Vec::new(), base_at: HashMap::new() }
    }
}

impl<Id: Clone + Eq + Hash, Rec: Clone> Batch<Id, Rec> {
    fn local<Aux>(&self, store: &dyn RecordStore<Id, Rec, Aux>, id: &Id) -> Option<Rec> {
        match self.merged_at.get(id) {
            Some(&ix) => Some(self.merged[ix].clone()),
            None => store.local(id),
        }
    }

    fn base<Aux>(&self, store: &dyn RecordStore<Id, Rec, Aux>, id: &Id) -> Option<(String, Rec)> {
        match self.base_at.get(id) {
            Some(&ix) => Some((self.bases[ix].1.clone(), self.bases[ix].2.clone())),
            None => store.base(id),
        }
    }

    fn put(&mut self, id: Id, record: Rec) {
        match self.merged_at.get(&id) {
            Some(&ix) => self.merged[ix] = record,
            None => {
                self.merged_at.insert(id, self.merged.len());
                self.merged.push(record);
            }
        }
    }

    fn set_base(&mut self, id: Id, etag: String, record: Rec) {
        match self.base_at.get(&id) {
            Some(&ix) => self.bases[ix] = (id, etag, record),
            None => {
                self.base_at.insert(id.clone(), self.bases.len());
                self.bases.push((id, etag, record));
            }
        }
    }

    /// Whether `id` waits in this batch.
    fn touches(&self, id: &Id) -> bool {
        self.merged_at.contains_key(id) || self.base_at.contains_key(id)
    }

    /// Apply the records, then note their bases: a base saved without its record would let
    /// the next fetch skip a version never applied.
    fn flush<Aux>(self, store: &mut dyn RecordStore<Id, Rec, Aux>) {
        if !self.merged.is_empty() {
            store.apply(self.merged);
        }
        for (id, etag, record) in self.bases {
            store.set_base(&id, etag, record);
        }
    }
}

/// Runs one push-then-pull sync round against a pull-style [`Backend`].
pub fn sync_once<Id, Rec, Aux, Env>(
    engine: &mut Engine<Id, Rec, Aux>,
    store: &mut dyn RecordStore<Id, Rec, Aux>,
    codec: &dyn EnvelopeCodec<Id, Rec, Aux, Env>,
    backend: &mut dyn Backend<Env>,
    batch: usize,
) -> Result<SyncReport, String>
where
    Id: Clone + Eq + Hash,
    Rec: SyncRecord,
    Aux: SyncRecord + Default,
    Env: WireEnvelope,
{
    let mut report = SyncReport::default();
    for _ in 0..1000 {
        let saves = engine.next_saves(store, codec, batch);
        if saves.is_empty() {
            break;
        }
        let ids: Vec<String> = saves.iter().map(|e| e.id().to_string()).collect();
        report.sent += saves.len();
        match backend.modify(saves) {
            Ok(results) => engine.on_saved(store, codec, results),
            Err(error) => {
                let failed = ids.into_iter().map(|id| SaveResult::Failed { id, error: error.clone() }).collect();
                engine.on_saved(store, codec, failed);
                return Err(error);
            }
        }
    }
    let pull_limit = batch.max(1);
    loop {
        let before_cursor = store.cursor();
        let changes = backend.changes(before_cursor.as_deref(), pull_limit)?;
        let more = changes.more;
        let empty = changes.records.is_empty();
        report.received += engine.on_fetched(store, codec, changes).len();
        if !more || (empty && store.cursor() == before_cursor) {
            break;
        }
    }
    report.settled = store.unsent(1).is_empty() && !store.aux_unsent();
    Ok(report)
}
