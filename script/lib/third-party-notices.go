//go:build ignore

// third-party-notices writes THIRD-PARTY-NOTICES.txt for a Lumiere Sync bundle
// (spec PKG-5). It is run by the bundle scripts with `go run`; Go is already a
// required build tool on every platform, so this adds no dependency. Standard
// library only.
//
//	go run script/lib/third-party-notices.go -root <repo> -out <file> \
//	    [-target <rust-triple>]... [-goarch amd64,arm64]
//
// Rust crates, in order of preference (override with LSYNC_NOTICES_TOOL=
// about|license|metadata):
//
//  1. cargo-about, if `cargo about` is installed: runs
//     `cargo about generate` with resources/about.toml and resources/about.hbs.
//  2. cargo-license, if `cargo license` is installed: a list without texts.
//  3. Fallback, always available: `cargo metadata`. Walks the normal (non-dev,
//     non-build) dependencies of ls-app and ls-cli for the given targets and
//     copies the licence files found in each crate's source directory.
//
// Go modules: the modules that are actually compiled into helpers/storj
// (`go list -deps`), with the licence files from the module cache.
package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
)

type multiFlag []string

func (m *multiFlag) String() string     { return strings.Join(*m, ",") }
func (m *multiFlag) Set(v string) error { *m = append(*m, v); return nil }

// component is one third-party crate or module.
type component struct {
	Name, Version, License, Repository, Dir string
}

func (c component) id() string { return c.Name + " " + c.Version }

// roots are the workspace packages whose dependency closure is shipped.
var roots = []string{"ls-app", "ls-cli"}

var licenceFile = regexp.MustCompile(`(?i)^(licen[cs]e|copying|notice|unlicense|copyright|patents)([-._].*)?$`)

func main() {
	var targets multiFlag
	root := flag.String("root", "", "repository root (required)")
	out := flag.String("out", "", "output file (required)")
	goarch := flag.String("goarch", "", "comma-separated GOARCH list for the Go helper (default: host)")
	flag.Var(&targets, "target", "Rust target triple to filter dependencies by; repeatable (default: all platforms)")
	flag.Parse()
	if *root == "" || *out == "" || flag.NArg() != 0 {
		fmt.Fprintln(os.Stderr, "usage: go run third-party-notices.go -root <repo> -out <file> [-target <triple>]... [-goarch a,b]")
		os.Exit(2)
	}
	if err := run(*root, *out, targets, *goarch); err != nil {
		fmt.Fprintln(os.Stderr, "third-party-notices: error:", err)
		os.Exit(1)
	}
}

func run(root, out string, targets []string, goarch string) error {
	root, err := filepath.Abs(root)
	if err != nil {
		return err
	}
	var b strings.Builder
	b.WriteString("Lumiere Sync: third-party notices\n")
	b.WriteString("=================================\n\n")
	b.WriteString("Lumiere Sync itself is licensed under GPL-3.0-only (see LICENSE).\n")
	b.WriteString("It includes the third-party software listed below. This file is generated\n")
	b.WriteString("by script/lib/third-party-notices.go at bundle time; do not edit it.\n\n")

	texts := newTextSet()

	tool, err := pickRustTool(root)
	if err != nil {
		return err
	}
	fmt.Fprintf(os.Stderr, "third-party-notices: Rust crates via %s\n", toolLabel[tool])
	b.WriteString("PART 1: Rust crates\n-------------------\n\n")
	b.WriteString("Source of this list: " + toolLabel[tool] + ".\n")
	b.WriteString("The Rust standard library is linked into every binary; it is licensed\n")
	b.WriteString("MIT OR Apache-2.0 (https://github.com/rust-lang/rust).\n\n")
	switch tool {
	case "about":
		s, err := rustViaAbout(root)
		if err != nil {
			return err
		}
		b.WriteString(s)
	case "license":
		comps, err := rustViaCargoLicense(root)
		if err != nil {
			return err
		}
		writeList(&b, comps)
		b.WriteString("\ncargo-license does not collect licence texts. Each crate's licence text is in\nits source, at the repository given above.\n")
	default:
		comps, err := rustViaMetadata(root, targets)
		if err != nil {
			return err
		}
		writeList(&b, comps)
		for _, c := range comps {
			texts.addDir(c)
		}
	}

	b.WriteString("\n\nPART 2: Go modules (in the Storj helper, lsync-storj)\n-----------------------------------------------------\n\n")
	gocomps, err := goModules(filepath.Join(root, "helpers", "storj"), goarch)
	if err != nil {
		return err
	}
	writeList(&b, gocomps)
	for _, c := range gocomps {
		texts.addDir(c)
	}

	if len(texts.order) > 0 {
		b.WriteString("\n\nPART 3: Licence texts\n---------------------\n\n")
		b.WriteString("Identical texts are printed once, with the components they came from.\n")
		for _, k := range texts.order {
			t := texts.byHash[k]
			b.WriteString("\n" + strings.Repeat("=", 78) + "\n")
			b.WriteString("From: " + strings.Join(t.users, "; ") + "\n")
			b.WriteString(strings.Repeat("=", 78) + "\n\n")
			b.WriteString(t.body)
			b.WriteString("\n")
		}
	}
	if err := os.MkdirAll(filepath.Dir(out), 0o755); err != nil {
		return err
	}
	return os.WriteFile(out, []byte(b.String()), 0o644)
}

