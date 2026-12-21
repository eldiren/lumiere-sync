// lsync-storj is the Storj helper process of Lumiere Sync.
//
// The Storj client library is written in Go. Rather than link it into the
// Rust application through cgo (which needs a C toolchain and does not link
// cleanly with MSVC), the application starts this small pure-Go program and
// talks to it over stdin/stdout with the framed protocol in proto.go.
//
// The access grant is a secret. It arrives in the first message on stdin and
// is never accepted on the command line or from the environment.
package main

import (
	"flag"
	"fmt"
	"log"
	"os"
)

func main() {
	fake := flag.Bool("fake", false, "serve the protocol from an in-memory store instead of Storj (tests)")
	flag.Usage = func() {
		fmt.Fprintln(os.Stderr, "usage: lsync-storj [--fake]")
		fmt.Fprintln(os.Stderr, "Speaks the Lumiere Sync Storj helper protocol on stdin/stdout.")
		flag.PrintDefaults()
	}
	flag.Parse()
	if flag.NArg() > 0 {
		// Refusing positional arguments keeps anyone from passing an access
		// grant where other processes could read it.
		fmt.Fprintln(os.Stderr, "lsync-storj: unexpected arguments; credentials are only accepted on stdin")
		os.Exit(2)
	}

	log.SetFlags(0)
	log.SetPrefix("lsync-storj: ")
	log.SetOutput(os.Stderr)

	if err := raiseFileLimit(); err != nil {
		log.Printf("could not raise the open-file limit: %v", err)
	}

	if err := serve(os.Stdin, os.Stdout, *fake); err != nil {
		log.Printf("%v", err)
		os.Exit(1)
	}
}
