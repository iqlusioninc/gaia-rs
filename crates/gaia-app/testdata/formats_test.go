// Writes formats.json, which src/transfer/format.rs reads: texts that Go
// formats without arguments. Run it with the version of Go in Gaia's Dockerfile
// in a directory of its own, with this file as the only one:
//
//	OUT=<path of formats.json> GOTOOLCHAIN=go1.26.11 go test formats_test.go
package formats

import (
	"encoding/json"
	"fmt"
	"math/rand"
	"os"
	"testing"
)

func TestFormats(t *testing.T) {
	r := rand.New(rand.NewSource(1))
	pieces := []string{"%", "%", "%", "%", "[", "]", "[1]", "[0]", "[-1]", "[]", "[x]", "[1", "[9999999999]", "[10000001]", "*", ".", ".*", "-", "+", "#", " ", "0", "1", "12", "1000000", "1000001", "10000010", "99999999999", "s", "d", "v", "w", "T", "p", "x", "!", "é", "\u4e16", "\n", "\"", "a", "text ", "(", ")"}
	cases := [][2]string{}
	add := func(text string) { cases = append(cases, [2]string{text, fmt.Sprintf(text)}) }
	for _, a := range pieces {
		add(a)
		add("%" + a)
		for _, b := range pieces {
			add("%" + a + b)
		}
	}
	for range 3000 {
		text := ""
		for range 2 + r.Intn(9) {
			text += pieces[r.Intn(len(pieces))]
		}
		add(text)
	}
	bz, err := json.Marshal(cases)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(os.Getenv("OUT"), append(bz, '\n'), 0o644); err != nil {
		t.Fatal(err)
	}
}
