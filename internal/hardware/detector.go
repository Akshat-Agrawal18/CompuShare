// Package hardware detects the compute resources (RAM, GPU, VRAM) of the local machine.
package hardware

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"os/exec"
	"strconv"
	"strings"

	"github.com/compushare/compushare/internal/config"
	"github.com/golang/glog"
)

const bytesPerGiB = 1 << 30

// DetectHardware interrogates the system for AI capabilities (RAM, GPU, VRAM).
func DetectHardware() config.HardwareInfo {
	hw := config.HardwareInfo{
		RAMGB: getSystemRAMGB(),
	}

	// 1. Try NVIDIA GPU via nvidia-smi
	if gpuModel, vramGB, cudaVer, ok := detectNvidiaGPU(); ok {
		hw.GPUModel = gpuModel
		if cudaVer != "" {
			hw.GPUModel += " (CUDA " + cudaVer + ")"
		}
		hw.VRAMGB = vramGB
		hw.HasGPU = true
		return hw
	}

	// 2. Try AMD ROCm
	if gpuModel, vramGB, ok := detectROCm(); ok {
		hw.GPUModel = gpuModel + " (ROCm)"
		hw.VRAMGB = vramGB
		hw.HasGPU = true
		return hw
	}

	// 3. Try DirectML as fallback (AMD/Intel GPUs on Windows; always false elsewhere)
	if detectDirectML() {
		hw.GPUModel = "DirectML Compatible"
		hw.VRAMGB = hw.RAMGB / 4 // Conservative estimate, user should manually configure if needed
		hw.HasGPU = true
		return hw
	}

	// 4. CPU-only fallback
	hw.GPUModel = "CPU-only"
	hw.VRAMGB = 0
	return hw
}

// getSystemRAMGB returns total system RAM in whole GiB, or 0 if it cannot be determined.
// Reporting 0 rather than a guess keeps the node from advertising capacity it may not have.
func getSystemRAMGB() int {
	total, err := totalRAMBytes()
	if err != nil {
		glog.Warningf("Could not detect system RAM: %v", err)
		return 0
	}
	return bytesToGiB(total)
}

// bytesToGiB converts a byte count to GiB, rounded to the nearest whole GiB.
// Rounding (rather than truncating) matters because the OS reports slightly less than
// the installed amount: an 8 GB machine typically shows about 7.7 GiB.
func bytesToGiB(b uint64) int {
	return int((b + bytesPerGiB/2) / bytesPerGiB)
}

// parseMeminfo extracts MemTotal, in bytes, from Linux /proc/meminfo content.
func parseMeminfo(r io.Reader) (uint64, error) {
	sc := bufio.NewScanner(r)
	for sc.Scan() {
		fields := strings.Fields(sc.Text())
		if len(fields) < 2 || fields[0] != "MemTotal:" {
			continue
		}
		kb, err := strconv.ParseUint(fields[1], 10, 64)
		if err != nil {
			return 0, fmt.Errorf("invalid MemTotal value %q: %w", fields[1], err)
		}
		unit := "kB"
		if len(fields) >= 3 {
			unit = fields[2]
		}
		if unit != "kB" {
			return 0, fmt.Errorf("unexpected MemTotal unit %q", unit)
		}
		return kb * 1024, nil
	}
	if err := sc.Err(); err != nil {
		return 0, err
	}
	return 0, errors.New("MemTotal not found")
}

// detectNvidiaGPU uses nvidia-smi to detect an NVIDIA GPU and its driver version.
func detectNvidiaGPU() (model string, vramGB int, driverVer string, ok bool) {
	out, err := exec.Command("nvidia-smi", "--query-gpu=name,memory.total", "--format=csv,noheader").Output()
	if err != nil {
		return "", 0, "", false
	}

	if verOut, err := exec.Command("nvidia-smi", "--query-gpu=driver_version", "--format=csv,noheader").Output(); err == nil {
		driverVer = firstLine(string(verOut))
	}

	model, vramGB, ok = parseNvidiaSMI(string(out))
	return model, vramGB, driverVer, ok
}

// parseNvidiaSMI parses `nvidia-smi --query-gpu=name,memory.total --format=csv,noheader`
// output, for example "NVIDIA GeForce RTX 4090, 24564 MiB". Only the first GPU is used.
// ok is true when a GPU name was found, even if its memory could not be parsed.
func parseNvidiaSMI(out string) (model string, vramGB int, ok bool) {
	parts := strings.SplitN(firstLine(out), ",", 2)
	if len(parts) != 2 {
		return "", 0, false
	}

	model = strings.TrimSpace(parts[0])
	if model == "" {
		return "", 0, false
	}

	memFields := strings.Fields(parts[1])
	if len(memFields) < 1 {
		return model, 0, true
	}
	mib, err := strconv.Atoi(memFields[0])
	if err != nil {
		return model, 0, true
	}
	return model, mib / 1024, true
}

func firstLine(s string) string {
	s = strings.TrimSpace(s)
	if i := strings.IndexAny(s, "\r\n"); i >= 0 {
		s = s[:i]
	}
	return strings.TrimSpace(s)
}

func detectROCm() (model string, vramGB int, ok bool) {
	out, err := exec.Command("rocm-smi", "--showproductname").Output()
	if err != nil {
		return "", 0, false
	}
	// Very simple heuristic for ROCm parsing
	line := strings.TrimSpace(string(out))
	if strings.Contains(line, "Card") || strings.Contains(line, "AMD") {
		return "AMD ROCm Supported Device", 8, true // naive assumption
	}
	return "", 0, false
}
