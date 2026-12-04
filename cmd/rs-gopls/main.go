package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"runtime/debug"
	"strings"
	"time"
)

const defaultReleaseBaseURL = "https://github.com/o0olele/rs-gopls/releases/download"

// A release uses a canonical version with an optional SemVer prerelease.
// Go pseudo-versions also fit much of that syntax, but have no release asset.
var (
	releaseTagPattern = regexp.MustCompile(`^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$`)
	pseudoTagPattern  = regexp.MustCompile(`^v[0-9]+\.(?:0\.0-|[0-9]+\.[0-9]+-(?:[^+]*\.)?0\.)[0-9]{14}-[0-9A-Za-z]+(?:\+incompatible)?$`)
	numericIdentifier = regexp.MustCompile(`^[0-9]+$`)
)

type releaseTarget struct {
	triple     string
	extension  string
	executable string
}

var releaseTargets = map[string]releaseTarget{
	"linux/amd64":   {"x86_64-unknown-linux-gnu", ".tar.gz", "rs-gopls"},
	"linux/arm64":   {"aarch64-unknown-linux-gnu", ".tar.gz", "rs-gopls"},
	"darwin/arm64":  {"aarch64-apple-darwin", ".tar.gz", "rs-gopls"},
	"windows/amd64": {"x86_64-pc-windows-msvc", ".zip", "rs-gopls.exe"},
	"windows/arm64": {"aarch64-pc-windows-msvc", ".zip", "rs-gopls.exe"},
}

func releaseTargetFor(goos, goarch string) (releaseTarget, error) {
	if target, ok := releaseTargets[goos+"/"+goarch]; ok {
		return target, nil
	}
	if goos == "darwin" && goarch == "amd64" {
		return releaseTarget{}, errors.New("no prebuilt release for darwin/amd64; macOS archives require Apple Silicon (ARM64). Build from a checkout with 'cargo install --locked --path .' and set RS_GOPLS_BIN to the installed executable")
	}
	return releaseTarget{}, fmt.Errorf("no release for %s/%s; set RS_GOPLS_BIN to a local rs-gopls executable", goos, goarch)
}

func main() {
	code, err := run(os.Args[1:], os.Stdout, os.Stderr)
	if err != nil {
		fmt.Fprintf(os.Stderr, "rs-gopls launcher: %v\n", err)
	}
	os.Exit(code)
}

func run(args []string, stdout, stderr io.Writer) (int, error) {
	downloadOnly := os.Getenv("RS_GOPLS_DOWNLOAD_ONLY") == "1"
	if override := os.Getenv("RS_GOPLS_BIN"); override != "" {
		binary, err := localBinary(override)
		if err != nil {
			return 1, err
		}
		return launch(binary, args, downloadOnly, stderr)
	}

	var builtVersion string
	if build, ok := debug.ReadBuildInfo(); ok {
		builtVersion = build.Main.Version
	}
	version, err := releaseVersion(os.Getenv("RS_GOPLS_VERSION"), builtVersion)
	if err != nil {
		return 1, err
	}
	if !downloadOnly && len(args) > 0 && args[0] == "version" {
		if err := printVersion(stdout, version, args[1:]); err != nil {
			return 1, err
		}
		return 0, nil
	}

	target, err := releaseTargetFor(runtime.GOOS, runtime.GOARCH)
	if err != nil {
		return 1, err
	}
	cacheDir := os.Getenv("RS_GOPLS_CACHE_DIR")
	if cacheDir == "" {
		userCacheDir, err := os.UserCacheDir()
		if err != nil {
			return 1, fmt.Errorf("locate user cache directory (or set RS_GOPLS_CACHE_DIR): %w", err)
		}
		cacheDir = filepath.Join(userCacheDir, "rs-gopls")
	}
	baseURL := os.Getenv("RS_GOPLS_RELEASE_BASE_URL")
	if baseURL == "" {
		baseURL = defaultReleaseBaseURL
	}
	client := &http.Client{Timeout: 2 * time.Minute}
	binary, err := ensureBinary(context.Background(), client, baseURL, os.Getenv("GITHUB_TOKEN"), cacheDir, version, target)
	if err != nil {
		return 1, err
	}
	return launch(binary, args, downloadOnly, stderr)
}

func releaseVersion(override, builtVersion string) (string, error) {
	version := builtVersion
	if override != "" {
		version = override
	}
	match := releaseTagPattern.FindStringSubmatch(version)
	if match != nil && !pseudoTagPattern.MatchString(version) {
		valid := true
		for _, part := range strings.Split(match[4], ".") {
			if len(part) > 1 && part[0] == '0' && numericIdentifier.MatchString(part) {
				valid = false
				break
			}
		}
		if valid {
			return version, nil
		}
	}
	return "", fmt.Errorf("version %q does not identify a release tag; install with @latest or @vX.Y.Z, set RS_GOPLS_VERSION to a release tag, or set RS_GOPLS_BIN to a local executable", version)
}

func printVersion(stdout io.Writer, version string, flags []string) error {
	version = strings.TrimPrefix(version, "v")
	switch {
	case len(flags) == 0:
		_, err := fmt.Fprintf(stdout, "rs-gopls %s\n", version)
		return err
	case len(flags) == 1 && flags[0] == "-json":
		return json.NewEncoder(stdout).Encode(map[string]map[string]string{
			"Main": {"Path": "rs-gopls", "Version": version},
		})
	default:
		return errors.New("usage: rs-gopls version [-json]")
	}
}

func localBinary(override string) (string, error) {
	path, err := filepath.Abs(override)
	if err != nil {
		return "", fmt.Errorf("resolve RS_GOPLS_BIN: %w", err)
	}
	info, err := os.Stat(path)
	if err != nil {
		return "", fmt.Errorf("read RS_GOPLS_BIN: %w", err)
	}
	if !info.Mode().IsRegular() {
		return "", errors.New("RS_GOPLS_BIN must refer to a regular executable file")
	}
	if self, err := os.Executable(); err == nil {
		if selfInfo, err := os.Stat(self); err == nil && os.SameFile(selfInfo, info) {
			return "", errors.New("RS_GOPLS_BIN points to the launcher itself; specify the server executable")
		}
	}
	return path, nil
}

func launch(binary string, args []string, downloadOnly bool, stderr io.Writer) (int, error) {
	if downloadOnly {
		if _, err := fmt.Fprintln(stderr, binary); err != nil {
			return 1, err
		}
		return 0, nil
	}
	code, err := execBinary(binary, args)
	if err != nil {
		return 1, fmt.Errorf("start rs-gopls: %w", err)
	}
	return code, nil
}
