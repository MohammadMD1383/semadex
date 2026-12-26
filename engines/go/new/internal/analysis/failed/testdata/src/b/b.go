package b

import "errors"

type Item struct{ Name string }

func (i *Item) Get() string { // want Get:`fails\[\] needs\[-1\] fine:false`
	return i.Name
}

func (i *Item) Safe() string {
	if i == nil {
		return ""
	}
	return i.Name
}

func Find(name string) (*Item, error) { // want Find:`fails\[0\] needs\[\] fine:false`
	if name == "" {
		return nil, errors.New("no name")
	}
	return &Item{name}, nil
}

func Both(name string) (*Item, error) {
	item := &Item{name}
	if name == "" {
		return item, errors.New("no name")
	}
	return item, nil
}
