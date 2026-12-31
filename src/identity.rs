//! A stable identity, so devices see the same receiver after a restart.

use std::io;

use shairplay::{MemoryPairingStore, PairingStore};

pub const FILE: &str = "airplay-receiver.identity";

pub struct Store {
    pub hwaddr: [u8; 6],
    seed: [u8; 32],
    paired: MemoryPairingStore,
}

impl Store {
    pub fn open() -> io::Result<Self> {
        let file = crate::data_file(FILE)?;
        let bytes: [u8; 38] = match std::fs::read(&file).ok().and_then(|b| b.try_into().ok()) {
            Some(saved) => saved,
            None => {
                let mut fresh = [0u8; 38];
                getrandom::fill(&mut fresh).map_err(io::Error::other)?;
                fresh[0] = fresh[0] & 0xfc | 0x02; // locally administered, single device
                std::fs::write(&file, fresh)?;
                fresh
            }
        };
        Ok(Self {
            hwaddr: bytes[..6].try_into().unwrap(),
            seed: bytes[6..].try_into().unwrap(),
            paired: MemoryPairingStore::default(),
        })
    }
}

impl PairingStore for Store {
    fn get(&self, id: &str) -> Option<[u8; 32]> {
        self.paired.get(id)
    }
    fn put(&self, id: &str, key: [u8; 32]) {
        self.paired.put(id, key);
    }
    fn remove(&self, id: &str) {
        self.paired.remove(id);
    }
    fn load_identity(&self) -> Option<[u8; 32]> {
        Some(self.seed)
    }
}
