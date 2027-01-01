//! Counts unauthenticated SSH connections so anonymous peers cannot exhaust slots.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use crate::types::lock_unpoison;

const PLACES: usize = 512;
const PLACES_PER_ADDRESS: usize = 16;

#[derive(Default)]
struct Places {
    by_address: HashMap<IpAddr, usize>,
    total: usize,
}

#[derive(Default)]
pub struct Lobby(Mutex<Places>);

pub struct Place {
    lobby: Arc<Lobby>,
    address: IpAddr,
}

impl Lobby {
    pub fn enter(self: &Arc<Self>, peer: IpAddr) -> Option<Place> {
        let address = client(peer);
        let mut places = lock_unpoison(&self.0);
        let here = places.by_address.get(&address).copied().unwrap_or(0);
        if here >= PLACES_PER_ADDRESS || places.total >= PLACES {
            return None;
        }
        places.by_address.insert(address, here + 1);
        places.total += 1;
        Some(Place { lobby: Arc::clone(self), address })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let places = &mut *lock_unpoison(&self.lobby.0);
        match places.by_address.get_mut(&self.address) {
            Some(c) if *c > 1 => {
                *c -= 1;
                places.total -= 1;
            }
            Some(_) => {
                places.by_address.remove(&self.address);
                places.total -= 1;
            }
            None => {}
        }
    }
}

fn client(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => Ipv6Addr::from_bits(v6.to_bits() & (!0 << 64)).into(),
        addr => addr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enter(lobby: &Arc<Lobby>, addr: &str) -> Option<Place> {
        lobby.enter(addr.parse().unwrap())
    }

    #[test]
    fn one_address_has_a_few_places() {
        let lobby = Arc::new(Lobby::default());
        for (first, same, other) in [
            ("192.0.2.1", "::ffff:192.0.2.1", "192.0.2.2"),
            ("2001:db8:0:1::1", "2001:db8:0:1:ffff::2", "2001:db8:0:2::1"),
        ] {
            let mut taken: Vec<_> =
                (0..PLACES_PER_ADDRESS).map(|_| enter(&lobby, first).unwrap()).collect();
            assert!(enter(&lobby, same).is_none(), "{same}");
            assert!(enter(&lobby, other).is_some(), "{other}");
            taken.pop();
            assert!(enter(&lobby, same).is_some(), "a place given back is free");
        }
        let places = lock_unpoison(&lobby.0);
        assert!(places.by_address.is_empty() && places.total == 0);
    }

    #[test]
    fn all_addresses_share_the_places() {
        let lobby = Arc::new(Lobby::default());
        let addr = |n: usize| IpAddr::from((n as u32).to_be_bytes());
        let mut taken: Vec<_> = (0..PLACES).map(|n| lobby.enter(addr(n)).unwrap()).collect();
        assert!(lobby.enter(addr(PLACES)).is_none());
        taken.pop();
        assert!(lobby.enter(addr(PLACES)).is_some());
    }
}
