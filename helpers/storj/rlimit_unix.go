//go:build unix

package main

import "syscall"

// raiseFileLimit lifts the soft open-file limit to the hard limit (BE-9):
// a native Storj upload opens about 110 connections per 64 MiB segment.
func raiseFileLimit() error {
	var lim syscall.Rlimit
	if err := syscall.Getrlimit(syscall.RLIMIT_NOFILE, &lim); err != nil {
		return err
	}
	if lim.Cur >= lim.Max {
		return nil
	}
	want := lim
	want.Cur = want.Max
	if err := syscall.Setrlimit(syscall.RLIMIT_NOFILE, &want); err == nil {
		return nil
	}
	// macOS refuses values above kern.maxfilesperproc when the hard limit is
	// "unlimited"; OPEN_MAX (10240) is always accepted.
	const openMax = 10240
	if lim.Cur >= openMax {
		return nil
	}
	want = lim
	want.Cur = openMax
	if want.Cur > want.Max {
		want.Cur = want.Max
	}
	return syscall.Setrlimit(syscall.RLIMIT_NOFILE, &want)
}
