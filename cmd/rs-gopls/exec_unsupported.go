//go:build !unix && !windows

package main

func execBinary(path string, args []string) (int, error) {
	return runChild(path, args)
}
