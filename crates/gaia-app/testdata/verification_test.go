// Writes verification.json, which src/wasm/verification.rs reads: Gaia's
// errors for sources and builders of contracts. In a checkout of Gaia v29.2.1, put
// this file into a directory of its own below app/ and run
//
//	OUT=<path of verification.json> go test -run Verification ./app/<directory>/
//
// CASES is the number of random cases, and SEED makes others.
package clientcode

import (
	"encoding/json"
	"math/rand"
	"os"
	"strconv"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"
)

func TestVerification(t *testing.T) {
	number := func(name string, other int) int {
		if value := os.Getenv(name); value != "" {
			n, err := strconv.Atoi(value)
			require.NoError(t, err)
			return n
		}
		return other
	}
	r := rand.New(rand.NewSource(int64(number("SEED", 1))))
	hash := []byte{1}
	check := func(source, builder string) []byte {
		if err := wasm.ValidateVerificationInfo(source, builder, hash); err != nil {
			return []byte(err.Error())
		}
		return []byte{}
	}
	checks := []func(string) []byte{
		func(text string) []byte { return check(text, "a") },
		func(text string) []byte { return check("/", text) },
	}
	hex := strings.Repeat("0123456789abcdef", 8)
	pieces := [][]string{
		{"http", "https", "HTTP", "ftp", "a+b", "1a", ":", "://", "//", "/", "?", "#", "@", "[", "]", "[::1]", "::", "1.2.3.4", "::ffff:1.2.3.4", "fe80::1", "%25", "%25en0", "%", "%2", "%2F", "%41", "%20", "%ff", "%C3%A9", "é", "\xff", " ", "\x00", "\x7f", ":80", ":x", ":", "a", "example.com", "user", "user:pass", "*", "..", "+", "\"", "<", ">", "\\", "^", "`", "{", "|", "}", "~", ",", ";", "=", "&", "$", "'", "(", ")", "!", "_", "-", ".", "12345", "0:0:0:0:0:0:0:1", "1:2:3:4:5:6:7::", "[::1%25a]", "[1:2:3:4:5:6:7:8]", "[1:2:3:4:5:6:1.2.3.4]", "[1::1.2.3]", "[::1.2.3.256]", "[::01.2.3.4]", "[12345::]", "[1::2::3]", "[::1:]", "[1:2:3:4:5:6:7::8]", "[::1g]", "[a%25b]", "[ab]", "[1.2.3.4]", "[1:1.2.3.4]"},
		{"docker.io", "index.docker.io", "localhost", "example.com", "Example", "library", "a", "A", "/", ":", "@", ".", "_", "__", "___", "-", "--", ":80", ":latest", "sha256", "sha384", "sha512", "md5", "sha256:" + hex[:64], "sha384:" + hex[:96], "sha512:" + hex, "sha256:" + hex[:63], "sha256:" + strings.ToUpper(hex[:64]), "a.b+c:" + hex[:32], hex[:64], hex[:32], "[::1]", "[::1]:80", "0", "1.0", "é", "É", "İ", "\u212a", "\xff", " ", "\n", "K", strings.Repeat("a", 120), strings.Repeat("a", 128), strings.Repeat("b", 8), "cosmwasm/optimizer:0.16.0"},
	}
	whole := [][]string{
		{"https://github.com/CosmWasm/cosmwasm-plus/tree/v0.8.0/contracts/cw1-whitelist", "https://example.com/?a=b?c", "https://user:p@ss@example.com:80/a", "//a", "///", "https:a", "https://", "https:///a", "mongodb://a:1,b:2/c", "https://a:1,b:2/c", "http://a:b:1", "ftp://a:b:1", "http://[::1]:80/a", "http://[::1%25en%200]", "http://[::1%25]", "http://[1.2.3.4]", "http://[v1.a]"},
		{"cosmwasm/workspace-optimizer:0.12.9", "docker.io/a@sha256:" + hex[:64], "a:b@sha256:" + hex[:64], "a:b@md5:" + hex[:32], strings.Repeat("a", 239), strings.Repeat("a", 240), strings.Repeat("a", 247), strings.Repeat("a", 248), "a/" + strings.Repeat("a", 243), "a/" + strings.Repeat("a", 244), "a:" + strings.Repeat("b", 128), "a:" + strings.Repeat("b", 129)},
	}
	cases := [2][][2]any{}
	for i, check := range checks {
		add := func(text string) {
			if text != "" {
				cases[i] = append(cases[i], [2]any{[]byte(text), check(text)})
			}
		}
		for _, text := range append(whole[i], pieces[i]...) {
			add(text)
			for _, other := range []string{"http://", "https://a", "https://[", "a/", "a:", "a@"} {
				add(other + text)
			}
		}
		for b := range 256 {
			for _, parts := range [][2]string{{"", ""}, {"/", ""}, {"http://", ""}, {"http://a", "@b"}, {"http://[::1%25", "]"}, {"a", "a"}, {"a:", ""}, {"http:", ""}} {
				add(parts[0] + string([]byte{byte(b)}) + parts[1])
				add(parts[0] + "%" + strings.ToUpper(strconv.FormatInt(int64(b)+256, 16)[1:]) + parts[1])
			}
		}
		for range number("CASES", 2000) {
			text := ""
			if r.Intn(3) == 0 {
				text = whole[i][r.Intn(len(whole[i]))]
				at := r.Intn(len(text) + 1)
				text = text[:at] + pieces[i][r.Intn(len(pieces[i]))] + text[min(len(text), at+r.Intn(3)):]
			} else if i == 0 && r.Intn(2) == 0 {
				text = "http://"
			}
			for range r.Intn(6) {
				text += pieces[i][r.Intn(len(pieces[i]))]
			}
			add(text)
		}
		valid := 0
		for _, c := range cases[i] {
			if len(c[1].([]byte)) == 0 {
				valid++
			}
		}
		t.Log(len(cases[i]), "cases,", valid, "valid")
	}
	bz, err := json.Marshal(cases)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), append(bz, '\n'), 0o600))
}
