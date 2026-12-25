//! Counts the connections on which no registered user has signed in. Anyone
//! can open those without a key, so there are only so many places for them.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const PLACES: usize = 512;
/// So that one address cannot take them all.
const PLACES_PER_ADDRESS: usize = 16;

/// The places that are taken, by address.
#[derive(Default)]
pub struct Lobby(Mutex<HashMap<IpAddr, usize>>);

/// One connection's place, given back when dropped.
pub struct Place {
    lobby: Arc<Lobby>,
    address: IpAddr,
}

impl Lobby {
    pub fn enter(self: &Arc<Self>, peer: IpAddr) -> Option<Place> {
        let address = client(peer);
        let mut taken = self.lock();
        let here = taken.get(&address).copied().unwrap_or(0);
        if here >= PLACES_PER_ADDRESS || taken.values().sum::<usize>() >= PLACES {
            return None;
        }
        taken.insert(address, here + 1);
        Some(Place { lobby: Arc::clone(self), address })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut taken = self.lobby.lock();
        match taken.get_mut(&self.address) {
            Some(count) if *count > 1 => *count -= 1,
            _ => drop(taken.remove(&self.address)),
        }
    }
}

/// What one client holds: an IPv4 address, or an IPv6 /64.
fn client(address: IpAddr) -> IpAddr {
    // A socket on `[::]` sees IPv4 peers as IPv6 addresses.
    match address.to_canonical() {
        IpAddr::V6(address) => Ipv6Addr::from_bits(address.to_bits() & (!0 << 64)).into(),
        address => address,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enter(lobby: &Arc<Lobby>, address: &str) -> Option<Place> {
        lobby.enter(address.parse().unwrap())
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
        assert!(lobby.lock().is_empty());
    }

    #[test]
    fn all_addresses_share_the_places() {
        let lobby = Arc::new(Lobby::default());
        let address = |n: usize| IpAddr::from((n as u32).to_be_bytes());
        let mut taken: Vec<_> = (0..PLACES).map(|n| lobby.enter(address(n)).unwrap()).collect();
        assert!(lobby.enter(address(PLACES)).is_none());
        taken.pop();
        assert!(lobby.enter(address(PLACES)).is_some());
    }
}
