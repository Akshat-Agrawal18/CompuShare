package llamacpp

import (
	"context"
	"fmt"
	"net"
	"os"
	"os/exec"
	"time"

	"github.com/golang/glog"
)

// Sidecar manages the llama.cpp RPC server subprocess.
type Sidecar struct {
	installer  *Installer
	binaryPath string
	port       int
	cmd        *exec.Cmd
	cancelFunc context.CancelFunc
}

// NewSidecar creates a new Sidecar instance.
func NewSidecar(dataDir string) *Sidecar {
	inst := NewInstaller(dataDir)
	return &Sidecar{
		installer:  inst,
		binaryPath: inst.RPCServerPath(),
	}
}

// FindFreePort finds an available TCP port on localhost.
func FindFreePort() (int, error) {
	addr, err := net.ResolveTCPAddr("tcp", "127.0.0.1:0")
	if err != nil {
		return 0, err
	}
	l, err := net.ListenTCP("tcp", addr)
	if err != nil {
		return 0, err
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port, nil
}

// Install downloads the pinned llama.cpp release if needed and verifies its
// SHA-256 before anything from it is unpacked or run.
func (s *Sidecar) Install(ctx context.Context) error {
	return s.installer.Install(ctx)
}

// Start spawns the RPC server subprocess, bound to 127.0.0.1 only. It refuses
// to run a binary that does not match the verified install.
func (s *Sidecar) Start(ctx context.Context) error {
	if err := s.installer.Verify(); err != nil {
		return fmt.Errorf("llama.cpp is not installed or failed verification: %w", err)
	}
	port, err := FindFreePort()
	if err != nil {
		return fmt.Errorf("failed to find free port: %w", err)
	}
	s.port = port

	ctx, cancel := context.WithCancel(ctx)
	s.cancelFunc = cancel

	go s.monitorLoop(ctx)

	return nil
}

// monitorLoop keeps the sidecar running and restarts it if it crashes.
func (s *Sidecar) monitorLoop(ctx context.Context) {
	for {
		select {
		case <-ctx.Done():
			return
		default:
		}

		glog.Infof("Starting llama.cpp RPC server on 127.0.0.1:%d...", s.port)
		s.cmd = exec.CommandContext(ctx, s.binaryPath, "--host", "127.0.0.1", "--port", fmt.Sprintf("%d", s.port))

		s.cmd.Stdout = os.Stdout
		s.cmd.Stderr = os.Stderr

		if err := s.cmd.Start(); err != nil {
			glog.Errorf("Failed to start llama.cpp RPC server: %v", err)
			time.Sleep(5 * time.Second)
			continue
		}

		err := s.cmd.Wait()
		if err != nil {
			if ctx.Err() != nil {
				// Context cancelled, expected termination
				return
			}
			glog.Errorf("llama.cpp RPC server exited with error: %v", err)
		} else {
			glog.Infof("llama.cpp RPC server exited cleanly")
		}

		// Prevent tight restart loop
		time.Sleep(2 * time.Second)
	}
}

// Stop gracefully kills the subprocess and cleans up.
func (s *Sidecar) Stop() {
	if s.cancelFunc != nil {
		s.cancelFunc()
	}
	if s.cmd != nil && s.cmd.Process != nil {
		// Try to send SIGTERM nicely if possible, else it is killed by Context
		s.cmd.Process.Kill()
	}
}

// GetPort returns the port the sidecar is listening on.
func (s *Sidecar) GetPort() int {
	return s.port
}
