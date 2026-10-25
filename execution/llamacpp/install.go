package llamacpp

import (
	"archive/tar"
	"archive/zip"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path"
	"path/filepath"
	"strings"
	"time"

	"github.com/golang/glog"
)

// ErrChecksumMismatch means a downloaded archive did not match its pinned
// SHA-256. Nothing from it is unpacked.
var ErrChecksumMismatch = errors.New("llama.cpp archive checksum mismatch")

const (
	// maxArchiveBytes caps a download so a hostile mirror cannot fill the disk.
	maxArchiveBytes = 512 << 20
	// maxExtractedBytes caps the unpacked size (zip/tar bomb guard).
	maxExtractedBytes = 2 << 30
	installRecordName = ".compushare-install.json"
)

// Installer downloads a pinned llama.cpp release, checks its SHA-256, and
// unpacks it under Root/<tag>.
type Installer struct {
	Root    string // e.g. <data-dir>/llama.cpp
	Release Release
	GOOS    string
	GOARCH  string
	Client  *http.Client
}

// NewInstaller returns an installer for PinnedRelease on this machine.
func NewInstaller(dataDir string) *Installer {
	return &Installer{
		Root:    filepath.Join(dataDir, "llama.cpp"),
		Release: PinnedRelease,
		GOOS:    hostGOOS(),
		GOARCH:  hostGOARCH(),
		Client:  &http.Client{Timeout: 10 * time.Minute},
	}
}

// Dir is where the release is (or will be) unpacked.
func (i *Installer) Dir() string { return filepath.Join(i.Root, i.Release.Tag) }

// RPCServerPath is the path of the installed RPC server executable.
func (i *Installer) RPCServerPath() string {
	return filepath.Join(i.Dir(), exeName(rpcServerName, i.GOOS))
}

// CLIPath is the path of the installed llama-cli executable.
func (i *Installer) CLIPath() string {
	return filepath.Join(i.Dir(), exeName(cliName, i.GOOS))
}

// installRecord is written next to an install. It lets a later start confirm
// the files on disk still match what came out of the verified archive.
type installRecord struct {
	Tag           string            `json:"tag"`
	Asset         string            `json:"asset"`
	ArchiveSHA256 string            `json:"archive_sha256"`
	Files         map[string]string `json:"files"` // relative path -> sha256
}

// Install makes sure the pinned release is installed and intact. It reuses an
// existing install only if every file still matches its recorded hash and the
// record matches the pinned archive; otherwise it downloads again.
func (i *Installer) Install(ctx context.Context) error {
	asset, ok := i.Release.AssetFor(i.GOOS, i.GOARCH)
	if !ok {
		return fmt.Errorf("llama.cpp %s has no pinned build for %s/%s", i.Release.Tag, i.GOOS, i.GOARCH)
	}
	if err := validSHA256(asset.SHA256); err != nil {
		return fmt.Errorf("pinned hash for %s: %w", asset.Name, err)
	}

	if err := i.Verify(); err == nil {
		glog.Infof("llama.cpp %s already installed at %s", i.Release.Tag, i.Dir())
		return nil
	} else if !errors.Is(err, os.ErrNotExist) {
		glog.Warningf("Existing llama.cpp install failed verification, reinstalling: %v", err)
	}

	if err := os.MkdirAll(i.Root, 0o755); err != nil {
		return err
	}
	archive, err := i.download(ctx, asset)
	if err != nil {
		return err
	}
	defer os.Remove(archive)

	staging, err := os.MkdirTemp(i.Root, ".staging-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(staging)

	switch asset.Format {
	case formatZip:
		err = extractZip(archive, staging)
	case formatTarGz:
		err = extractTarGz(archive, staging)
	default:
		err = fmt.Errorf("unknown archive format for %s", asset.Name)
	}
	if err != nil {
		return fmt.Errorf("unpack %s: %w", asset.Name, err)
	}

	for _, exe := range []string{exeName(rpcServerName, i.GOOS), exeName(cliName, i.GOOS)} {
		if fi, err := os.Stat(filepath.Join(staging, exe)); err != nil || !fi.Mode().IsRegular() {
			return fmt.Errorf("%s is missing from %s", exe, asset.Name)
		}
	}

	files, err := hashTree(staging)
	if err != nil {
		return err
	}
	rec := installRecord{Tag: i.Release.Tag, Asset: asset.Name, ArchiveSHA256: asset.SHA256, Files: files}
	data, err := json.MarshalIndent(rec, "", "  ")
	if err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(staging, installRecordName), data, 0o644); err != nil {
		return err
	}

	if err := os.RemoveAll(i.Dir()); err != nil {
		return err
	}
	if err := os.Rename(staging, i.Dir()); err != nil {
		return err
	}
	glog.Infof("Installed llama.cpp %s (%s, sha256 %s) to %s", i.Release.Tag, asset.Name, asset.SHA256, i.Dir())
	return nil
}

