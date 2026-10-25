package hardware

import (
	"runtime"
	"strings"
	"testing"
)

func TestParseMeminfo(t *testing.T) {
	tests := []struct {
		name    string
		input   string
		want    uint64
		wantErr bool
	}{
		{
			name:  "typical",
			input: "MemTotal:       16303424 kB\nMemFree:         1234567 kB\nMemAvailable:    9876543 kB\n",
			want:  16303424 * 1024,
		},
		{
			name:  "MemTotal not first",
			input: "MemFree: 1 kB\nMemTotal: 2048 kB\n",
			want:  2048 * 1024,
		},
		{name: "missing", input: "MemFree: 1 kB\n", wantErr: true},
		{name: "empty", input: "", wantErr: true},
		{name: "not a number", input: "MemTotal: lots kB\n", wantErr: true},
		{name: "unexpected unit", input: "MemTotal: 16 GB\n", wantErr: true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, err := parseMeminfo(strings.NewReader(tt.input))
			if (err != nil) != tt.wantErr {
				t.Fatalf("parseMeminfo() error = %v, wantErr %v", err, tt.wantErr)
			}
			if got != tt.want {
				t.Errorf("parseMeminfo() = %d, want %d", got, tt.want)
			}
		})
	}
}

func TestBytesToGiB(t *testing.T) {
	const gib = 1 << 30
	tests := []struct {
		in   uint64
		want int
	}{
		{0, 0},
		{gib, 1},
		{gib / 2, 1}, // half rounds up
		{gib/2 - 1, 0},
		{16303424 * 1024, 16}, // typical "16 GB" Linux machine reports ~15.5 GiB
		{8 * gib * 96 / 100, 8},
		{64 * gib, 64},
	}
	for _, tt := range tests {
		if got := bytesToGiB(tt.in); got != tt.want {
			t.Errorf("bytesToGiB(%d) = %d, want %d", tt.in, got, tt.want)
		}
	}
}

func TestParseNvidiaSMI(t *testing.T) {
	tests := []struct {
		name      string
		input     string
		wantModel string
		wantVRAM  int
		wantOK    bool
	}{
		{"single GPU", "NVIDIA GeForce RTX 4090, 24564 MiB\n", "NVIDIA GeForce RTX 4090", 23, true},
		{"multi GPU uses first", "NVIDIA A100-SXM4-80GB, 81920 MiB\nNVIDIA A100-SXM4-80GB, 81920 MiB\n", "NVIDIA A100-SXM4-80GB", 80, true},
		{"windows line endings", "NVIDIA RTX A2000, 6138 MiB\r\n", "NVIDIA RTX A2000", 5, true},
		{"unparseable memory still reports GPU", "Tesla T4, [N/A]\n", "Tesla T4", 0, true},
		{"empty memory still reports GPU", "Tesla T4,\n", "Tesla T4", 0, true},
		{"empty output", "", "", 0, false},
		{"no comma", "No devices were found\n", "", 0, false},
		{"empty name", " , 1024 MiB\n", "", 0, false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			model, vram, ok := parseNvidiaSMI(tt.input)
			if model != tt.wantModel || vram != tt.wantVRAM || ok != tt.wantOK {
				t.Errorf("parseNvidiaSMI(%q) = (%q, %d, %v), want (%q, %d, %v)",
					tt.input, model, vram, ok, tt.wantModel, tt.wantVRAM, tt.wantOK)
			}
		})
	}
}

// TestDetectHardware runs real detection on the host. It checks invariants that hold on
// any machine, plus that RAM is actually detected on the operating systems we support.
func TestDetectHardware(t *testing.T) {
	hw := DetectHardware()

	if hw.GPUModel == "" {
		t.Error("GPUModel is empty; expected a model name or \"CPU-only\"")
	}
	if hw.VRAMGB < 0 || hw.RAMGB < 0 {
		t.Errorf("negative capacity: VRAM=%d RAM=%d", hw.VRAMGB, hw.RAMGB)
	}
	if !hw.HasGPU && hw.VRAMGB != 0 {
		t.Errorf("no GPU but VRAMGB=%d", hw.VRAMGB)
	}

	switch runtime.GOOS {
	case "linux", "darwin", "windows":
		if hw.RAMGB <= 0 {
			t.Errorf("RAMGB = %d on %s; expected RAM to be detected", hw.RAMGB, runtime.GOOS)
		}
	}
	t.Logf("detected: %+v", hw)
}