var toolLabel = map[string]string{
	"about":    "cargo-about (cargo about generate)",
	"license":  "cargo-license (cargo license --json)",
	"metadata": "cargo metadata (built-in fallback)",
}

func cargoHas(sub string) bool {
	return exec.Command("cargo", sub, "--version").Run() == nil
}

func pickRustTool(root string) (string, error) {
	switch want := os.Getenv("LSYNC_NOTICES_TOOL"); want {
	case "", "auto":
		if cargoHas("about") {
			return "about", nil
		}
		if cargoHas("license") {
			return "license", nil
		}
		return "metadata", nil
	case "about", "license":
		if !cargoHas(want) {
			return "", fmt.Errorf("LSYNC_NOTICES_TOOL=%s but `cargo %s` is not installed (cargo install --locked cargo-%s)", want, want, want)
		}
		return want, nil
	case "metadata":
		return want, nil
	default:
		return "", fmt.Errorf("LSYNC_NOTICES_TOOL=%q: expected auto, about, license or metadata", want)
	}
}

func output(dir string, env []string, name string, args ...string) ([]byte, error) {
	cmd := exec.Command(name, args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), env...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	outb, err := cmd.Output()
	if err != nil {
		return nil, fmt.Errorf("%s %s: %v\n%s", name, strings.Join(args, " "), err, strings.TrimSpace(stderr.String()))
	}
	return outb, nil
}

func rustViaAbout(root string) (string, error) {
	outb, err := output(root, nil, "cargo", "about", "generate", "--locked",
		"-c", filepath.Join("resources", "about.toml"), filepath.Join("resources", "about.hbs"))
	if err != nil {
		return "", fmt.Errorf("%w\ncargo-about failed. Usually a new dependency has a licence that is not in the `accepted` list of resources/about.toml: review it and add it. To build with the built-in list instead, set LSYNC_NOTICES_TOOL=metadata", err)
	}
	return strings.ReplaceAll(string(outb), "\r\n", "\n"), nil
}

func rustViaCargoLicense(root string) ([]component, error) {
	outb, err := output(root, nil, "cargo", "license", "--json", "--avoid-dev-deps", "--avoid-build-deps")
	if err != nil {
		return nil, err
	}
	var rows []struct {
		Name       string  `json:"name"`
		Version    string  `json:"version"`
		License    *string `json:"license"`
		Repository *string `json:"repository"`
	}
	if err := json.Unmarshal(outb, &rows); err != nil {
		return nil, fmt.Errorf("cargo license --json: %w", err)
	}
	var comps []component
	for _, r := range rows {
		if strings.HasPrefix(r.Name, "ls-") && (r.Repository == nil || *r.Repository == "") {
			continue // our own workspace crates
		}
		comps = append(comps, component{Name: r.Name, Version: r.Version, License: deref(r.License), Repository: deref(r.Repository)})
	}
	sortComps(comps)
	return comps, nil
}

func deref(s *string) string {
	if s == nil {
		return ""
	}
	return *s
}

type cargoMetadata struct {
	Packages []struct {
		ID           string  `json:"id"`
		Name         string  `json:"name"`
		Version      string  `json:"version"`
		License      *string `json:"license"`
		LicenseFile  *string `json:"license_file"`
		Repository   *string `json:"repository"`
		Source       *string `json:"source"`
		ManifestPath string  `json:"manifest_path"`
	} `json:"packages"`
	WorkspaceMembers []string `json:"workspace_members"`
	Resolve          struct {
		Nodes []struct {
			ID   string `json:"id"`
			Deps []struct {
				Pkg      string `json:"pkg"`
				DepKinds []struct {
					Kind *string `json:"kind"`
				} `json:"dep_kinds"`
			} `json:"deps"`
		} `json:"nodes"`
	} `json:"resolve"`
}