// Verify checks an existing install against its record and the pinned
// release. It returns an error wrapping os.ErrNotExist if nothing is installed.
func (i *Installer) Verify() error {
	asset, ok := i.Release.AssetFor(i.GOOS, i.GOARCH)
	if !ok {
		return fmt.Errorf("no pinned build for %s/%s", i.GOOS, i.GOARCH)
	}
	data, err := os.ReadFile(filepath.Join(i.Dir(), installRecordName))
	if err != nil {
		return err
	}
	var rec installRecord
	if err := json.Unmarshal(data, &rec); err != nil {
		return fmt.Errorf("corrupt install record: %w", err)
	}
	if rec.Tag != i.Release.Tag || rec.Asset != asset.Name || rec.ArchiveSHA256 != asset.SHA256 {
		return fmt.Errorf("install record is for %s %s, want %s %s", rec.Tag, rec.Asset, i.Release.Tag, asset.Name)
	}
	for _, exe := range []string{exeName(rpcServerName, i.GOOS), exeName(cliName, i.GOOS)} {
		if _, ok := rec.Files[exe]; !ok {
			return fmt.Errorf("install record does not list %s", exe)
		}
	}
	got, err := hashTree(i.Dir())
	if err != nil {
		return err
	}
	delete(got, installRecordName)
	if len(got) != len(rec.Files) {
		return fmt.Errorf("install has %d files, record lists %d", len(got), len(rec.Files))
	}
	for name, want := range rec.Files {
		if got[name] != want {
			return fmt.Errorf("%s does not match its recorded hash", name)
		}
	}
	return nil
}

// download fetches the asset to a temp file, hashing as it goes, and returns
// the path only if the SHA-256 matches the pin.
func (i *Installer) download(ctx context.Context, asset Asset) (string, error) {
	url := strings.TrimRight(i.Release.BaseURL, "/") + "/" + asset.Name
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return "", err
	}
	client := i.Client
	if client == nil {
		client = http.DefaultClient
	}
	glog.Infof("Downloading %s", url)
	resp, err := client.Do(req)
	if err != nil {
		return "", fmt.Errorf("download %s: %w", asset.Name, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return "", fmt.Errorf("download %s: HTTP %d", asset.Name, resp.StatusCode)
	}

	tmp, err := os.CreateTemp(i.Root, ".download-*")
	if err != nil {
		return "", err
	}
	name := tmp.Name()
	ok := false
	defer func() {
		if !ok {
			os.Remove(name)
		}
	}()

	h := sha256.New()
	n, err := io.Copy(io.MultiWriter(tmp, h), io.LimitReader(resp.Body, maxArchiveBytes+1))
	if cerr := tmp.Close(); err == nil {
		err = cerr
	}
	if err != nil {
		return "", fmt.Errorf("download %s: %w", asset.Name, err)
	}
	if n > maxArchiveBytes {
		return "", fmt.Errorf("download %s: larger than %d bytes", asset.Name, int64(maxArchiveBytes))
	}
	if got := hex.EncodeToString(h.Sum(nil)); got != asset.SHA256 {
		return "", fmt.Errorf("%w: %s has sha256 %s, want %s", ErrChecksumMismatch, asset.Name, got, asset.SHA256)
	}
	ok = true
	return name, nil
}

