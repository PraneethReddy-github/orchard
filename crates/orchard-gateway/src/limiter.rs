//! Per-address bookkeeping: open connections and failed attempts.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
/// Forgotten addresses are dropped once the table grows past this.
const TABLE: usize = 1024;

#[derive(Default)]
struct State {
    open: usize,
    connections: HashMap<IpAddr, usize>,
    failures: HashMap<IpAddr, (Instant, u32)>,
}

pub struct Addresses {
    max_open: usize,
    max_per_address: usize,
    max_failures: u32,
    state: Mutex<State>,
}

/// Frees its place when dropped.
pub struct Slot {
    addresses: Arc<Addresses>,
    ip: IpAddr,
}

/// A whole IPv6 network counts as one address, because a host can pick any address in it.
fn key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (!0u128 << 64))),
        v4 => v4,
    }
}

impl Addresses {
    pub fn new(max_open: usize, max_per_address: usize, max_failures: u32) -> Arc<Self> {
        Arc::new(Self {
            max_open,
            max_per_address,
            max_failures,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn admit(self: &Arc<Self>, ip: IpAddr) -> Option<Slot> {
        let ip = key(ip);
        let mut state = self.state();
        let mine = state.connections.get(&ip).copied().unwrap_or(0);
        if state.open >= self.max_open || mine >= self.max_per_address {
            return None;
        }
        state.open += 1;
        state.connections.insert(ip, mine + 1);
        Some(Slot {
            addresses: self.clone(),
            ip,
        })
    }

    pub fn blocked(&self, ip: IpAddr) -> bool {
        let state = self.state();
        state
            .failures
            .get(&key(ip))
            .is_some_and(|&(since, count)| count >= self.max_failures && since.elapsed() < WINDOW)
    }

    pub fn fail(&self, ip: IpAddr) {
        let mut state = self.state();
        if state.failures.len() >= TABLE {
            state
                .failures
                .retain(|_, (since, _)| since.elapsed() < WINDOW);
        }
        let entry = state.failures.entry(key(ip)).or_insert((Instant::now(), 0));
        if entry.0.elapsed() >= WINDOW {
            *entry = (Instant::now(), 0);
        }
        entry.1 += 1;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut state = self.addresses.state();
        state.open -= 1;
        if let Some(count) = state.connections.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                state.connections.remove(&self.ip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_connections_and_failures() {
        let addresses = Addresses::new(3, 2, 2);
        let a: IpAddr = [10, 0, 0, 1].into();
        let b: IpAddr = [10, 0, 0, 2].into();
        let first = addresses.admit(a);
        let _second = addresses.admit(a);
        assert!(addresses.admit(a).is_none());
        let _third = addresses.admit(b);
        assert!(_third.is_some());
        assert!(addresses.admit(b).is_none());
        drop(first);
        let _again = addresses.admit(a);
        assert!(_again.is_some());
        addresses.fail(a);
        assert!(!addresses.blocked(a));
        addresses.fail(a);
        assert!(addresses.blocked(a));
        assert!(!addresses.blocked(b));
    }
}
