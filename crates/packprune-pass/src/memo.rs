//! Run-scoped memo shared by passes within a single [`crate::run`] invocation: parsed JSON trees keyed by content
//! digest (so edits naturally miss), and typed derived views keyed by `(pack digest, tag)`. [`PassMemo::retain`]
//! drops what an applied edit superseded, so the memo holds one pack state rather than every one the run went through.

use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use packprune_pack::json::{self, Node};
use packprune_pack::{Digest, Entry, PackInput};

const SHARDS: usize = 32;

type JsonShard = RwLock<HashMap<Digest, Option<Arc<Node>>>>;
type SlotKey = (TypeId, Digest, u64);
type SlotMap = RwLock<HashMap<SlotKey, Arc<dyn Any + Send + Sync>>>;

/// Run-scoped cache shared by passes during one pass run. Dropped at the end of [`crate::run`].
pub struct PassMemo {
    json: [JsonShard; SHARDS],
    slots: SlotMap,
}

impl Default for PassMemo {
    fn default() -> Self {
        Self {
            json: std::array::from_fn(|_| RwLock::new(HashMap::new())),
            slots: RwLock::new(HashMap::new()),
        }
    }
}

impl PassMemo {
    /// Strict-JSON parsed tree of `entry`, cached by `entry.digest` across passes of the run.
    pub fn json(&self, entry: &Entry) -> Option<Arc<Node>> {
        let shard = &self.json[entry.digest.0[0] as usize & (SHARDS - 1)];
        if let Some(hit) = shard
            .read()
            .expect("pass memo lock poisoned")
            .get(&entry.digest)
        {
            return hit.as_ref().map(Arc::clone);
        }
        let parsed = json::parse(&entry.blob).ok().map(Arc::new);
        let mut map = shard.write().expect("pass memo lock poisoned");
        let slot = map.entry(entry.digest).or_insert(parsed);
        slot.as_ref().map(Arc::clone)
    }

    /// Drops the trees of contents `pack` no longer holds and the views of other pack states.
    pub fn retain(&self, pack: &PackInput) {
        let live: HashSet<Digest> = pack.files.values().map(|entry| entry.digest).collect();
        for shard in &self.json {
            shard
                .write()
                .expect("pass memo lock poisoned")
                .retain(|digest, _| live.contains(digest));
        }
        self.slots
            .write()
            .expect("pass memo lock poisoned")
            .retain(|(_, digest, _), _| *digest == pack.digest);
    }

    /// Returns a cached value of type `T` for `(digest, tag)`, or builds and inserts it once.
    pub fn get_or_try_insert<T, E>(
        &self,
        digest: Digest,
        tag: u64,
        build: impl FnOnce() -> Result<T, E>,
    ) -> Result<Arc<T>, E>
    where
        T: Any + Send + Sync + 'static,
    {
        let key = (TypeId::of::<T>(), digest, tag);
        if let Some(hit) = self
            .slots
            .read()
            .expect("pass memo lock poisoned")
            .get(&key)
        {
            return Ok(Arc::clone(hit)
                .downcast::<T>()
                .expect("slot type matches TypeId key"));
        }
        let built: Arc<dyn Any + Send + Sync> = Arc::new(build()?);
        let mut map = self.slots.write().expect("pass memo lock poisoned");
        let stored = map.entry(key).or_insert(built);
        Ok(Arc::clone(stored)
            .downcast::<T>()
            .expect("slot type matches TypeId key"))
    }
}
