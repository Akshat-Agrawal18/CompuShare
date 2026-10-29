package llamacpp

import (
	"bufio"
	"context"
	"fmt"
	"os"
	"os/exec"
	"strings"

	"github.com/golang/glog"
)

// RPCTarget represents a remote node that processes a specific range of model layers.
type RPCTarget struct {
	Host       string // Localhost tunnel IP
	Port       int    // Localhost tunnel Port
	PeerID     string // Network ID (for UI mapping)
	StartLayer int
	EndLayer   int
}

// Master manages the llama-cli orchestration process.
type Master struct {
	installer  *Installer
	binaryPath string
}

// NewMaster creates a new master orchestrator instance. It uses llama-cli from
// the same pinned llama.cpp release as the providers' RPC server, because the
// RPC wire format must match on both ends.
func NewMaster(dataDir string) *Master {
	inst := NewInstaller(dataDir)
	return &Master{installer: inst, binaryPath: inst.CLIPath()}
}

// EnsureBinary installs the pinned, checksum-verified llama.cpp release if it
// is missing or fails verification.
func (m *Master) EnsureBinary(ctx context.Context) error {
	return m.installer.Install(ctx)
}

// Run executes the inference prompt distributed across the target RPC nodes.
func (m *Master) Run(ctx context.Context, modelPath, prompt string, targets []RPCTarget, tokenCallback func(string)) error {
	if err := m.EnsureBinary(ctx); err != nil {
		return err
	}

	// Build the RPC argument string (format: host:port,host:port)
	var rpcServers []string
	for _, target := range targets {
		rpcServers = append(rpcServers, fmt.Sprintf("%s:%d", target.Host, target.Port))
	}
	rpcFlag := strings.Join(rpcServers, ",")

	// Pass the prompt in a user-only temp file, not on the command line where
	// any local user can read it from the process list.
	promptFile, err := os.CreateTemp("", "compushare-prompt-*")
	if err != nil {
		return fmt.Errorf("failed to create prompt file: %w", err)
	}
	defer os.Remove(promptFile.Name())
	if err := promptFile.Chmod(0600); err != nil {
		promptFile.Close()
		return fmt.Errorf("failed to secure prompt file: %w", err)
	}
	if _, err := promptFile.WriteString(prompt); err != nil {
		promptFile.Close()
		return fmt.Errorf("failed to write prompt file: %w", err)
	}
	if err := promptFile.Close(); err != nil {
		return fmt.Errorf("failed to close prompt file: %w", err)
	}

	args := []string{
		"-m", modelPath,
		"-f", promptFile.Name(),
		"-n", "512", // Generate up to 512 tokens
		"--rpc", rpcFlag,
		// Split logic varies by llama.cpp version; traditionally it auto-distributes
		// if multiple --rpc targets are given and tensor-split / rpc usage is configured.
		// For the MVP, we let llama-cli handle the default layer split among specified targets.
		"--threads", "4",
		"--ctx-size", "2048",
	}

	// Never log the prompt: glog files are readable by other local users.
	glog.Infof("Executing distributed inference: %s (model %s, %d RPC targets)", m.binaryPath, modelPath, len(targets))
	cmd := exec.CommandContext(ctx, m.binaryPath, args...)

	// Connect stdout to read streaming tokens
	stdoutPipe, err := cmd.StdoutPipe()
	if err != nil {
		return fmt.Errorf("failed to open stdout pipe: %w", err)
	}

	cmd.Stderr = os.Stderr

	if err := cmd.Start(); err != nil {
		return fmt.Errorf("failed to start llama-cli master: %w", err)
	}

	// Read output continuously
	scanner := bufio.NewScanner(stdoutPipe)
	// Some output might not have newlines per token, so we split by spaces/words if needed,
	// but llama-cli normally flushes stdout per token or word
	scanner.Split(bufio.ScanRunes)

	var outputBuffer strings.Builder
	for scanner.Scan() {
		text := scanner.Text()
		outputBuffer.WriteString(text)

		// Send non-empty chunks back to the UI
		if tokenCallback != nil {
			tokenCallback(text)
		}
	}

	if err := scanner.Err(); err != nil {
		glog.Errorf("Error reading output state: %v", err)
	}

	// Wait for process completion
	if err := cmd.Wait(); err != nil {
		if ctx.Err() != nil {
			return ctx.Err() // Killed via context
		}
		return fmt.Errorf("master process returned error: %w", err)
	}

	return nil
}
