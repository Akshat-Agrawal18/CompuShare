// Package discovery handles peer discovery and capability advertisement
// using GossipSub pub/sub messaging.
package discovery

import (
	"context"
	"encoding/json"
	"sync"
	"time"

	"github.com/compushare/compushare/internal/config"
	cshost "github.com/compushare/compushare/network/libp2p"
	"github.com/golang/glog"
	"github.com/libp2p/go-libp2p-pubsub"
	"github.com/libp2p/go-libp2p/core/peer"
)

// CapabilityTopic is the GossipSub topic for capability advertisement
const CapabilityTopic = "compushare:providers"

// CapabilityManifest represents a node's advertised capabilities
type CapabilityManifest struct {
	PeerID        string `json:"peer_id"`
	Timestamp     int64  `json:"timestamp"`
	GPUModel      string `json:"gpu_model"`
	VRAMGB        int    `json:"vram_gb"`
	RAMGB         int    `json:"ram_gb"`
	BandwidthMbps int    `json:"bandwidth_mbps"`
	Region        string `json:"region"`
	IsProvider    bool   `json:"is_provider"`
	RPCPort       int    `json:"rpc_port"`
}

// Limits on what the store accepts from the network, so peers flooding
// GossipSub with fresh identities cannot exhaust memory.
const (
	maxStoredProviders  = 5000
	maxManifestBytes    = 16 << 10
	maxManifestFieldLen = 128
	providerMaxAge      = 5 * time.Minute
)

// CapabilityStore stores and manages discovered provider capabilities.
// It is safe for concurrent use: the GossipSub goroutine writes while the
// orchestrator reads.
type CapabilityStore struct {
	mu         sync.RWMutex
	providers  map[peer.ID]*CapabilityManifest
	timestamps map[peer.ID]time.Time
}

// NewCapabilityStore creates a new capability store
func NewCapabilityStore() *CapabilityStore {
	return &CapabilityStore{
		providers:  make(map[peer.ID]*CapabilityManifest),
		timestamps: make(map[peer.ID]time.Time),
	}
}

// GetProviders returns all known providers
// It returns copies, so callers cannot race with later updates.
func (cs *CapabilityStore) GetProviders() []*CapabilityManifest {
	cs.mu.RLock()
	defer cs.mu.RUnlock()
	providers := make([]*CapabilityManifest, 0, len(cs.providers))
	for _, cap := range cs.providers {
		cp := *cap
		providers = append(providers, &cp)
	}
	return providers
}

// UpdateProvider updates or adds a provider's capabilities. New providers are
// dropped once the store is full, after evicting stale entries.
func (cs *CapabilityStore) UpdateProvider(peerID peer.ID, cap *CapabilityManifest) {
	cs.mu.Lock()
	defer cs.mu.Unlock()
	if _, known := cs.providers[peerID]; !known && len(cs.providers) >= maxStoredProviders {
		cs.cleanupLocked(providerMaxAge)
		if len(cs.providers) >= maxStoredProviders {
			return
		}
	}
	cp := *cap
	cs.providers[peerID] = &cp
	cs.timestamps[peerID] = time.Now()
}

// RemoveProvider removes a provider from the store
func (cs *CapabilityStore) RemoveProvider(peerID peer.ID) {
	cs.mu.Lock()
	defer cs.mu.Unlock()
	delete(cs.providers, peerID)
	delete(cs.timestamps, peerID)
}

// CleanupStaleProviders removes providers that haven't advertised recently
func (cs *CapabilityStore) CleanupStaleProviders(maxAge time.Duration) {
	cs.mu.Lock()
	defer cs.mu.Unlock()
	cs.cleanupLocked(maxAge)
}

func (cs *CapabilityStore) cleanupLocked(maxAge time.Duration) {
	now := time.Now()
	for peerID, ts := range cs.timestamps {
		if now.Sub(ts) > maxAge {
			delete(cs.providers, peerID)
			delete(cs.timestamps, peerID)
		}
	}
}

// FindProvidersForTask finds providers that meet resource requirements
func (cs *CapabilityStore) FindProvidersForTask(minVRAM, minRAM, count int) []*CapabilityManifest {
	cs.mu.RLock()
	defer cs.mu.RUnlock()
	var candidates []*CapabilityManifest
	for _, cap := range cs.providers {
		if !cap.IsProvider {
			continue
		}
		if cap.VRAMGB >= minVRAM && cap.RAMGB >= minRAM {
			cp := *cap
			candidates = append(candidates, &cp)
		}
	}
	if len(candidates) > count {
		candidates = candidates[:count]
	}
	return candidates
}

