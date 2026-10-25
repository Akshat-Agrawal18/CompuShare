//go:build !windows

package hardware

// detectDirectML always reports false: DirectML is Windows-only.
func detectDirectML() bool { return false }
