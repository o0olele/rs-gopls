package main

import (
	"archive/tar"
	"archive/zip"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

const (
	maxChecksumSize   = 64 << 10
	maxArchiveSize    = 128 << 20
	maxExecutableSize = 128 << 20
	maxExpandedTar    = 256 << 20
)

func ensureBinary(ctx context.Context, client *http.Client, baseURL, token, cacheDir, version string, target releaseTarget) (string, error) {
	versionDir, err := filepath.Abs(filepath.Join(cacheDir, version))
	if err != nil {
		return "", fmt.Errorf("resolve cache directory: %w", err)
	}
	targetDir := filepath.Join(versionDir, target.triple)
	executable := filepath.Join(targetDir, target.executable)
	exists, err := cachedBinary(executable)
	if err != nil {
		return "", err
	}
	if exists {
		return executable, nil
	}

	base, err := url.Parse(baseURL)
	if err != nil || (base.Scheme != "https" && base.Scheme != "http") || base.Hostname() == "" ||
		base.User != nil || base.ForceQuery || base.RawQuery != "" || base.Fragment != "" {
		return "", errors.New("RS_GOPLS_RELEASE_BASE_URL must be an HTTP(S) base URL without credentials, a query, or a fragment")
	}
	client = releaseClient(client)
	stem := "rs-gopls-" + target.triple + "-" + version
	asset := stem + target.extension
	expected, err := fetchChecksum(ctx, client, base.JoinPath(version, "SHA256SUMS"), token, asset)
	if err != nil {
		return "", err
	}
	if err := os.MkdirAll(versionDir, 0700); err != nil {
		return "", fmt.Errorf("create cache directory: %w", err)
	}
	archive, err := os.CreateTemp(versionDir, ".download-*")
	if err != nil {
		return "", fmt.Errorf("stage release archive: %w", err)
	}
	defer os.Remove(archive.Name())
	defer archive.Close()
	size, err := fetchArchive(ctx, client, base.JoinPath(version, asset), token, archive, expected)
	if err != nil {
		return "", err
	}

	// Publish the directory with its executable already inside. A competing
	// process cannot replace the populated directory, even on Unix.
	stage, err := os.MkdirTemp(versionDir, "."+target.triple+"-*")
	if err != nil {
		return "", fmt.Errorf("stage release executable: %w", err)
	}
	defer os.Remove(stage)
	stagedBinary := filepath.Join(stage, target.executable)
	defer os.Remove(stagedBinary)
	if err := extractExecutable(archive, size, target.extension, stem+"/"+target.executable, stagedBinary); err != nil {
		return "", fmt.Errorf("extract %s: %w", asset, err)
	}
	if err := os.Rename(stage, targetDir); err != nil {
		if exists, _ := cachedBinary(executable); exists {
			return executable, nil
		}
		return "", fmt.Errorf("publish release executable in cache: %w", err)
	}
	return executable, nil
}

func cachedBinary(executable string) (bool, error) {
	info, err := os.Lstat(executable)
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, fmt.Errorf("check cached executable: %w", err)
	}
	if !info.Mode().IsRegular() || info.Size() == 0 ||
		(runtime.GOOS != "windows" && info.Mode().Perm()&0100 == 0) {
		return false, fmt.Errorf("invalid cached executable %q; remove it and retry", executable)
	}
	return true, nil
}

func releaseClient(client *http.Client) *http.Client {
	configured := *client
	configured.CheckRedirect = func(req *http.Request, via []*http.Request) error {
		// net/http may otherwise retain credentials on redirects to subdomains.
		for _, prior := range via {
			if !githubAuthOrigin(req.URL) || !githubAuthOrigin(prior.URL) ||
				!strings.EqualFold(req.URL.Hostname(), prior.URL.Hostname()) {
				req.Header.Del("Authorization")
				break
			}
		}
		if client.CheckRedirect != nil {
			return client.CheckRedirect(req, via)
		}
		if len(via) >= 10 {
			return errors.New("stopped after 10 redirects")
		}
		return nil
	}
	return &configured
}

func githubAuthOrigin(endpoint *url.URL) bool {
	return endpoint.Scheme == "https" && (endpoint.Port() == "" || endpoint.Port() == "443") &&
		(strings.EqualFold(endpoint.Hostname(), "github.com") || strings.EqualFold(endpoint.Hostname(), "api.github.com"))
}

