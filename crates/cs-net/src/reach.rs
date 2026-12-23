//! Reaching nodes behind NAT.
//!
//! Most home machines cannot be dialed: their router drops unsolicited
//! traffic. This module holds the decisions that get around that, and the
//! service task carries them out:
//!
//! - *Seeds* (the bootstrap and relay peers from the invite and the config)
//!   are redialed when their connection drops, so a node started before its
//!   seed, or behind a router that forgot the connection, finds it again.
//! - A node with no public address *reserves a slot* on up to
//!   [`AUTO_RESERVATIONS`] relays (libp2p circuit relay v2), so that others
//!   can reach it there.
//! - A peer is *dialed through the relays* we know as well as directly.
//! - When a relayed connection is up, hole punching (DCUtR) tries for a
//!   direct one. Requests wait a moment for it, so they do not start on a
//!   connection that is about to be replaced; the relayed one is then closed.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use libp2p::core::transport::ListenerId;
use libp2p::multiaddr::Protocol;
use libp2p::{Multiaddr, PeerId};

/// Reservations kept on relays that were not configured explicitly.
pub(crate) const AUTO_RESERVATIONS: usize = 2;
/// Most relays one dial goes through at once.
const DIAL_RELAYS: usize = 4;
/// Longest wait before asking a relay that refused us again.
const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// How long requests to a peer stop waiting for hole punching after it did
/// not work.
const UNPUNCHABLE_FOR: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy)]
struct Reservation {
    relay: PeerId,
    active: bool,
}

#[derive(Debug, Clone, Copy)]
struct Backoff {
    until: Instant,
    failures: u32,
}

/// Reachability state.
#[derive(Debug)]
pub(crate) struct Reach {
    local: PeerId,
    seeds: HashMap<PeerId, Vec<Multiaddr>>,
    /// Relays from the config: always reserved, public or not.
    pinned: HashSet<PeerId>,
    auto: bool,
    configured_public: bool,
    nat_public: bool,
    reservations: HashMap<ListenerId, Reservation>,
    backoff: HashMap<PeerId, Backoff>,
    /// Peers reached only through a relay so far, with the time until which
    /// requests wait for a direct connection.
    punching: HashMap<PeerId, Instant>,
    /// Peers hole punching did not reach, and until when to remember that.
    unpunchable: HashMap<PeerId, Instant>,
    retry: Duration,
    redial_every: Duration,
    next_redial: Instant,
}

/// The settings of [`Reach::new`].
#[derive(Debug)]
pub(crate) struct ReachConfig<'a> {
    pub local: PeerId,
    pub bootstrap: &'a [Multiaddr],
    pub relays: &'a [Multiaddr],
    pub auto_relay: bool,
    pub configured_public: bool,
    /// First wait after a refused reservation; doubles up to ten minutes.
    pub retry: Duration,
    pub redial_every: Duration,
}

/// The peer id an address ends with, unless it goes through a relay.
fn direct_peer(a: &Multiaddr) -> Option<PeerId> {
    if is_relayed(a) {
        return None;
    }
    match a.iter().last() {
        Some(Protocol::P2p(id)) => Some(id),
        _ => None,
    }
}

/// Whether an address goes through a circuit relay.
pub(crate) fn is_relayed(a: &Multiaddr) -> bool {
    a.iter().any(|p| matches!(p, Protocol::P2pCircuit))
}

fn global_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        // Carrier-grade NAT, 100.64.0.0/10.
        || (o[0] == 100 && (64..128).contains(&o[1])))
}

fn global_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    // 2000::/3 is the global unicast space.
    (first & 0xe000) == 0x2000
}

/// Whether an address only works on the machine it names.
pub(crate) fn is_loopback(a: &Multiaddr) -> bool {
    a.iter()
        .find_map(|p| match p {
            Protocol::Ip4(ip) => Some(ip.is_loopback()),
            Protocol::Ip6(ip) => Some(ip.is_loopback()),
            _ => None,
        })
        .unwrap_or(false)
}

