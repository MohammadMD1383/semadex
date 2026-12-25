package a

import (
	"bufio"
	"compress/gzip"
	"database/sql"
	"encoding/json"
	"errors"
	"io"
	"io/fs"
	"net/http"
	"os"
	"testing"

	"b"
)

func never(name string) (string, error) {
	f, err := os.Open(name) // want `f is never closed`
	if err != nil {
		return "", err
	}
	b, err := io.ReadAll(f)
	return string(b), err
}

func deferred(name string) error {
	f, err := os.Open(name)
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	} else if err != nil {
		return err
	}
	defer f.Close()
	return nil
}

func early(name string, bad bool) error {
	f, err := os.Open(name) // want `f is still open when the function returns in line 44`
	if err != nil {
		return err
	}
	if bad {
		return errors.New("bad")
	}
	return f.Close()
}

func scan(name string) (n int, _ error) {
	f, err := os.Open(name) // want `f is never closed`
	if err != nil {
		return 0, err
	}
	s := bufio.NewScanner(f)
	for s.Scan() {
		n++
	}
	return n, s.Err()
}

func reader(name string) (*bufio.Reader, error) {
	f, err := os.Open(name)
	if err != nil {
		return nil, err
	}
	r := bufio.NewReader(f)
	return r, nil
}

func get(url string, v any) error {
	r, err := http.Get(url) // want `r.Body is still open when the function returns in line 76`
	if err != nil {
		return err
	}
	if r.StatusCode != 200 {
		return errors.New(r.Status)
	}
	defer r.Body.Close()
	return json.NewDecoder(r.Body).Decode(v)
}

func dropped(url string) {
	http.Get(url)           // want `what http.Get returns has to be closed, and is dropped here`
	_, err := http.Get(url) // want `what http.Get returns has to be closed, and is dropped here`
	_ = err
}

func rows(db *sql.DB, all bool) error { // want rows:`opens\[\] borrows\[0\]`
	r, err := db.Query("select 1")
	if err != nil {
		return err
	}
	for r.Next() {
	}
	return r.Err()
}

func rowsEarly(db *sql.DB) error { // want rowsEarly:`opens\[\] borrows\[0\]`
	r, err := db.Query("select 1") // want `r is never closed`
	if err != nil {
		return err
	}
	for r.Next() {
		var n int
		if err := r.Scan(&n); err != nil {
			return err
		}
	}
	return r.Err()
}

func zip(w io.Writer) error {
	z := gzip.NewWriter(w) // want `z is never closed, so the end`
	_, err := z.Write(nil)
	return err
}

func zipFails(w io.Writer) error {
	z := gzip.NewWriter(w)
	if _, err := z.Write(nil); err != nil {
		return err
	}
	return z.Close()
}

func across() error {
	f, err := b.Log("x") // want `f is never closed`
	if err != nil {
		return err
	}
	println(b.Size(f))
	return nil
}

func finished() error {
	f, err := b.Log("x")
	if err != nil {
		return err
	}
	b.Finish(f)
	return nil
}

type store struct{ f *os.File }

func (s *store) open() (err error) {
	f, err := os.Open("x")
	if err != nil {
		return err
	}
	s.f = f
	return nil
}

func (s *store) file() *os.File {
	f, _ := os.Open("x")
	s.f = f
	return f
}

func cached(s *store) string { return s.file().Name() }

func later() (func(), error) {
	f, err := os.Open("x")
	if err != nil {
		return nil, err
	}
	return func() { f.Close() }, nil
}

func fatal(t *testing.T) {
	f, err := os.Open("x")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { f.Close() })
}

func body(req *http.Request) error {
	f, err := os.Open("x")
	if err != nil {
		return err
	}
	req.Body = f
	r, err := http.DefaultClient.Do(req)
	if err != nil {
		return err
	}
	return r.Body.Close()
}

func onlyNil() {
	if f, _ := os.Open("x"); f != nil {
		f.Close()
	}
}

func loop(names []string) error {
	for _, n := range names {
		f, err := os.Open(n) // want `f is still open when the function returns in line 205`
		if err != nil {
			return err
		}
		if _, err := io.Copy(io.Discard, f); err != nil {
			return err
		}
		f.Close()
	}
	return nil
}

func find(name string) (*os.File, bool) { // want find:`opens\[0\] borrows\[\]`
	f, err := os.Open(name)
	return f, err == nil
}

func found() *os.File { // want found:`opens\[0\] borrows\[\]`
	f, ok := find("x")
	if !ok {
		return nil
	}
	return f
}

func both(name string, bad bool) {
	f, err := os.Open(name)
	if err != nil || f == nil {
		return
	}
	defer f.Close()
	g, err := os.Open(name) // want `g is still open when the function returns in line 233`
	if err != nil || bad {
		return
	}
	g.Close()
}