// StartCapabilityAdvertisement starts publishing and subscribing to capability manifests.
// rpcPortFetcher is a callback to get the dynamically assigned RPC port (returns 0 if not a provider).
func StartCapabilityAdvertisement(ctx context.Context, host *cshost.Host, hardware config.HardwareInfo, store *CapabilityStore, rpcPortFetcher func() int) error {
	// Create GossipSub instance
	ps, err := pubsub.NewGossipSub(ctx, host.Underlying())
	if err != nil {
		return err
	}

	topic, err := ps.Join(CapabilityTopic)
	if err != nil {
		return err
	}

	// Build this node's manifest
	manifest := &CapabilityManifest{
		PeerID:        host.PeerID().String(),
		Timestamp:     time.Now().Unix(),
		GPUModel:      hardware.GPUModel,
		VRAMGB:        hardware.VRAMGB,
		RAMGB:         hardware.RAMGB,
		BandwidthMbps: 100,
		Region:        "unknown",
		IsProvider:    hardware.HasGPU || hardware.RAMGB >= 8,
	}

	// Publish our capabilities periodically
	go publishCapabilities(ctx, topic, manifest, rpcPortFetcher)

	// Subscribe to capability updates from others
	return subscribeCapabilities(ctx, topic, store)
}

func publishCapabilities(ctx context.Context, topic *pubsub.Topic, manifest *CapabilityManifest, getPort func() int) {
	// Publish immediately on start, then every 60 seconds
	publish := func() {
		manifest.Timestamp = time.Now().Unix()
		if getPort != nil {
			manifest.RPCPort = getPort()
		}
		data, err := json.Marshal(manifest)
		if err != nil {
			glog.Errorf("Failed to marshal capability manifest: %v", err)
			return
		}
		if err := topic.Publish(ctx, data); err != nil {
			glog.V(4).Infof("Failed to publish capability: %v", err)
		}
	}

	publish()
	ticker := time.NewTicker(60 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			publish()
		}
	}
}

func subscribeCapabilities(ctx context.Context, topic *pubsub.Topic, store *CapabilityStore) error {
	sub, err := topic.Subscribe()
	if err != nil {
		return err
	}

	go func() {
		ticker := time.NewTicker(time.Minute)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				store.CleanupStaleProviders(providerMaxAge)
			}
		}
	}()

	go func() {
		for {
			msg, err := sub.Next(ctx)
			if err != nil {
				if ctx.Err() != nil {
					return // context cancelled
				}
				glog.Errorf("Subscription error: %v", err)
				continue
			}
			handleCapabilityMessage(msg, store)
		}
	}()

	return nil
}

func handleCapabilityMessage(msg *pubsub.Message, store *CapabilityStore) {
	if len(msg.Data) > maxManifestBytes {
		return
	}
	var manifest CapabilityManifest
	if err := json.Unmarshal(msg.Data, &manifest); err != nil {
		glog.V(4).Infof("Failed to unmarshal capability manifest: %v", err)
		return
	}

	peerID, err := peer.Decode(manifest.PeerID)
	if err != nil {
		glog.V(4).Infof("Failed to decode peer ID %s: %v", manifest.PeerID, err)
		return
	}

	// The signed author must match the claimed peer ID (prevents spoofing).
	// GetFrom is the author, verified by GossipSub's default StrictSign
	// policy; ReceivedFrom is only the neighbour that relayed the message, so
	// checking it dropped every manifest that travelled more than one hop.
	if msg.GetFrom() != peerID {
		glog.V(4).Infof("Capability manifest peer ID mismatch: claimed=%s, author=%s",
			manifest.PeerID, msg.GetFrom())
		return
	}
	if len(manifest.GPUModel) > maxManifestFieldLen || len(manifest.Region) > maxManifestFieldLen {
		return
	}

	// Sanity-check hardware claims to reject fraudulent manifests
	const maxReasonableVRAMGB = 10000 // no single machine has > 10TB VRAM
	const maxReasonableRAMGB = 100000 // no single machine has > 100TB RAM
	if manifest.VRAMGB < 0 || manifest.VRAMGB > maxReasonableVRAMGB {
		glog.V(4).Infof("Rejecting manifest from %s: implausible VRAM=%dGB", peerID, manifest.VRAMGB)
		return
	}
	if manifest.RAMGB < 0 || manifest.RAMGB > maxReasonableRAMGB {
		glog.V(4).Infof("Rejecting manifest from %s: implausible RAM=%dGB", peerID, manifest.RAMGB)
		return
	}
	if manifest.BandwidthMbps < 0 {
		manifest.BandwidthMbps = 0
	}

	store.UpdateProvider(peerID, &manifest)
	glog.V(4).Infof("Updated capability for peer %s: GPU=%s VRAM=%dGB RAM=%dGB",
		peerID.String()[:12]+"...", manifest.GPUModel, manifest.VRAMGB, manifest.RAMGB)
}
