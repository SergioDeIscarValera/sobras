//! What the coordinator knows of the large files that machines give each other:
//! who has some of each, where they are, and which parts went out the least.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::id::{Hash, Key};
use crate::link::{Mate, Ring};
use crate::share::parts;
use crate::store::Blob;

/// A machine that has a file, or wants it, and where to call it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Neighbour {
    pub key: Key,
    pub address: String,
    pub blob: Blob,
}

struct Shared {
    given: Vec<u32>,
    who: BTreeSet<Key>,
}

#[derive(Default)]
pub struct Swarm {
    addresses: BTreeMap<Key, String>,
    files: HashMap<Hash, Shared>,
    /// Whom each machine has to call, until it asks.
    calls: BTreeMap<Key, Vec<Neighbour>>,
    /// The same, for the machines of a team.
    rings: BTreeMap<Key, Vec<Ring>>,
}

impl Swarm {
    pub fn join(&mut self, key: Key, address: String) {
        self.addresses.insert(key, address);
        self.calls.remove(&key);
        self.rings.remove(&key);
        // It may be another day, and the files gone.
        self.files.retain(|_, file| {
            file.who.remove(&key);
            !file.who.is_empty()
        });
    }

    /// Notes that a machine wants a file, and returns whom to call. They will
    /// call it too: a firewall often lets only one of the two through.
    pub fn enter(&mut self, key: Key, blob: &Blob, here: &BTreeSet<Key>) -> Vec<Neighbour> {
        let new = || Shared { given: vec![0; parts(blob.size)], who: BTreeSet::new() };
        let file = self.files.entry(blob.hash).or_insert_with(new);
        file.who.retain(|one| here.contains(one));
        let first = file.who.insert(key);
        let place = |key: &Key| {
            let address = self.addresses.get(key)?.clone();
            Some(Neighbour { key: *key, address, blob: blob.clone() })
        };
        let others: Vec<_> = file.who.iter().filter(|one| **one != key).collect();
        if let (true, Some(place)) = (first, place(&key)) {
            for other in &others {
                self.calls.entry(**other).or_default().push(place.clone());
            }
        }
        others.into_iter().filter_map(place).collect()
    }

    pub fn calls(&mut self, key: Key) -> Vec<Neighbour> {
        self.calls.remove(&key).unwrap_or_default()
    }

    /// Where to call each machine of a team, if all of them are known.
    pub fn team(&self, keys: &[Key]) -> Option<Vec<Mate>> {
        let mate = |key: &Key| Some(Mate { key: *key, address: self.addresses.get(key)?.clone() });
        keys.iter().map(mate).collect()
    }

    /// Notes what to tell a machine about a call that another cannot make.
    pub fn ring(&mut self, key: Key, ring: Ring) {
        self.rings.entry(key).or_default().push(ring);
    }

    pub fn rings(&mut self, key: Key) -> Vec<Ring> {
        self.rings.remove(&key).unwrap_or_default()
    }

    /// Of the parts that a machine lacks, one that the fewest have been given:
    /// the others can get the rest from it.
    pub fn pick(&mut self, hash: &Hash, lacks: &[usize]) -> Option<usize> {
        let given = &mut self.files.get_mut(hash)?.given;
        let lacks = lacks.iter().copied().filter(|&part| part < given.len());
        let part = lacks.min_by_key(|&part| given[part])?;
        given[part] += 1;
        Some(part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::Id;
    use crate::share::PART;

    #[test]
    fn two_machines_get_different_parts_and_call_each_other() {
        let (one, two) = (Id([1; 32]), Id([2; 32]));
        let here = BTreeSet::from([one, two]);
        let blob = Blob { hash: Id([9; 32]), size: 4 * PART };
        let mut swarm = Swarm::default();
        swarm.join(one, "a:1".into());
        swarm.join(two, "b:1".into());
        assert_eq!(swarm.enter(one, &blob, &here), []);
        assert_eq!(swarm.enter(two, &blob, &here)[0].address, "a:1");
        assert_eq!(swarm.calls(one)[0].address, "b:1");
        assert!(swarm.calls(one).is_empty() && swarm.calls(two).is_empty());
        // Asking again, after an error, calls nobody twice.
        swarm.enter(two, &blob, &here);
        assert!(swarm.calls(one).is_empty());

        assert_eq!(swarm.pick(&blob.hash, &[0, 1, 2, 3]), Some(0));
        assert_eq!(swarm.pick(&blob.hash, &[0, 1, 2, 3]), Some(1));
        assert_eq!(swarm.pick(&blob.hash, &[1, 2, 3]), Some(2));
        assert_eq!(swarm.pick(&blob.hash, &[7]), None);

        // One went away: nobody is sent to it.
        assert_eq!(swarm.enter(two, &blob, &BTreeSet::from([two])), []);
    }
}
