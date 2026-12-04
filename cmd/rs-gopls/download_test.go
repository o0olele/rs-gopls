package main

import (
	"archive/tar"
	"archive/zip"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

const testReleaseTag = "v1.2.3"

var testLinuxTarget = releaseTarget{
	triple: "x86_64-unknown-linux-gnu", extension: ".tar.gz", executable: "rs-gopls",
}

func TestDownloadReleaseArchives(t *testing.T) {
	targets := []releaseTarget{
		testLinuxTarget,
		{triple: "x86_64-pc-windows-msvc", extension: ".zip", executable: "rs-gopls.exe"},
	}
	for _, target := range targets {
		t.Run(target.extension, func(t *testing.T) {
			cache := t.TempDir()
			program := []byte("test executable")
			asset, archive := makeReleaseArchive(t, target, program)
			var requests atomic.Int32
			server := releaseFixtureServer(t, asset, archive, archive, func() {
				requests.Add(1)
			})

			path, err := ensureBinary(context.Background(), server.Client(), server.URL, "unused-on-mirror", cache, testReleaseTag, target)
			if err != nil {
				t.Fatal(err)
			}
			expected := filepath.Join(cache, testReleaseTag, target.triple, target.executable)
			if path != expected {
				t.Fatalf("cached path = %q; want %q", path, expected)
			}
			saved, err := os.ReadFile(path)
			if err != nil || !bytes.Equal(saved, program) {
				t.Fatalf("cached executable: %q, %v", saved, err)
			}
			info, err := os.Stat(path)
			if err != nil {
				t.Fatal(err)
			}
			if runtime.GOOS != "windows" && info.Mode().Perm()&0100 == 0 {
				t.Fatalf("cached executable mode = %s", info.Mode())
			}

			server.Close()
			cached, err := ensureBinary(context.Background(), server.Client(), server.URL, "", cache, testReleaseTag, target)
			if err != nil || cached != path || requests.Load() != 1 {
				t.Fatalf("cache hit returned %q, %v; checksum requests = %d", cached, err, requests.Load())
			}
		})
	}
}

func TestDownloadRejectsTamperedArchive(t *testing.T) {
	cache := t.TempDir()
	asset, archive := makeReleaseArchive(t, testLinuxTarget, []byte("test executable"))
	tampered := bytes.Clone(archive)
	tampered[len(tampered)-1] ^= 1
	server := releaseFixtureServer(t, asset, archive, tampered, nil)
	_, err := ensureBinary(context.Background(), server.Client(), server.URL, "", cache, testReleaseTag, testLinuxTarget)
	if err == nil || !strings.Contains(err.Error(), "SHA256 mismatch") {
		t.Fatalf("tampered download error = %v", err)
	}
	files, err := os.ReadDir(filepath.Join(cache, testReleaseTag))
	if err != nil || len(files) != 0 {
		t.Fatalf("failed download left cache entries: %v, %v", files, err)
	}
}

func TestDownloadRejectsAmbiguousChecksum(t *testing.T) {
	asset, archive := makeReleaseArchive(t, testLinuxTarget, []byte("test executable"))
	checksum := fmt.Sprintf("%x  %s\n", sha256.Sum256(archive), asset)
	var archiveRequests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasSuffix(r.URL.Path, "/SHA256SUMS") {
			io.WriteString(w, checksum+checksum)
			return
		}
		archiveRequests.Add(1)
		w.Write(archive)
	}))
	t.Cleanup(server.Close)
	_, err := ensureBinary(context.Background(), server.Client(), server.URL, "", t.TempDir(), testReleaseTag, testLinuxTarget)
	if err == nil || !strings.Contains(err.Error(), "duplicate entries") || archiveRequests.Load() != 0 {
		t.Fatalf("duplicate checksum error = %v; archive requests = %d", err, archiveRequests.Load())
	}
}

