//go:build !unix

package main

// raiseFileLimit is a no-op where there is no per-process descriptor limit
// to raise (Windows).
func raiseFileLimit() error { return nil }
