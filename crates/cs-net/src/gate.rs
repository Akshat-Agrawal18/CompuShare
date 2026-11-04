//! Per-connection gate for inbound streams.
//!
//! [`Gated`] wraps a behaviour so that, until the service opens the gate for
//! a peer, every inbound stream for that behaviour's protocols is refused
//! during protocol negotiation, before the behaviour's handler (and its
//! codec) reads a single byte. In a private swarm the request protocols and
//! Kademlia are wrapped, so a peer that has not passed the membership check
//! can neither make this node buffer large request frames nor query its
//! DHT. Outbound streams are never affected.
//!
//! The service opens the gate as soon as it has verified the peer's
//! certificate, which happens before it answers the peer's auth request, so
//! a peer that has seen our `Ok` always finds the gate open.

use std::collections::{HashMap, HashSet, VecDeque};
use std::task::{Context, Poll};

use futures::future;
use libp2p::PeerId;
use libp2p::core::transport::PortUse;
use libp2p::core::upgrade::DeniedUpgrade;
use libp2p::core::{Endpoint, Multiaddr};
use libp2p::swarm::behaviour::ConnectionClosed;
use libp2p::swarm::derive_prelude::Either;
use libp2p::swarm::handler::{
    ConnectionEvent, FullyNegotiatedInbound, ListenUpgradeError, SendWrapper,
};
use libp2p::swarm::{
    ConnectionDenied, ConnectionHandler, ConnectionHandlerEvent, ConnectionId, FromSwarm,
    NetworkBehaviour, NotifyHandler, SubstreamProtocol, THandler, THandlerInEvent,
    THandlerOutEvent, ToSwarm,
};

/// Opens the gate on one connection handler.
#[derive(Debug, Clone, Copy)]
pub struct Open;

/// A behaviour whose inbound streams are refused until the peer's gate is
/// opened.
pub struct Gated<B> {
    inner: B,
    open_by_default: bool,
    open: HashSet<PeerId>,
    conns: HashMap<PeerId, Vec<ConnectionId>>,
    pending: VecDeque<(PeerId, ConnectionId)>,
}

impl<B> Gated<B> {
    /// Wrap `inner`. With `open_by_default` every gate starts open (public
    /// network).
    pub fn new(inner: B, open_by_default: bool) -> Self {
        Self {
            inner,
            open_by_default,
            open: HashSet::new(),
            conns: HashMap::new(),
            pending: VecDeque::new(),
        }
    }

    /// Open the gate for `peer` on its current and future connections.
    pub fn open(&mut self, peer: PeerId) {
        if self.open_by_default || !self.open.insert(peer) {
            return;
        }
        if let Some(cs) = self.conns.get(&peer) {
            self.pending.extend(cs.iter().map(|c| (peer, *c)));
        }
    }

    /// Close the gate for future connections of `peer` (existing ones are
    /// being disconnected by the caller).
    pub fn close(&mut self, peer: &PeerId) {
        self.open.remove(peer);
    }

    /// Whether the gate is open for `peer`.
    pub fn is_open(&self, peer: &PeerId) -> bool {
        self.open_by_default || self.open.contains(peer)
    }

    fn wrap<H>(&mut self, peer: PeerId, id: ConnectionId, inner: H) -> GatedHandler<H> {
        self.conns.entry(peer).or_default().push(id);
        GatedHandler {
            inner,
            open: self.is_open(&peer),
        }
    }
}

impl<B> std::ops::Deref for Gated<B> {
    type Target = B;
    fn deref(&self) -> &B {
        &self.inner
    }
}

impl<B> std::ops::DerefMut for Gated<B> {
    fn deref_mut(&mut self) -> &mut B {
        &mut self.inner
    }
}

impl<B: NetworkBehaviour> NetworkBehaviour for Gated<B> {
    type ConnectionHandler = GatedHandler<THandler<B>>;
    type ToSwarm = B::ToSwarm;