/// Whether an address is on the public internet (or is a DNS name).
pub(crate) fn is_global(a: &Multiaddr) -> bool {
    a.iter()
        .find_map(|p| match p {
            Protocol::Ip4(ip) => Some(global_v4(ip)),
            Protocol::Ip6(ip) => Some(global_v6(ip)),
            Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Dnsaddr(_) => {
                Some(true)
            }
            _ => None,
        })
        .unwrap_or(false)
}

/// `relay/p2p/<relay id>/p2p-circuit`: the address to listen on for a
/// reservation.
pub(crate) fn circuit_base(addr: &Multiaddr, relay: PeerId) -> Multiaddr {
    let mut out: Multiaddr = addr
        .iter()
        .filter(|p| !matches!(p, Protocol::P2p(_)))
        .collect();
    out.push(Protocol::P2p(relay));
    out.push(Protocol::P2pCircuit);
    out
}

impl Reach {
    pub(crate) fn new(c: ReachConfig<'_>) -> Self {
        let mut seeds: HashMap<PeerId, Vec<Multiaddr>> = HashMap::new();
        for a in c.bootstrap.iter().chain(c.relays) {
            if let Some(p) = direct_peer(a)
                && p != c.local
            {
                seeds.entry(p).or_default().push(a.clone());
            }
        }
        let pinned = c.relays.iter().filter_map(direct_peer).collect();
        Self {
            local: c.local,
            seeds,
            pinned,
            auto: c.auto_relay,
            configured_public: c.configured_public,
            nat_public: false,
            reservations: HashMap::new(),
            backoff: HashMap::new(),
            punching: HashMap::new(),
            unpunchable: HashMap::new(),
            retry: c.retry,
            redial_every: c.redial_every,
            next_redial: Instant::now() + c.redial_every,
        }
    }

    // ---- seeds -------------------------------------------------------------

    /// Whether `peer` is a bootstrap or relay peer.
    pub(crate) fn is_seed(&self, peer: &PeerId) -> bool {
        self.seeds.contains_key(peer)
    }

    /// A configured address of a seed.
    pub(crate) fn seed_addr(&self, peer: &PeerId) -> Option<&Multiaddr> {
        self.seeds.get(peer).and_then(|a| a.first())
    }

    /// Every seed with its addresses, when it is time to look after them
    /// again; otherwise nothing.
    pub(crate) fn seeds_due(&mut self, now: Instant) -> Vec<(PeerId, Vec<Multiaddr>)> {
        if now < self.next_redial {
            return Vec::new();
        }
        self.next_redial = now + self.redial_every;
        self.seeds.iter().map(|(p, a)| (*p, a.clone())).collect()
    }

    // ---- reservations ------------------------------------------------------

    /// Whether others can dial this node directly.
    pub(crate) fn is_public(&self) -> bool {
        self.configured_public || self.nat_public
    }

    /// What AutoNAT found.
    pub(crate) fn set_nat_public(&mut self, public: bool) {
        self.nat_public = public;
    }

    fn reserved_on(&self, relay: &PeerId) -> bool {
        self.reservations.values().any(|r| r.relay == *relay)
    }

    fn backing_off(&self, relay: &PeerId, now: Instant) -> bool {
        self.backoff.get(relay).is_some_and(|b| now < b.until)
    }

    /// Which relays to ask for a slot now. `candidates` are connected,
    /// authenticated peers that may be relays, with the address to reach
    /// each, best first.
    pub(crate) fn plan(
        &self,
        now: Instant,
        candidates: &[(PeerId, Multiaddr)],
    ) -> Vec<(PeerId, Multiaddr)> {
        let mut auto = self
            .reservations
            .values()
            .filter(|r| !self.pinned.contains(&r.relay))
            .count();
        let mut out: Vec<(PeerId, Multiaddr)> = Vec::new();
        for (relay, addr) in candidates {
            if *relay == self.local
                || self.reserved_on(relay)
                || self.backing_off(relay, now)
                || out.iter().any(|(p, _)| p == relay)
            {
                continue;
            }
            if !self.pinned.contains(relay) {
                if !self.auto || self.is_public() || auto >= AUTO_RESERVATIONS {
                    continue;
                }
                auto += 1;
            }
            out.push((*relay, addr.clone()));
        }
        out
    }

