//go:build windows

package hardware

import (
	"os"
	"path/filepath"

	"golang.org/x/sys/windows"
)

// detectDirectML checks for DirectML availability on Windows.
func detectDirectML() bool {
	sysDir, err := windows.GetSystemDirectory()
	if err != nil {
		return false
	}
	_, err = os.Stat(filepath.Join(sysDir, "DirectML.dll"))
	return err == nil
}