func getReleaseAsset(ctx context.Context, client *http.Client, endpoint *url.URL, token string) (io.ReadCloser, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint.String(), nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Accept-Encoding", "identity")
	if token != "" && githubAuthOrigin(endpoint) {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	response, err := client.Do(req)
	if err != nil {
		// A redirected asset URL may contain short-lived access credentials.
		var requestError *url.Error
		if errors.As(err, &requestError) {
			return nil, requestError.Err
		}
		return nil, err
	}
	if response.StatusCode != http.StatusOK {
		response.Body.Close()
		return nil, fmt.Errorf("HTTP %s", response.Status)
	}
	return response.Body, nil
}

func fetchChecksum(ctx context.Context, client *http.Client, endpoint *url.URL, token, asset string) ([sha256.Size]byte, error) {
	var checksum [sha256.Size]byte
	body, err := getReleaseAsset(ctx, client, endpoint, token)
	if err != nil {
		return checksum, fmt.Errorf("download SHA256SUMS: %w", err)
	}
	defer body.Close()
	data, err := io.ReadAll(io.LimitReader(body, maxChecksumSize+1))
	if err != nil {
		return checksum, fmt.Errorf("read SHA256SUMS: %w", err)
	}
	if len(data) > maxChecksumSize {
		return checksum, errors.New("SHA256SUMS exceeds size limit")
	}

	found := false
	for _, line := range strings.Split(string(data), "\n") {
		digest, filename, ok := strings.Cut(strings.TrimSuffix(line, "\r"), "  ")
		if !ok || filename != asset {
			continue
		}
		if found {
			return checksum, fmt.Errorf("SHA256SUMS has duplicate entries for %s", asset)
		}
		if len(digest) != hex.EncodedLen(sha256.Size) {
			return checksum, fmt.Errorf("invalid SHA256 for %s in SHA256SUMS", asset)
		}
		if _, err := hex.Decode(checksum[:], []byte(digest)); err != nil {
			return checksum, fmt.Errorf("invalid SHA256 for %s in SHA256SUMS: %w", asset, err)
		}
		found = true
	}
	if !found {
		return checksum, fmt.Errorf("SHA256SUMS has no entry for %s", asset)
	}
	return checksum, nil
}

func fetchArchive(ctx context.Context, client *http.Client, endpoint *url.URL, token string, archive *os.File, expected [sha256.Size]byte) (int64, error) {
	body, err := getReleaseAsset(ctx, client, endpoint, token)
	if err != nil {
		return 0, fmt.Errorf("download release archive: %w", err)
	}
	defer body.Close()
	hash := sha256.New()
	size, err := io.Copy(io.MultiWriter(archive, hash), io.LimitReader(body, maxArchiveSize+1))
	if err != nil {
		return 0, fmt.Errorf("save release archive: %w", err)
	}
	if size > maxArchiveSize {
		return 0, errors.New("release archive exceeds size limit")
	}
	if !bytes.Equal(hash.Sum(nil), expected[:]) {
		return 0, errors.New("release archive SHA256 mismatch")
	}
	return size, nil
}

func extractExecutable(archive *os.File, size int64, extension, member, destination string) error {
	file, err := os.OpenFile(destination, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0600)
	if err != nil {
		return err
	}
	defer file.Close()

	switch extension {
	case ".tar.gz":
		// Read from the start without moving the download writer's file offset.
		err = extractTar(io.NewSectionReader(archive, 0, size), member, file)
	case ".zip":
		err = extractZip(archive, size, member, file)
	default:
		err = fmt.Errorf("unsupported release archive format %q", extension)
	}
	if err != nil {
		return err
	}
	if err := file.Chmod(0755); err != nil {
		return err
	}
	if err := file.Sync(); err != nil {
		return err
	}
	return file.Close()
}

func extractTar(stream io.Reader, member string, destination io.Writer) error {
	decompressed, err := gzip.NewReader(stream)
	if err != nil {
		return err
	}
	defer decompressed.Close()
	expanded := &io.LimitedReader{R: decompressed, N: maxExpandedTar + 1}
	contents := tar.NewReader(expanded)
	found := false
	for {
		file, err := contents.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return err
		}
		if file.Name != member {
			continue
		}
		if found {
			return fmt.Errorf("duplicate executable member %q", member)
		}
		if file.Typeflag != tar.TypeReg || file.Size <= 0 || file.Size > maxExecutableSize {
			return fmt.Errorf("invalid executable member %q", member)
		}
		if _, err := io.Copy(destination, contents); err != nil {
			return err
		}
		found = true
	}
	if _, err := io.Copy(io.Discard, expanded); err != nil {
		return err
	}
	if expanded.N == 0 {
		return errors.New("expanded release archive exceeds size limit")
	}
	if !found {
		return fmt.Errorf("missing executable member %q", member)
	}
	return nil
}

func extractZip(archive io.ReaderAt, size int64, member string, destination io.Writer) error {
	contents, err := zip.NewReader(archive, size)
	if err != nil {
		return err
	}
	var executable *zip.File
	for _, file := range contents.File {
		if file.Name != member {
			continue
		}
		if executable != nil {
			return fmt.Errorf("duplicate executable member %q", member)
		}
		executable = file
	}
	if executable == nil {
		return fmt.Errorf("missing executable member %q", member)
	}
	if !executable.Mode().IsRegular() || executable.UncompressedSize64 == 0 ||
		executable.UncompressedSize64 > maxExecutableSize {
		return fmt.Errorf("invalid executable member %q", member)
	}
	reader, err := executable.Open()
	if err != nil {
		return err
	}
	defer reader.Close()
	_, err = io.Copy(destination, reader)
	return err
}