// entryPath cleans an archive entry name and drops the single top-level
// directory that tar releases use (llama-bNNNN/). It rejects anything that
// would land outside the install directory.
func entryPath(name string, stripPrefix string) (string, error) {
	name = strings.ReplaceAll(name, "\\", "/")
	if strings.HasPrefix(name, "/") || (len(name) > 1 && name[1] == ':') {
		return "", fmt.Errorf("absolute path %q in archive", name)
	}
	clean := path.Clean(name)
	if stripPrefix != "" {
		if clean == stripPrefix {
			return "", nil
		}
		clean = strings.TrimPrefix(clean, stripPrefix+"/")
	}
	if clean == "." || clean == "" {
		return "", nil
	}
	if clean == ".." || strings.HasPrefix(clean, "../") {
		return "", fmt.Errorf("path %q escapes the install directory", name)
	}
	return clean, nil
}

// commonTopDir returns the directory that every entry sits under, or "" if
// the archive is flat (as the Windows zips are).
func commonTopDir(names []string) string {
	top := ""
	nested := false
	for _, n := range names {
		n = strings.TrimPrefix(path.Clean(strings.ReplaceAll(n, "\\", "/")), "./")
		first, rest, _ := strings.Cut(n, "/")
		if top == "" {
			top = first
		} else if first != top {
			return ""
		}
		if rest != "" {
			nested = true
		}
	}
	if !nested {
		return ""
	}
	return top
}

func extractZip(archive, dest string) error {
	r, err := zip.OpenReader(archive)
	if err != nil {
		return err
	}
	defer r.Close()

	names := make([]string, len(r.File))
	for k, f := range r.File {
		names[k] = f.Name
	}
	strip := commonTopDir(names)

	var total int64
	for _, f := range r.File {
		rel, err := entryPath(f.Name, strip)
		if err != nil {
			return err
		}
		if rel == "" {
			continue
		}
		target := filepath.Join(dest, filepath.FromSlash(rel))
		mode := f.Mode()
		switch {
		case mode.IsDir():
			if err := os.MkdirAll(target, 0o755); err != nil {
				return err
			}
		case mode.IsRegular():
			rc, err := f.Open()
			if err != nil {
				return err
			}
			n, err := writeFile(target, rc, mode|0o600, maxExtractedBytes-total)
			rc.Close()
			if err != nil {
				return err
			}
			total += n
		default:
			// Release zips are Windows builds with plain files only.
			return fmt.Errorf("unsupported zip entry %q (%v)", f.Name, mode)
		}
	}
	return nil
}

