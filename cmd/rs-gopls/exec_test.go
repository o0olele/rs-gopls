//go:build unix || windows

package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestExecBinaryStreamsAndExit(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	argument := `argument with "quotes" and spaces`
	cmd := execBinaryHelperCommand(t, ctx, "echo", argument)
	cmd.Env = append(os.Environ(), "RS_GOPLS_EXEC_TEST_ENV=inherited value")
	cmd.Dir = t.TempDir()
	cmd.Stdin = strings.NewReader("header\r\n\r\n\x00body\n")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	var exitErr *exec.ExitError
	if err := cmd.Run(); !errors.As(err, &exitErr) || exitErr.ExitCode() != 37 {
		t.Fatalf("run launcher: %v, stderr: %q", err, stderr.String())
	}
	if stdout.String() != "header\r\n\r\n\x00body\n" {
		t.Fatalf("stdout = %q; binary stdin should pass through exactly", &stdout)
	}
	lines := strings.Split(strings.TrimSuffix(stderr.String(), "\n"), "\n")
	if len(lines) != 4 || lines[0] != argument || lines[1] != "inherited value" {
		t.Fatalf("stderr = %q; want the argument, environment, working directory and pid", &stderr)
	}
	actualDir, actualErr := os.Stat(lines[2])
	expectedDir, expectedErr := os.Stat(cmd.Dir)
	if actualErr != nil || expectedErr != nil || !os.SameFile(actualDir, expectedDir) {
		t.Fatalf("working directory = %q, want %q", lines[2], cmd.Dir)
	}
	childPID, err := strconv.Atoi(lines[3])
	if err != nil || childPID <= 0 {
		t.Fatalf("invalid child pid: %q", lines[3])
	}
	if runtime.GOOS != "windows" && childPID != cmd.Process.Pid {
		t.Fatalf("Unix exec changed pid from %d to %d", cmd.Process.Pid, childPID)
	}
}

func TestLaunchReportsExecutionFailure(t *testing.T) {
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "invalid-rs-gopls.exe")
	if err := os.WriteFile(path, []byte("invalid executable"), 0o700); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, self, execHelperRun, "--", "launcher", path)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	var exitErr *exec.ExitError
	if err := cmd.Run(); !errors.As(err, &exitErr) || exitErr.ExitCode() != 1 ||
		!strings.Contains(stderr.String(), "start rs-gopls") || stdout.Len() != 0 {
		t.Fatalf("invalid executable returned %v; stdout: %q, stderr: %q", err, &stdout, &stderr)
	}
}

const execHelperRun = "-test.run=^TestExecBinaryHelper$"

func execBinaryHelperCommand(t *testing.T, ctx context.Context, role string, args ...string) *exec.Cmd {
	t.Helper()
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	childArgs := append([]string{execHelperRun, "--", "launcher", self, execHelperRun, "--", role}, args...)
	return exec.CommandContext(ctx, self, childArgs...)
}

func TestExecBinaryHelper(t *testing.T) {
	if len(os.Args) < 4 || os.Args[2] != "--" {
		return
	}
	switch os.Args[3] {
	case "launcher":
		code, err := launch(os.Args[4], os.Args[5:], false, os.Stderr)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
		}
		os.Exit(code)
	case "echo":
		cwd, err := os.Getwd()
		if err != nil {
			t.Fatal(err)
		}
		if _, err := io.Copy(os.Stdout, os.Stdin); err != nil {
			t.Fatal(err)
		}
		fmt.Fprintln(os.Stderr, os.Args[4])
		fmt.Fprintln(os.Stderr, os.Getenv("RS_GOPLS_EXEC_TEST_ENV"))
		fmt.Fprintln(os.Stderr, cwd)
		fmt.Fprintln(os.Stderr, os.Getpid())
		os.Exit(37)
	case "wait":
		fmt.Fprintln(os.Stdout, os.Getpid())
		if _, err := io.Copy(io.Discard, os.Stdin); err != nil {
			t.Fatal(err)
		}
		os.Exit(0)
	default:
		t.Fatalf("unknown subprocess mode %q", os.Args[3])
	}
}
