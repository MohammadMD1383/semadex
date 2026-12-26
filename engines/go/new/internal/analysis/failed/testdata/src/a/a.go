package a

import (
	"b"
	"errors"
	"io/fs"
	"log"
	"os"
)

func passes(name string) (*b.Item, error) { // want passes:`fails\[0\] needs\[\] fine:false`
	return b.Find(name)
}

func handsOn(name string) (*b.Item, error) { // want handsOn:`fails\[0\] needs\[\] fine:false`
	item, err := passes(name)
	return item, err
}

func needs(item *b.Item) { // want needs:`fails\[\] needs\[0\] fine:false`
	log.Print(item.Name)
}

func asks(item *b.Item) {
	if item != nil {
		log.Print(item.Name)
	}
}

func inBranch() {
	item, err := handsOn("x")
	if err != nil {
		log.Print(item.Name) // want `item is nil here, because handsOn in line \d+ returned an error`
	}
	other, err := handsOn("y")
	if err == nil {
		log.Print(other.Name)
	} else {
		log.Print(other.Get()) // want `other is nil here`
	}
	third, err := handsOn("z")
	if err != nil {
		log.Print(third.Safe())
		asks(third)
	}
	fourth, err := handsOn("z")
	if err != nil {
		needs(fourth) // want `fourth is nil here`
	}
}

func before() error { // want before:`fails\[\] needs\[\] fine:true`
	item, err := b.Find("x")
	log.Print(item.Name) // want `item is nil here if b.Find in line \d+ failed, and nothing has looked at err yet`
	if err != nil {
		return err
	}
	return nil
}

func overwritten() error { // want overwritten:`fails\[\] needs\[\] fine:true`
	item, err := b.Find("x")
	other, err := b.Find("y")
	if err != nil {
		return err
	}
	log.Print(other.Name)
	log.Print(item.Name) // want `item is nil here if b.Find in line \d+ failed`
	return nil
}

func right(files fs.FS, m map[string]*b.Item) {
	item, err := b.Find("x")
	if err != nil {
		log.Fatal(err)
	}
	log.Print(item.Name)
	both, err := b.Both("x")
	if err != nil {
		log.Print(both.Name)
	}
	info, err := fs.Stat(files, "x")
	if err == nil && info.IsDir() || err != nil && errors.Is(err, fs.ErrNotExist) {
		return
	}
	item, err = b.Find("y")
	if item != nil {
		log.Print(item.Name, err)
	}
	item, err = b.Find("z")
	if err != nil {
		item = new(b.Item)
	}
	log.Print(item.Name)
	for {
		item, err := b.Find("z")
		if err != nil {
			continue
		}
		log.Print(item.Name)
	}
}

func opened(files fs.FS, m map[string]*b.Item, x any) { // want opened:`fails\[\] needs\[0\] fine:false`
	f, err := files.Open("x")
	if err != nil {
		f.Close() // want `f is nil here`
		return
	}
	info, err := os.Stat("x")
	if os.IsNotExist(err) {
		log.Print(info.Name()) // want `info is nil here`
	}
	item, ok := m["x"]
	if !ok {
		log.Print(item.Name) // want `item is nil here, because ok is false`
	}
	item, ok = x.(*b.Item)
	if !ok || item.Name == "" {
		return
	}
	if err := save(); err.Error() == "" { // want `err is nil here if all went well in save`
		return
	}
	if err := save(); err != nil && err.Error() == "" {
		return
	}
	err = save()
	log.Print(err)
}

func save() error { // want save:`fails\[\] needs\[\] fine:true`
	if len(os.Args) > 1 {
		return errors.New("no")
	}
	return nil
}
