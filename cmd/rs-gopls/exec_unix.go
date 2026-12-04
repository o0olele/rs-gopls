//go:build unix

package main

import (
	"os"
	"syscall"
)

func execBinary(path string, args []string) (int, error) {
	return 0, syscall.Exec(path, append([]string{path}, args...), os.Environ())
}