    fn handle_pending_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        self.inner
            .handle_pending_inbound_connection(connection_id, local_addr, remote_addr)
    }

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        let h = self.inner.handle_established_inbound_connection(
            connection_id,
            peer,
            local_addr,
            remote_addr,
        )?;
        Ok(self.wrap(peer, connection_id, h))
    }

    fn handle_pending_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        addresses: &[Multiaddr],
        effective_role: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        self.inner.handle_pending_outbound_connection(
            connection_id,
            maybe_peer,
            addresses,
            effective_role,
        )
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        role_override: Endpoint,
        port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        let h = self.inner.handle_established_outbound_connection(
            connection_id,
            peer,
            addr,
            role_override,
            port_use,
        )?;
        Ok(self.wrap(peer, connection_id, h))
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        if let FromSwarm::ConnectionClosed(ConnectionClosed {
            peer_id,
            connection_id,
            remaining_established,
            ..
        }) = &event
        {
            if let Some(cs) = self.conns.get_mut(peer_id) {
                cs.retain(|c| c != connection_id);
                if cs.is_empty() {
                    self.conns.remove(peer_id);
                }
            }
            if *remaining_established == 0 {
                self.open.remove(peer_id);
            }
        }
        self.inner.on_swarm_event(event);
    }

    fn on_connection_handler_event(
        &mut self,
        peer_id: PeerId,
        connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        self.inner
            .on_connection_handler_event(peer_id, connection_id, event);
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        if let Some((peer_id, c)) = self.pending.pop_front() {
            return Poll::Ready(ToSwarm::NotifyHandler {
                peer_id,
                handler: NotifyHandler::One(c),
                event: Either::Right(Open),
            });
        }
        self.inner.poll(cx).map(|e| e.map_in(Either::Left))
    }
}

/// Connection handler of [`Gated`].
pub struct GatedHandler<H> {
    inner: H,
    open: bool,
}

impl<H: ConnectionHandler> ConnectionHandler for GatedHandler<H> {
    type FromBehaviour = Either<H::FromBehaviour, Open>;
    type ToBehaviour = H::ToBehaviour;
    type InboundProtocol = Either<SendWrapper<H::InboundProtocol>, SendWrapper<DeniedUpgrade>>;
    type OutboundProtocol = H::OutboundProtocol;
    type InboundOpenInfo = Either<H::InboundOpenInfo, ()>;
    type OutboundOpenInfo = H::OutboundOpenInfo;

    fn listen_protocol(&self) -> SubstreamProtocol<Self::InboundProtocol, Self::InboundOpenInfo> {
        if self.open {
            self.inner
                .listen_protocol()
                .map_upgrade(|u| Either::Left(SendWrapper(u)))
                .map_info(Either::Left)
        } else {
            SubstreamProtocol::new(Either::Right(SendWrapper(DeniedUpgrade)), Either::Right(()))
        }
    }

    fn connection_keep_alive(&self) -> bool {
        self.inner.connection_keep_alive()
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<
        ConnectionHandlerEvent<Self::OutboundProtocol, Self::OutboundOpenInfo, Self::ToBehaviour>,
    > {
        self.inner.poll(cx)
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<Option<Self::ToBehaviour>> {
        self.inner.poll_close(cx)
    }

    fn on_behaviour_event(&mut self, event: Self::FromBehaviour) {
        match event {
            Either::Left(e) => self.inner.on_behaviour_event(e),
            Either::Right(Open) => self.open = true,
        }
    }

    fn on_connection_event(
        &mut self,
        event: ConnectionEvent<
            Self::InboundProtocol,
            Self::OutboundProtocol,
            Self::InboundOpenInfo,
            Self::OutboundOpenInfo,
        >,
    ) {
        match event {
            ConnectionEvent::FullyNegotiatedInbound(FullyNegotiatedInbound { protocol, info }) => {
                match (protocol, info) {
                    (future::Either::Left(protocol), Either::Left(info)) => self
                        .inner
                        .on_connection_event(ConnectionEvent::FullyNegotiatedInbound(
                            FullyNegotiatedInbound { protocol, info },
                        )),
                    (future::Either::Right(never), _) => match never {},
                    // Negotiated while open but tagged closed: cannot happen
                    // (upgrade and info are built together); drop the stream.
                    (future::Either::Left(_), Either::Right(())) => {}
                }
            }
            ConnectionEvent::ListenUpgradeError(ListenUpgradeError { info, error }) => {
                if let (Either::Left(info), Either::Left(error)) = (info, error) {
                    self.inner
                        .on_connection_event(ConnectionEvent::ListenUpgradeError(
                            ListenUpgradeError { info, error },
                        ));
                }
            }
            ConnectionEvent::FullyNegotiatedOutbound(e) => self
                .inner
                .on_connection_event(ConnectionEvent::FullyNegotiatedOutbound(e)),
            ConnectionEvent::DialUpgradeError(e) => self
                .inner
                .on_connection_event(ConnectionEvent::DialUpgradeError(e)),
            ConnectionEvent::AddressChange(e) => self
                .inner
                .on_connection_event(ConnectionEvent::AddressChange(e)),
            ConnectionEvent::LocalProtocolsChange(e) => self
                .inner
                .on_connection_event(ConnectionEvent::LocalProtocolsChange(e)),
            ConnectionEvent::RemoteProtocolsChange(e) => self
                .inner
                .on_connection_event(ConnectionEvent::RemoteProtocolsChange(e)),
            _ => {}
        }
    }
}
