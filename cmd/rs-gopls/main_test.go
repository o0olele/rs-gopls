package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func TestReleaseVersion(t *testing.T) {
	tests := []struct {
		name     string
		override string
		built    string
		want     string
	}{
		{name: "release from build info", built: "v0.2.3", want: "v0.2.3"},
		{name: "prerelease", built: "v1.2.3-rc.1", want: "v1.2.3-rc.1"},
		{name: "override developer build", override: "v0.2.3", built: "(devel)", want: "v0.2.3"},
		{name: "override tagged build", override: "v0.2.4", built: "v0.2.3", want: "v0.2.4"},
		{name: "missing build info"},
		{name: "developer build", built: "(devel)"},
		{name: "first pseudo-version", built: "v0.0.0-20261204010203-abcdef123456"},
		{name: "pseudo-version after a release", built: "v0.2.3-0.20261204010203-abcdef123456"},
		{name: "pseudo-version after a prerelease", built: "v0.2.3-rc.1.0.20261204010203-abcdef123456"},
		{name: "malformed tag", override: "../v0.2.3", built: "v0.2.3"},
		{name: "leading zero in core", built: "v01.2.3"},
		{name: "leading zero in prerelease", built: "v1.2.3-rc.01"},
		{name: "build suffix unsupported", built: "v1.2.3+build.1"},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			got, err := releaseVersion(test.override, test.built)
			if got != test.want || (err == nil) != (test.want != "") {
				t.Fatalf("releaseVersion(%q, %q) = %q, %v; want %q", test.override, test.built, got, err, test.want)
			}
			if err != nil {
				for _, hint := range []string{"@latest", "@vX.Y.Z", "RS_GOPLS_VERSION", "RS_GOPLS_BIN"} {
					if !strings.Contains(err.Error(), hint) {
						t.Errorf("error %q is missing %q", err, hint)
					}
				}
			}
		})
	}
}

func TestReleaseTargetFor(t *testing.T) {
	tests := []struct {
		goos   string
		goarch string
		want   releaseTarget
	}{
		{"linux", "amd64", releaseTarget{"x86_64-unknown-linux-gnu", ".tar.gz", "rs-gopls"}},
		{"linux", "arm64", releaseTarget{"aarch64-unknown-linux-gnu", ".tar.gz", "rs-gopls"}},
		{"darwin", "arm64", releaseTarget{"aarch64-apple-darwin", ".tar.gz", "rs-gopls"}},
		{"windows", "amd64", releaseTarget{"x86_64-pc-windows-msvc", ".zip", "rs-gopls.exe"}},
		{"windows", "arm64", releaseTarget{"aarch64-pc-windows-msvc", ".zip", "rs-gopls.exe"}},
	}
	if len(releaseTargets) != len(tests) {
		t.Fatalf("got %d prebuilt platforms, want %d", len(releaseTargets), len(tests))
	}
	for _, test := range tests {
		t.Run(test.goos+"/"+test.goarch, func(t *testing.T) {
			got, err := releaseTargetFor(test.goos, test.goarch)
			if err != nil || got != test.want {
				t.Fatalf("got %+v, %v; want %+v", got, err, test.want)
			}
		})
	}

	got, err := releaseTargetFor("darwin", "amd64")
	if err == nil || got != (releaseTarget{}) {
		t.Fatalf("Intel macOS resolved to %+v, %v; want an unsupported-platform error", got, err)
	}
	for _, hint := range []string{"darwin/amd64", "Apple Silicon", "cargo install --locked --path .", "RS_GOPLS_BIN"} {
		if !strings.Contains(err.Error(), hint) {
			t.Errorf("error %q is missing %q", err, hint)
		}
	}
}