func rustViaMetadata(root string, targets []string) ([]component, error) {
	if len(targets) == 0 {
		targets = []string{""}
	}
	seen := map[string]component{}
	for _, t := range targets {
		args := []string{"metadata", "--format-version", "1", "--locked"}
		if t != "" {
			args = append(args, "--filter-platform", t)
		}
		outb, err := output(root, nil, "cargo", args...)
		if err != nil {
			return nil, err
		}
		var md cargoMetadata
		if err := json.Unmarshal(outb, &md); err != nil {
			return nil, fmt.Errorf("cargo metadata: %w", err)
		}
		type pkg struct {
			comp  component
			local bool
		}
		pkgs := map[string]pkg{}
		var queue []string
		for _, p := range md.Packages {
			lic := deref(p.License)
			if lic == "" && deref(p.LicenseFile) != "" {
				lic = "see licence file " + filepath.Base(*p.LicenseFile)
			}
			pkgs[p.ID] = pkg{
				comp:  component{Name: p.Name, Version: p.Version, License: lic, Repository: deref(p.Repository), Dir: filepath.Dir(p.ManifestPath)},
				local: p.Source == nil,
			}
		}
		for _, r := range roots {
			found := false
			for _, id := range md.WorkspaceMembers {
				if pkgs[id].comp.Name == r {
					queue = append(queue, id)
					found = true
				}
			}
			if !found {
				return nil, fmt.Errorf("workspace package %q not found in cargo metadata", r)
			}
		}
		deps := map[string][]string{}
		for _, n := range md.Resolve.Nodes {
			for _, d := range n.Deps {
				for _, k := range d.DepKinds {
					if k.Kind == nil { // normal dependency
						deps[n.ID] = append(deps[n.ID], d.Pkg)
						break
					}
				}
			}
		}
		visited := map[string]bool{}
		for len(queue) > 0 {
			id := queue[0]
			queue = queue[1:]
			if visited[id] {
				continue
			}
			visited[id] = true
			if p := pkgs[id]; !p.local {
				seen[p.comp.id()] = p.comp
			}
			queue = append(queue, deps[id]...)
		}
	}
	comps := make([]component, 0, len(seen))
	for _, c := range seen {
		comps = append(comps, c)
	}
	sortComps(comps)
	return comps, nil
}

func goModules(dir, goarch string) ([]component, error) {
	if _, err := os.Stat(filepath.Join(dir, "go.mod")); err != nil {
		return nil, fmt.Errorf("helpers/storj/go.mod not found: %w", err)
	}
	arches := []string{""}
	if goarch != "" {
		arches = strings.Split(goarch, ",")
	}
	seen := map[string]component{}
	for _, a := range arches {
		env := []string{"CGO_ENABLED=0"}
		if a != "" {
			env = append(env, "GOARCH="+a)
		}
		outb, err := output(dir, env, "go", "list", "-deps", "-f", "{{with .Module}}{{.Path}}\t{{.Version}}\t{{.Dir}}{{end}}", ".")
		if err != nil {
			return nil, err
		}
		for _, line := range strings.Split(strings.ReplaceAll(string(outb), "\r\n", "\n"), "\n") {
			f := strings.Split(line, "\t")
			if len(f) != 3 || f[1] == "" { // empty version: the helper's own module
				continue
			}
			c := component{Name: f[0], Version: f[1], Repository: "https://" + f[0], Dir: f[2], License: "see licence text below"}
			seen[c.id()] = c
		}
	}
	comps := make([]component, 0, len(seen)+1)
	for _, c := range seen {
		comps = append(comps, c)
	}
	sortComps(comps)
	ver, err := output(dir, nil, "go", "env", "GOVERSION", "GOROOT")
	if err != nil {
		return nil, err
	}
	f := strings.Fields(strings.ReplaceAll(string(ver), "\r\n", "\n"))
	if len(f) < 2 {
		return nil, errors.New("go env GOVERSION GOROOT: unexpected output")
	}
	std := component{Name: "Go standard library and runtime", Version: f[0], License: "BSD-3-Clause", Repository: "https://go.dev", Dir: strings.Join(f[1:], " ")}
	return append([]component{std}, comps...), nil
}

func sortComps(c []component) {
	sort.Slice(c, func(i, j int) bool {
		if a, b := strings.ToLower(c[i].Name), strings.ToLower(c[j].Name); a != b {
			return a < b
		}
		return c[i].Version < c[j].Version
	})
}

func writeList(b *strings.Builder, comps []component) {
	for _, c := range comps {
		lic := c.License
		if lic == "" {
			lic = "licence not declared"
		}
		fmt.Fprintf(b, "%s %s\n    licence: %s\n", c.Name, c.Version, lic)
		if c.Repository != "" {
			fmt.Fprintf(b, "    source:  %s\n", c.Repository)
		}
	}
	fmt.Fprintf(b, "\n(%d components)\n", len(comps))
}

type text struct {
	body  string
	users []string
}

type textSet struct {
	byHash map[[32]byte]*text
	order  [][32]byte
}

func newTextSet() *textSet { return &textSet{byHash: map[[32]byte]*text{}} }

// addDir records the licence files at the top of a component's source directory.
func (s *textSet) addDir(c component) {
	if c.Dir == "" {
		return
	}
	entries, err := os.ReadDir(c.Dir)
	if err != nil {
		return // source not on disk (for example a module that was not downloaded)
	}
	for _, e := range entries {
		if e.IsDir() || !licenceFile.MatchString(e.Name()) {
			continue
		}
		raw, err := os.ReadFile(filepath.Join(c.Dir, e.Name()))
		if err != nil || len(raw) == 0 || len(raw) > 1<<20 || bytes.IndexByte(raw, 0) >= 0 {
			continue
		}
		body := strings.TrimSpace(strings.ReplaceAll(string(raw), "\r\n", "\n"))
		key := sha256.Sum256([]byte(strings.Join(strings.Fields(body), " ")))
		t, ok := s.byHash[key]
		if !ok {
			t = &text{body: body}
			s.byHash[key] = t
			s.order = append(s.order, key)
		}
		t.users = append(t.users, c.id()+" ("+e.Name()+")")
	}
}