    /// Reservations no longer needed, because this node turned out to be
    /// reachable.
    pub(crate) fn surplus(&mut self) -> Vec<ListenerId> {
        if !self.is_public() {
            return Vec::new();
        }
        let ids: Vec<ListenerId> = self
            .reservations
            .iter()
            .filter(|(_, r)| !self.pinned.contains(&r.relay))
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.reservations.remove(id);
        }
        ids
    }

    /// A circuit listener was opened on `relay`.
    pub(crate) fn listening(&mut self, id: ListenerId, relay: PeerId) {
        self.reservations.insert(
            id,
            Reservation {
                relay,
                active: false,
            },
        );
    }

    /// The listener reports an address: the relay accepted. Returns the relay
    /// the first time.
    pub(crate) fn accepted(&mut self, id: ListenerId) -> Option<PeerId> {
        let r = self.reservations.get_mut(&id)?;
        if r.active {
            return None;
        }
        r.active = true;
        self.backoff.remove(&r.relay);
        Some(r.relay)
    }

    /// The listener closed: the relay refused or went away.
    pub(crate) fn closed(&mut self, id: ListenerId, now: Instant) -> Option<PeerId> {
        let r = self.reservations.remove(&id)?;
        self.refused(r.relay, now);
        Some(r.relay)
    }

    /// Wait before asking `relay` again.
    pub(crate) fn refused(&mut self, relay: PeerId, now: Instant) {
        let failures = self.backoff.get(&relay).map_or(0, |b| b.failures);
        let wait = self
            .retry
            .saturating_mul(1u32 << failures.min(10))
            .min(MAX_BACKOFF);
        self.backoff.insert(
            relay,
            Backoff {
                until: now + wait,
                failures: failures.saturating_add(1),
            },
        );
    }

    /// Relays that currently hold a slot for this node.
    pub(crate) fn active_relays(&self) -> impl Iterator<Item = PeerId> + '_ {
        self.reservations
            .values()
            .filter(|r| r.active)
            .map(|r| r.relay)
    }

    // ---- dialing -----------------------------------------------------------

    /// Addresses of `target` through each candidate relay.
    pub(crate) fn circuit_addrs(
        &self,
        target: PeerId,
        candidates: &[(PeerId, Multiaddr)],
    ) -> Vec<Multiaddr> {
        candidates
            .iter()
            .filter(|(r, _)| *r != target && *r != self.local)
            .take(DIAL_RELAYS)
            .map(|(r, a)| circuit_base(a, *r).with(Protocol::P2p(target)))
            .collect()
    }

    // ---- hole punching -----------------------------------------------------

    /// Make requests to `peer` wait up to `wait` for a direct connection.
    /// Returns false, and waits for nothing, when punching to this peer did
    /// not work recently.
    pub(crate) fn wait_for_direct(&mut self, peer: PeerId, now: Instant, wait: Duration) -> bool {
        if self.unpunchable.get(&peer).is_some_and(|t| now < *t) {
            return false;
        }
        self.punching.entry(peer).or_insert(now + wait);
        true
    }

    /// Hole punching to `peer` did not work.
    pub(crate) fn punch_failed(&mut self, peer: PeerId, now: Instant) {
        self.unpunchable.retain(|_, t| now < *t);
        self.unpunchable.insert(peer, now + UNPUNCHABLE_FOR);
    }

    /// A direct connection to `peer` exists after all.
    pub(crate) fn punched(&mut self, peer: &PeerId) {
        self.unpunchable.remove(peer);
    }

    /// Whether requests to `peer` are still waiting.
    pub(crate) fn waiting(&self, peer: &PeerId) -> bool {
        self.punching.contains_key(peer)
    }

    /// Stop waiting. Returns whether requests were waiting.
    pub(crate) fn stop_waiting(&mut self, peer: &PeerId) -> bool {
        self.punching.remove(peer).is_some()
    }

    /// Peers whose wait is over.
    pub(crate) fn expired(&mut self, now: Instant) -> Vec<PeerId> {
        let done: Vec<PeerId> = self
            .punching
            .iter()
            .filter(|(_, t)| now >= **t)
            .map(|(p, _)| *p)
            .collect();
        for p in &done {
            self.punching.remove(p);
            self.punch_failed(*p, now);
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> PeerId {
        PeerId::random()
    }

    fn addr(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    fn reach(bootstrap: &[Multiaddr], relays: &[Multiaddr], auto: bool) -> Reach {
        Reach::new(ReachConfig {
            local: peer(),
            bootstrap,
            relays,
            auto_relay: auto,
            configured_public: false,
            retry: Duration::from_secs(10),
            redial_every: Duration::from_secs(30),
        })
    }

    fn candidates(n: usize) -> Vec<(PeerId, Multiaddr)> {
        (0..n)
            .map(|i| (peer(), addr(&format!("/ip4/11.0.0.{}/tcp/4001", i + 1))))
            .collect()
    }

    #[test]
    fn a_private_node_reserves_on_two_relays() {
        let mut r = reach(&[], &[], true);
        let c = candidates(5);
        let now = Instant::now();
        let plan = r.plan(now, &c);
        assert_eq!(plan, c[..2].to_vec());
        for (relay, _) in &plan {
            r.listening(ListenerId::next(), *relay);
        }
        assert!(r.plan(now, &c).is_empty());
    }

    #[test]
    fn a_public_node_reserves_only_on_configured_relays() {
        let c = candidates(3);
        let pinned = c[2].1.clone().with(Protocol::P2p(c[2].0));
        let mut r = reach(&[], &[pinned], true);
        r.set_nat_public(true);
        assert_eq!(r.plan(Instant::now(), &c), vec![c[2].clone()]);
    }

    #[test]
    fn without_auto_relay_only_configured_relays_are_used() {
        let c = candidates(3);
        let pinned = c[1].1.clone().with(Protocol::P2p(c[1].0));
        let r = reach(&[], &[pinned], false);
        assert_eq!(r.plan(Instant::now(), &c), vec![c[1].clone()]);
    }

    #[test]
    fn becoming_public_drops_the_automatic_reservations() {
        let mut r = reach(&[], &[], true);
        let c = candidates(1);
        let id = ListenerId::next();
        r.listening(id, c[0].0);
        assert!(r.surplus().is_empty());
        r.set_nat_public(true);
        assert_eq!(r.surplus(), vec![id]);
        assert!(r.surplus().is_empty());
    }

    #[test]
    fn a_refusal_backs_off_longer_each_time() {
        let mut r = reach(&[], &[], true);
        let c = candidates(1);
        let t0 = Instant::now();
        r.refused(c[0].0, t0);
        assert!(r.plan(t0 + Duration::from_secs(9), &c).is_empty());
        assert_eq!(r.plan(t0 + Duration::from_secs(10), &c).len(), 1);
        r.refused(c[0].0, t0);
        assert!(r.plan(t0 + Duration::from_secs(19), &c).is_empty());
        assert_eq!(r.plan(t0 + Duration::from_secs(20), &c).len(), 1);
        for _ in 0..40 {
            r.refused(c[0].0, t0);
        }
        assert_eq!(r.plan(t0 + MAX_BACKOFF, &c).len(), 1);
    }

    #[test]
    fn an_accepted_reservation_is_reported_once_and_a_lost_one_retried() {
        let mut r = reach(&[], &[], true);
        let c = candidates(1);
        let id = ListenerId::next();
        r.listening(id, c[0].0);
        assert_eq!(r.active_relays().count(), 0);
        assert_eq!(r.accepted(id), Some(c[0].0));
        assert_eq!(r.accepted(id), None);
        assert_eq!(r.active_relays().collect::<Vec<_>>(), vec![c[0].0]);
        let t = Instant::now();
        assert_eq!(r.closed(id, t), Some(c[0].0));
        assert_eq!(r.active_relays().count(), 0);
        assert_eq!(r.plan(t + Duration::from_secs(10), &c).len(), 1);
    }

    #[test]
    fn circuit_addresses_skip_the_target() {
        let r = reach(&[], &[], true);
        let c = candidates(2);
        let target = c[1].0;
        let a = r.circuit_addrs(target, &c);
        assert_eq!(
            a,
            vec![addr(&format!(
                "/ip4/11.0.0.1/tcp/4001/p2p/{}/p2p-circuit/p2p/{target}",
                c[0].0
            ))]
        );
    }

    #[test]
    fn seeds_are_the_direct_bootstrap_and_relay_addresses() {
        let (a, b) = (peer(), peer());
        let boot = addr(&format!("/ip4/11.0.0.1/tcp/1/p2p/{a}"));
        let through = addr(&format!("/ip4/11.0.0.1/tcp/1/p2p/{a}/p2p-circuit/p2p/{b}"));
        let mut r = reach(&[boot.clone(), through], &[], true);
        assert!(r.is_seed(&a));
        assert!(!r.is_seed(&b));
        assert_eq!(r.seed_addr(&a), Some(&boot));
        let now = Instant::now();
        assert!(r.seeds_due(now).is_empty());
        assert_eq!(r.seeds_due(now + Duration::from_secs(31)).len(), 1);
    }

    #[test]
    fn requests_wait_for_a_direct_connection_until_the_deadline() {
        let mut r = reach(&[], &[], true);
        let p = peer();
        let t = Instant::now();
        let five = Duration::from_secs(5);
        assert!(r.wait_for_direct(p, t, five));
        assert!(r.wait_for_direct(p, t + five / 2, five));
        assert!(r.waiting(&p));
        assert!(r.expired(t).is_empty());
        assert_eq!(r.expired(t + five), vec![p]);
        assert!(!r.waiting(&p));
    }

    #[test]
    fn a_peer_that_cannot_be_punched_is_not_waited_for_again() {
        let mut r = reach(&[], &[], true);
        let p = peer();
        let t = Instant::now();
        let five = Duration::from_secs(5);
        r.punch_failed(p, t);
        assert!(!r.wait_for_direct(p, t + five, five));
        assert!(!r.waiting(&p));
        assert!(r.wait_for_direct(p, t + UNPUNCHABLE_FOR, five));
        r.stop_waiting(&p);
        r.punch_failed(p, t);
        r.punched(&p);
        assert!(r.wait_for_direct(p, t, five));
    }

    #[test]
    fn loopback_addresses_are_recognised() {
        assert!(is_loopback(&addr("/ip4/127.0.0.1/tcp/1")));
        assert!(is_loopback(&addr("/ip6/::1/udp/1/quic-v1")));
        assert!(!is_loopback(&addr("/ip4/192.168.1.2/tcp/1")));
        // A circuit address is judged by the relay's address.
        let relayed = format!("/ip4/11.0.0.1/tcp/1/p2p/{}/p2p-circuit", peer());
        assert!(!is_loopback(&addr(&relayed)));
    }

    #[test]
    fn public_addresses_are_told_apart_from_private_ones() {
        for a in [
            "/ip4/8.8.8.8/tcp/1",
            "/ip4/11.0.0.10/udp/1/quic-v1",
            "/ip6/2a00:1450::1/tcp/1",
            "/dns4/relay.example/tcp/1",
        ] {
            assert!(is_global(&addr(a)), "{a}");
        }
        for a in [
            "/ip4/192.168.1.2/tcp/1",
            "/ip4/10.0.0.1/tcp/1",
            "/ip4/172.16.0.1/tcp/1",
            "/ip4/127.0.0.1/tcp/1",
            "/ip4/100.64.0.1/tcp/1",
            "/ip4/169.254.0.1/tcp/1",
            "/ip6/fe80::1/tcp/1",
            "/ip6/fd00::1/tcp/1",
            "/ip6/::1/tcp/1",
        ] {
            assert!(!is_global(&addr(a)), "{a}");
        }
    }
}
