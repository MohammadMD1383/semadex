package a

import (
	"context"
	"testing"
)

func TestMain(m *testing.M) {}

func Test(t *testing.T)                 {}
func TestOne(_ *testing.T)              {}
func Testing(x int)                     {}
func TestTwo(ctx context.Context) error { return nil } // want `go test refuses the signature of TestTwo; it must be func TestTwo\(t \*testing.T\)`
func TestB(b *testing.B)                {}             // want `it must be func TestB\(t \*testing.T\)`
func TestG[T any](t *testing.T)         {}             // want `test functions cannot have type parameters`
func Test_x()                           {}             // want `it must be func Test_x`
func BenchmarkA(t *testing.T)           {}             // want `it must be func BenchmarkA\(b \*testing.B\)`
func FuzzA(f *testing.F)                {}

type s struct{}

func (s) TestX(n int) {}
