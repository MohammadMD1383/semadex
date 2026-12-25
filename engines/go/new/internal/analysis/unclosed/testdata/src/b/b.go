package b

import (
	"io"
	"os"
)

func Log(name string) (*os.File, error) { // want Log:`opens\[0\] borrows\[\]`
	f, err := os.Create(name + ".log")
	if err != nil {
		return nil, err
	}
	if _, err := f.WriteString("start"); err != nil {
		f.Close()
		return nil, err
	}
	return f, nil
}

func Size(f *os.File) int64 { // want Size:`opens\[\] borrows\[0\]`
	i, err := f.Stat()
	if err != nil {
		return 0
	}
	return i.Size()
}

func Finish(c io.Closer) { c.Close() }
