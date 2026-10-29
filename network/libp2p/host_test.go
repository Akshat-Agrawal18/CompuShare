package libp2p

import (
	"os"
	"path/filepath"
	"runtime"
	"testing"
)

func TestIdentityIsStableAndPrivate(t *testing.T) {
	dir := t.TempDir()
	k1, err := loadOrCreateIdentity(dir)
	if err != nil {
		t.Fatalf("create: %v", err)
	}
	k2, err := loadOrCreateIdentity(dir)
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	if !k1.Equals(k2) {
		t.Fatal("identity changed between runs")
	}
	if runtime.GOOS != "windows" {
		fi, err := os.Stat(filepath.Join(dir, "node.key"))
		if err != nil {
			t.Fatal(err)
		}
		if fi.Mode().Perm() != 0600 {
			t.Errorf("node.key mode = %v, want 0600", fi.Mode().Perm())
		}
	}
}

// An unreadable key must be an error, never a reason to mint a new identity.
func TestUnreadableIdentityIsNotReplaced(t *testing.T) {
	if runtime.GOOS == "windows" || os.Geteuid() == 0 {
		t.Skip("needs POSIX permissions and a non-root user")
	}
	dir := t.TempDir()
	if _, err := loadOrCreateIdentity(dir); err != nil {
		t.Fatal(err)
	}
	keyPath := filepath.Join(dir, "node.key")
	before, _ := os.ReadFile(keyPath)
	if err := os.Chmod(keyPath, 0); err != nil {
		t.Fatal(err)
	}
	defer os.Chmod(keyPath, 0600)
	if _, err := loadOrCreateIdentity(dir); err == nil {
		t.Fatal("unreadable key did not return an error")
	}
	os.Chmod(keyPath, 0600)
	after, _ := os.ReadFile(keyPath)
	if string(before) != string(after) {
		t.Fatal("unreadable key was overwritten")
	}
}
