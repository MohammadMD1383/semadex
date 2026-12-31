// Part of semadex, not of gopls. See engines/go/README.md.

package main

import (
	"fmt"
	"os"
	"os/exec"
	"strings"
)

// semadexCommand handles portable semadex-go helper subcommands invoked from plugins/go/plugin.toml
// so Go tasks do not depend on a POSIX shell or /dev/null.
func semadexCommand(args []string) bool {
	if len(args) == 0 {
		return false
	}
	switch args[0] {
	case "verify":
		os.Exit(runSemadexVerify(args[1:]))
		return true
	case "remove":
		os.Exit(runSemadexRemove(args[1:]))
		return true
	default:
		return false
	}
}

func runSemadexVerify(args []string) int {
	var targets, flags []string
	if len(args) == 0 {
		targets = []string{"./..."}
	} else {
		for i := 0; i < len(args); i++ {
			if strings.HasPrefix(args[i], "-") {
				flags = append(flags, args[i:]...)
				break
			}
			targets = append(targets, args[i])
		}
		if len(targets) == 0 {
			targets = []string{"./..."}
		}
	}
	buildArgs := append(append([]string{"build", "-o", os.DevNull}, flags...), targets...)
	if code := runGoPassThrough(buildArgs...); code != 0 {
		return code
	}
	vetArgs := append(append([]string{"vet"}, flags...), targets...)
	return runGoPassThrough(vetArgs...)
}

func runSemadexRemove(args []string) int {
	if len(args) == 0 {
		fmt.Fprintln(os.Stderr, "go: name at least one module to remove")
		return 1
	}
	getArgs := make([]string, 0, len(args)+1)
	getArgs = append(getArgs, "get")
	for _, m := range args {
		getArgs = append(getArgs, m+"@none")
	}
	if code := runGoPassThrough(getArgs...); code != 0 {
		return code
	}
	if code := runGoPassThrough("mod", "tidy"); code != 0 {
		return code
	}
	code := 0
	for _, m := range args {
		cmd := exec.Command("go", "list", "-m", m)
		if cmd.Run() == nil {
			fmt.Printf("go: %s cannot be removed, something still needs it; `semadex run why %s` tells what\n", m, m)
			code = 1
		}
	}
	return code
}

func runGoPassThrough(args ...string) int {
	cmd := exec.Command("go", args...)
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		if exit, ok := err.(*exec.ExitError); ok {
			return exit.ExitCode()
		}
		fmt.Fprintln(os.Stderr, err)
		return 1
	}
	return 0
}