func TestConcurrentReleaseCachePublication(t *testing.T) {
	const workers = 8
	cache := t.TempDir()
	program := []byte("concurrently downloaded executable")
	asset, archive := makeReleaseArchive(t, testLinuxTarget, program)
	barrier := make(chan struct{})
	var pending atomic.Int32
	server := releaseFixtureServer(t, asset, archive, archive, func() {
		if pending.Add(1) == workers {
			close(barrier)
		}
		select {
		case <-barrier:
		case <-time.After(15 * time.Second):
		}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	type result struct {
		path string
		err  error
	}
	results := make(chan result, workers)
	for i := 0; i < workers; i++ {
		go func() {
			path, err := ensureBinary(ctx, server.Client(), server.URL, "", cache, testReleaseTag, testLinuxTarget)
			results <- result{path, err}
		}()
	}
	expected := filepath.Join(cache, testReleaseTag, testLinuxTarget.triple, testLinuxTarget.executable)
	for i := 0; i < workers; i++ {
		result := <-results
		if result.err != nil || result.path != expected {
			t.Errorf("concurrent cache result = %q, %v", result.path, result.err)
		}
	}
	if pending.Load() != workers {
		t.Fatalf("parallel checksum requests = %d; want %d", pending.Load(), workers)
	}
	saved, err := os.ReadFile(expected)
	if err != nil || !bytes.Equal(saved, program) {
		t.Fatalf("published executable: %q, %v", saved, err)
	}
	entries, err := os.ReadDir(filepath.Join(cache, testReleaseTag))
	if err != nil || len(entries) != 1 || entries[0].Name() != testLinuxTarget.triple {
		t.Fatalf("cache contains temporary entries: %v, %v", entries, err)
	}
}

func TestReleaseCredentialsStayOnOfficialOrigin(t *testing.T) {
	tests := []struct {
		name      string
		locations []string
		wantAuth  []bool
	}{
		{
			name: "same origin",
			locations: []string{
				"https://github.com/initial",
				"https://github.com/same-origin",
			},
			wantAuth: []bool{true, true},
		},
		{
			name: "subdomain then same origin",
			locations: []string{
				"https://github.com/initial",
				"https://assets.github.com/subdomain",
				"https://github.com/returned",
			},
			wantAuth: []bool{true, false, false},
		},
		{
			name: "cross origin from API",
			locations: []string{
				"https://api.github.com/initial",
				"https://github.com/redirected",
			},
			wantAuth: []bool{true, false},
		},
		{
			name: "mirror", locations: []string{"https://mirror.github.com/initial"},
			wantAuth: []bool{false},
		},
		{
			name: "insecure scheme", locations: []string{"http://github.com/initial"},
			wantAuth: []bool{false},
		},
		{
			name: "nonstandard port", locations: []string{"https://github.com:8443/initial"},
			wantAuth: []bool{false},
		},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			visits := 0
			client := releaseClient(&http.Client{Transport: testReleaseTransport(func(req *http.Request) (*http.Response, error) {
				if visits >= len(test.locations) {
					return nil, errors.New("unexpected extra request")
				}
				if req.URL.String() != test.locations[visits] {
					t.Errorf("visit %d has unexpected URL %s", visits, req.URL)
				}
				auth := req.Header.Get("Authorization")
				if (test.wantAuth[visits] && auth != "Bearer test-token") || (!test.wantAuth[visits] && auth != "") {
					t.Errorf("visit %d authentication does not match expectation", visits)
				}
				visits++
				response := &http.Response{
					StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(strings.NewReader("")),
					Request: req,
				}
				if visits < len(test.locations) {
					response.StatusCode = http.StatusFound
					response.Header.Set("Location", test.locations[visits])
				}
				return response, nil
			})})
			endpoint, err := url.Parse(test.locations[0])
			if err != nil {
				t.Fatal(err)
			}
			body, err := getReleaseAsset(context.Background(), client, endpoint, "test-token")
			if err != nil {
				t.Fatal(err)
			}
			body.Close()
			if visits != len(test.locations) {
				t.Fatalf("redirect visits = %d; want %d", visits, len(test.locations))
			}
		})
	}
}

type testReleaseTransport func(*http.Request) (*http.Response, error)

func (transport testReleaseTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	return transport(req)
}

func releaseFixtureServer(t *testing.T, asset string, expected, served []byte, onChecksum func()) *httptest.Server {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "" {
			t.Error("authorization received by release mirror")
		}
		switch r.URL.Path {
		case "/" + testReleaseTag + "/SHA256SUMS":
			if onChecksum != nil {
				onChecksum()
			}
			fmt.Fprintf(w, "%x  %s\r\n", sha256.Sum256(expected), asset)
		case "/" + testReleaseTag + "/" + asset:
			w.Write(served)
		default:
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(server.Close)
	return server
}

func makeReleaseArchive(t *testing.T, target releaseTarget, program []byte) (string, []byte) {
	t.Helper()
	stem := "rs-gopls-" + target.triple + "-" + testReleaseTag
	member := stem + "/" + target.executable
	var data bytes.Buffer
	switch target.extension {
	case ".tar.gz":
		compressed := gzip.NewWriter(&data)
		writer := tar.NewWriter(compressed)
		if err := writer.WriteHeader(&tar.Header{Name: member, Mode: 0755, Size: int64(len(program))}); err != nil {
			t.Fatal(err)
		}
		if _, err := writer.Write(program); err != nil {
			t.Fatal(err)
		}
		if err := writer.Close(); err != nil {
			t.Fatal(err)
		}
		if err := compressed.Close(); err != nil {
			t.Fatal(err)
		}
	case ".zip":
		writer := zip.NewWriter(&data)
		file, err := writer.Create(member)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := file.Write(program); err != nil {
			t.Fatal(err)
		}
		if err := writer.Close(); err != nil {
			t.Fatal(err)
		}
	default:
		t.Fatalf("unexpected archive extension %q", target.extension)
	}
	return stem + target.extension, data.Bytes()
}
