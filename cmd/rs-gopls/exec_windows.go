//go:build windows

package main

import (
	"syscall"
	"unsafe"
)

const (
	jobObjectExtendedLimitInformation = 9
	jobObjectLimitKillOnJobClose      = 0x2000
)

var (
	kernel32                 = syscall.NewLazyDLL("kernel32.dll")
	createJobObject          = kernel32.NewProc("CreateJobObjectW")
	setInformationJobObject  = kernel32.NewProc("SetInformationJobObject")
	assignProcessToJobObject = kernel32.NewProc("AssignProcessToJobObject")
)

// These types match the Win32 definitions on the supported 64-bit architectures.
type jobBasicLimitInformation struct {
	perProcessUserTimeLimit int64
	perJobUserTimeLimit     int64
	limitFlags              uint32
	minimumWorkingSetSize   uintptr
	maximumWorkingSetSize   uintptr
	activeProcessLimit      uint32
	affinity                uintptr
	priorityClass           uint32
	schedulingClass         uint32
}

type jobExtendedLimitInformation struct {
	basic                 jobBasicLimitInformation
	ioCounters            [6]uint64
	processMemoryLimit    uintptr
	jobMemoryLimit        uintptr
	peakProcessMemoryUsed uintptr
	peakJobMemoryUsed     uintptr
}

func execBinary(path string, args []string) (int, error) {
	attachLauncherToJob()
	return runChild(path, args)
}

func attachLauncherToJob() {
	if unsafe.Sizeof(uintptr(0)) != 8 {
		return
	}
	process, err := syscall.GetCurrentProcess()
	if err != nil {
		return
	}
	job, _, _ := createJobObject.Call(0, 0)
	if job == 0 {
		return
	}
	limits := jobExtendedLimitInformation{
		basic: jobBasicLimitInformation{limitFlags: jobObjectLimitKillOnJobClose},
	}
	configured, _, _ := setInformationJobObject.Call(job, jobObjectExtendedLimitInformation,
		uintptr(unsafe.Pointer(&limits)), unsafe.Sizeof(limits))
	if configured == 0 {
		syscall.CloseHandle(syscall.Handle(job))
		return
	}
	assigned, _, _ := assignProcessToJobObject.Call(job, uintptr(process))
	if assigned == 0 {
		syscall.CloseHandle(syscall.Handle(job))
		return
	}
	// The server inherits job membership at creation. The non-inheritable job
	// handle stays open until the launcher exits, including when it is killed.
}
