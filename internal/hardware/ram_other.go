//go:build !linux && !darwin && !windows

package hardware

import (
	"fmt"
	"runtime"
)

func totalRAMBytes() (uint64, error) {
	return 0, fmt.Errorf("RAM detection not supported on %s", runtime.GOOS)
}
