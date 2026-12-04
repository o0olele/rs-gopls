//go:build windows

package main

import (
	"bufio"
	"context"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"
	"unsafe"
)

func TestWindowsKillingLauncherTerminatesChild(t *testing.T) {
	if unsafe.Sizeof(uintptr(0)) != 8 {
		t.Skip("release targets use the 64-bit Windows Job Object layout")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	cmd := execBinaryHelperCommand(t, ctx, "wait")
	stdin, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	defer stdin.Close()
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() {
		cmd.Process.Kill()
		cmd.Wait()
	}()
	pidLine := make(chan string, 1)
	go func() {
		line, _ := bufio.NewReader(stdout).ReadString('\n')
		pidLine <- strings.TrimSpace(line)
	}()
	var line string
	select {
	case line = <-pidLine:
	case <-ctx.Done():
		t.Fatal("timed out waiting for the child to start")
	}
	pid, err := strconv.ParseUint(line, 10, 32)
	if err != nil || pid == 0 {
		t.Fatalf("invalid child pid: %q", line)
	}
	child, err := syscall.OpenProcess(syscall.SYNCHRONIZE|syscall.PROCESS_TERMINATE, false, uint32(pid))
	if err != nil {
		t.Fatal(err)
	}
	defer syscall.CloseHandle(child)
	defer syscall.TerminateProcess(child, 1)
	if err := cmd.Process.Kill(); err != nil {
		t.Fatal(err)
	}
	// Keep the input pipe open so only Job Object cleanup can stop the child.
	state, err := syscall.WaitForSingleObject(child, 5000)
	if err != nil || state != syscall.WAIT_OBJECT_0 {
		t.Fatalf("child survived launcher termination: state=%#x, error=%v", state, err)
	}
}
