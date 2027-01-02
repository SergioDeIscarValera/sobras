//! What the coordinator knows of the large files that machines give each other:
//! who has some of each, where they are, and which parts went out the least.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{Ipv4Addr, SocketAddr};

use serde::{Deserialize, Serialize};

use crate::id::{Hash, Key};
use crate::link::{Mate, Ring};
use crate::near::ways;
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
    /// Where each one was seen, and its address in its house.
    addresses: BTreeMap<Key, (SocketAddr, Option<Ipv4Addr>)>,
    files: HashMap<Hash, Shared>,
    /// Whom each machine has to call, until it asks.
    calls: BTreeMap<Key, Vec<Neighbour>>,
    /// The same, for the machines of a team.
    rings: BTreeMap<Key, Vec<Ring>>,
}

impl Swarm {
    pub fn join(&mut self, key: Key, seen: SocketAddr, near: Option<Ipv4Addr>) {
        self.addresses.insert(key, (seen, near));
        self.calls.remove(&key);
        self.rings.remove(&key);
        // It may be another day, and the files gone.
        self.files.retain(|_, file| {
            file.who.remove(&key);
            !file.who.is_empty()
        });
    }

    /// Where one machine has to call another.
    fn ways(&self, from: &Key, to: &Key) -> Option<String> {
        let (seen, near) = *self.addresses.get(to)?;
        Some(ways(self.addresses.get(from)?.1, near, seen))
    }

    /// Notes that a machine wants a file, and returns whom to call. They will
    /// call it too: a firewall often lets only one of the two through.
    pub fn enter(&mut self, key: Key, blob: &Blob, here: &BTreeSet<Key>) -> Vec<Neighbour> {
        let new = || Shared { given: vec![0; parts(blob.size)], who: BTreeSet::new() };
        let file = self.files.entry(blob.hash).or_insert_with(new);
        file.who.retain(|one| here.contains(one));
        let first = file.who.insert(key);
        let others: Vec<Key> = file.who.iter().filter(|one| **one != key).copied().collect();
        let place = |from: Key, to: Key| {
            Some(Neighbour { key: to, address: self.ways(&from, &to)?, blob: blob.clone() })
        };
        let found = others.iter().filter_map(|other| place(key, *other)).collect();
        let calls = others.iter().filter_map(|other| Some((*other, place(*other, key)?)));
        for (other, place) in calls.filter(|_| first).collect::<Vec<_>>() {
            self.calls.entry(other).or_default().push(place);
        }
        found
    }

    pub fn calls(&mut self, key: Key) -> Vec<Neighbour> {
        self.calls.remove(&key).unwrap_or_default()
    }

    /// Where one of a team has to call each machine of it, if all of them are known.
    pub fn team(&self, from: Key, keys: &[Key]) -> Option<Vec<Mate>> {
        let mate = |key: &Key| Some(Mate { key: *key, address: self.ways(&from, key)? });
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
        let at = |last| SocketAddr::from(([10, 0, 0, last], 1));
        swarm.join(one, at(1), None);
        swarm.join(two, at(2), None);
        assert_eq!(swarm.enter(one, &blob, &here), []);
        assert_eq!(swarm.enter(two, &blob, &here)[0].address, "10.0.0.1:1");
        assert_eq!(swarm.calls(one)[0].address, "10.0.0.2:1");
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