func extractTarGz(archive, dest string) error {
	names, err := tarNames(archive)
	if err != nil {
		return err
	}
	strip := commonTopDir(names)

	f, err := os.Open(archive)
	if err != nil {
		return err
	}
	defer f.Close()
	gz, err := gzip.NewReader(f)
	if err != nil {
		return err
	}
	defer gz.Close()
	tr := tar.NewReader(gz)

	var total int64
	type link struct{ target, rel, linkname string }
	var links []link
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			return err
		}
		rel, err := entryPath(hdr.Name, strip)
		if err != nil {
			return err
		}
		if rel == "" {
			continue
		}
		target := filepath.Join(dest, filepath.FromSlash(rel))
		switch hdr.Typeflag {
		case tar.TypeDir:
			if err := os.MkdirAll(target, 0o755); err != nil {
				return err
			}
		case tar.TypeReg:
			mode := os.FileMode(hdr.Mode).Perm() | 0o600
			n, err := writeFile(target, tr, mode, maxExtractedBytes-total)
			if err != nil {
				return err
			}
			total += n
		case tar.TypeSymlink:
			// Shared-library version links, e.g. libggml.so -> libggml.so.0.
			// Only a link to a sibling inside the install is allowed.
			ln := hdr.Linkname
			if ln == "" || strings.ContainsAny(ln, `/\`) || ln == "." || ln == ".." {
				return fmt.Errorf("symlink %q -> %q is not a plain sibling link", hdr.Name, ln)
			}
			links = append(links, link{target: target, rel: rel, linkname: ln})
		default:
			return fmt.Errorf("unsupported tar entry %q (type %c)", hdr.Name, hdr.Typeflag)
		}
	}
	// Create links last so none can redirect a later file write, then check
	// each one ends at a regular file (links may chain: .so -> .so.0 -> .so.0.26).
	for _, l := range links {
		if err := os.MkdirAll(filepath.Dir(l.target), 0o755); err != nil {
			return err
		}
		if err := os.Symlink(l.linkname, l.target); err != nil {
			return err
		}
	}
	for _, l := range links {
		fi, err := os.Stat(l.target)
		if err != nil || !fi.Mode().IsRegular() {
			return fmt.Errorf("symlink %s -> %s does not lead to a file in the archive", l.rel, l.linkname)
		}
	}
	return nil
}

func tarNames(archive string) ([]string, error) {
	f, err := os.Open(archive)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	gz, err := gzip.NewReader(f)
	if err != nil {
		return nil, err
	}
	defer gz.Close()
	tr := tar.NewReader(gz)
	var names []string
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			return names, nil
		}
		if err != nil {
			return nil, err
		}
		names = append(names, hdr.Name)
	}
}

// writeFile creates target (failing if it already exists, so a duplicate
// entry or a planted link cannot be written through) and copies at most limit
// bytes into it.
func writeFile(target string, r io.Reader, mode os.FileMode, limit int64) (int64, error) {
	if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
		return 0, err
	}
	out, err := os.OpenFile(target, os.O_CREATE|os.O_EXCL|os.O_WRONLY, mode)
	if err != nil {
		return 0, err
	}
	n, err := io.Copy(out, io.LimitReader(r, limit+1))
	if cerr := out.Close(); err == nil {
		err = cerr
	}
	if err != nil {
		return n, err
	}
	if n > limit {
		return n, fmt.Errorf("archive unpacks to more than %d bytes", int64(maxExtractedBytes))
	}
	return n, nil
}

// hashTree returns the SHA-256 of every regular file under root, keyed by
// slash-separated relative path. Symlinks are recorded by their target
// ("link:<target>") so a swapped link is noticed too.
func hashTree(root string) (map[string]string, error) {
	out := make(map[string]string)
	err := filepath.WalkDir(root, func(p string, d os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if p == root || d.IsDir() {
			return nil
		}
		rel, err := filepath.Rel(root, p)
		if err != nil {
			return err
		}
		rel = filepath.ToSlash(rel)
		if d.Type()&os.ModeSymlink != 0 {
			t, err := os.Readlink(p)
			if err != nil {
				return err
			}
			out[rel] = "link:" + t
			return nil
		}
		if !d.Type().IsRegular() {
			return fmt.Errorf("unexpected file type at %s", rel)
		}
		sum, err := fileSHA256(p)
		if err != nil {
			return err
		}
		out[rel] = sum
		return nil
	})
	return out, err
}

func fileSHA256(p string) (string, error) {
	f, err := os.Open(p)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

func validSHA256(s string) error {
	if len(s) != 64 {
		return fmt.Errorf("want 64 hex characters, got %d", len(s))
	}
	if _, err := hex.DecodeString(s); err != nil {
		return err
	}
	if strings.ToLower(s) != s {
		return errors.New("must be lowercase hex")
	}
	return nil
}