func TestVersionProbeWorksOffline(t *testing.T) {
	t.Setenv("RS_GOPLS_BIN", "")
	t.Setenv("RS_GOPLS_VERSION", "v0.2.3-rc.1")
	t.Setenv("RS_GOPLS_DOWNLOAD_ONLY", "")
	t.Setenv("RS_GOPLS_RELEASE_BASE_URL", ":invalid-url:")
	t.Setenv("RS_GOPLS_CACHE_DIR", filepath.Join(t.TempDir(), "unused"))

	var stdout, stderr bytes.Buffer
	code, err := run([]string{"version", "-json"}, &stdout, &stderr)
	if code != 0 || err != nil || stderr.Len() != 0 {
		t.Fatalf("version probe returned %d, %v; stderr: %q", code, err, &stderr)
	}
	var version struct {
		Main struct {
			Path    string
			Version string
		}
	}
	if err := json.Unmarshal(stdout.Bytes(), &version); err != nil {
		t.Fatal(err)
	}
	if version.Main.Path != "rs-gopls" || version.Main.Version != "0.2.3-rc.1" {
		t.Fatalf("incorrect version probe output: %q", &stdout)
	}
	stdout.Reset()
	code, err = run([]string{"version"}, &stdout, &stderr)
	if code != 0 || err != nil || stdout.String() != "rs-gopls 0.2.3-rc.1\n" {
		t.Fatalf("version returned %d, %v; stdout: %q", code, err, &stdout)
	}
	stdout.Reset()
	code, err = run([]string{"version", "-unknown"}, &stdout, &stderr)
	if code != 1 || err == nil || stdout.Len() != 0 {
		t.Fatalf("invalid version command returned %d, %v; stdout: %q", code, err, &stdout)
	}
	if _, err := os.Stat(os.Getenv("RS_GOPLS_CACHE_DIR")); !os.IsNotExist(err) {
		t.Fatalf("version probe touched the cache directory: %v", err)
	}
}

func TestDownloadOnlyWithLocalOverride(t *testing.T) {
	t.Setenv("RS_GOPLS_VERSION", "invalid")
	t.Setenv("RS_GOPLS_DOWNLOAD_ONLY", "1")
	t.Setenv("RS_GOPLS_RELEASE_BASE_URL", ":invalid-url:")

	path := filepath.Join(t.TempDir(), "local-rs-gopls")
	if err := os.WriteFile(path, []byte("local binary"), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("RS_GOPLS_BIN", path)

	var stdout, stderr bytes.Buffer
	code, err := run([]string{"version", "-json"}, &stdout, &stderr)
	if code != 0 || err != nil || stdout.Len() != 0 || stderr.String() != path+"\n" {
		t.Fatalf("download-only returned %d, %v; stdout: %q, stderr: %q", code, err, &stdout, &stderr)
	}
}

func TestDownloadOnlyWithWarmCache(t *testing.T) {
	target, ok := releaseTargets[runtime.GOOS+"/"+runtime.GOARCH]
	if !ok {
		t.Skip("no release for this platform")
	}
	cacheDir := t.TempDir()
	version := "v0.2.3"
	cacheTarget := filepath.Join(cacheDir, version, target.triple)
	if err := os.MkdirAll(cacheTarget, 0o700); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(cacheTarget, target.executable)
	if err := os.WriteFile(path, []byte("cached binary"), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("RS_GOPLS_BIN", "")
	t.Setenv("RS_GOPLS_VERSION", version)
	t.Setenv("RS_GOPLS_DOWNLOAD_ONLY", "1")
	t.Setenv("RS_GOPLS_CACHE_DIR", cacheDir)
	t.Setenv("RS_GOPLS_RELEASE_BASE_URL", ":invalid-url:")

	var stdout, stderr bytes.Buffer
	code, err := run(nil, &stdout, &stderr)
	if code != 0 || err != nil || stdout.Len() != 0 || stderr.String() != path+"\n" {
		t.Fatalf("cached download-only returned %d, %v; stdout: %q, stderr: %q", code, err, &stdout, &stderr)
	}
}
