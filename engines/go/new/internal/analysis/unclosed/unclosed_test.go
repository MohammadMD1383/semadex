// Part of semadex, not of gopls. See engines/go/README.md.

package unclosed

import (
	"testing"

	"golang.org/x/tools/go/analysis/analysistest"
)

func Test(t *testing.T) {
	analysistest.RunWithSuggestedFixes(t, analysistest.TestData(), Analyzer, "a", "b")
}
