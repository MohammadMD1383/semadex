// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"crypto/sha256"
	"fmt"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"

	"golang.org/x/tools/gopls/internal/settings"
)

// withBazel has the packages of a folder read through Bazel if only Bazel knows them: the folder has
// rules for Go and no go.mod. The go command would find neither its libraries nor generated code.
//
// rules_go comes with a program for this, which the variable GOPACKAGESDRIVER names. A project can
// have its own way to start it, in tools/gopackagesdriver.sh by convention.
func withBazel(dir string, opts *settings.Options) *settings.Options {
	if _, ok := opts.Env["GOPACKAGESDRIVER"]; ok || os.Getenv("GOPACKAGESDRIVER") != "" || runtime.GOOS == "windows" {
		return opts
	}
	for d := dir; ; d = filepath.Dir(d) {
		if exists(filepath.Join(d, "go.mod")) || exists(filepath.Join(d, "go.work")) {
			return opts
		}
		if d == filepath.Dir(d) {
			break
		}
	}
	rules := rulesForGo(dir)
	if rules == "" {
		return opts
	}
	driver, bazel := filepath.Join(dir, "tools", "gopackagesdriver.sh"), ""
	if info, err := os.Stat(driver); err != nil || info.Mode()&0o111 == 0 {
		for _, name := range []string{"bazel", "bazelisk"} {
			if path, err := exec.LookPath(name); err == nil {
				bazel = path
				break
			}
		}
		cache, err := os.UserCacheDir()
		if bazel == "" || err != nil {
			return opts
		}
		script := fmt.Sprintf("#!/bin/sh\n# Written by semadex: lists the Go packages of a Bazel project.\nexec '%s' run -- '%s//go/tools/gopackagesdriver' \"$@\"\n", bazel, rules)
		driver = filepath.Join(cache, "semadex", "go", fmt.Sprintf("bazel-%x.sh", sha256.Sum256([]byte(script)))[:22]+".sh")
		if !exists(driver) {
			if os.MkdirAll(filepath.Dir(driver), 0o777) != nil {
				return opts
			}
			// Another engine may be about to run it, so it appears in one go.
			tmp := fmt.Sprintf("%s.%d", driver, os.Getpid())
			if os.WriteFile(tmp, []byte(script), 0o777) != nil || os.Rename(tmp, driver) != nil {
				return opts
			}
		}
	}
	changed := *opts
	changed.Env = map[string]string{"GOPACKAGESDRIVER": driver}
	if bazel != "" && os.Getenv("GOPACKAGESDRIVER_BAZEL") == "" {
		changed.Env["GOPACKAGESDRIVER_BAZEL"] = bazel
	}
	maps.Copy(changed.Env, opts.Env)
	return &changed
}

var (
	goModuleDep = regexp.MustCompile(`bazel_dep\(([^)]*name\s*=\s*"rules_go"[^)]*)\)`)
	repoName    = regexp.MustCompile(`repo_name\s*=\s*"([^"]+)"`)
	goWorkspace = regexp.MustCompile(`name\s*=\s*"(io_bazel_rules_go|rules_go)"`)
)

// rulesForGo returns what a Bazel project calls rules_go, as in `@rules_go`, or "".
func rulesForGo(dir string) string {
	if b, err := os.ReadFile(filepath.Join(dir, "MODULE.bazel")); err == nil {
		if m := goModuleDep.FindSubmatch(b); m != nil {
			if n := repoName.FindSubmatch(m[1]); n != nil {
				return "@" + string(n[1])
			}
			return "@rules_go"
		}
	}
	for _, name := range []string{"WORKSPACE.bazel", "WORKSPACE"} {
		if b, err := os.ReadFile(filepath.Join(dir, name)); err == nil {
			if m := goWorkspace.FindSubmatch(b); m != nil {
				return "@" + string(m[1])
			}
		}
	}
	return ""
}
