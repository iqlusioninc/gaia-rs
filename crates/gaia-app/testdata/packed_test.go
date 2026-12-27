// Writes packed.json, which src/wasm/gzip.rs reads: how Go unpacks code, most of
// which is damaged. In a checkout of Gaia v29.2.1, put this file into a
// directory of its own below app/ and run
//
//	OUT=<path of packed.json> GOTOOLCHAIN=go1.26.11 go test -run Packed ./app/<directory>/
//
// CASES is the number of random cases, and SEED makes others. With recorder_test.go,
// limits_test.go, client_code_test.go and contract_queries_test.go,
//
//	OUT=<path of stored_code.json> go test -run StoredCode ./app/<directory>/
//
// writes stored_code.json: what becomes of messages with such code.
package clientcode

import (
	"bytes"
	"compress/flate"
	"compress/gzip"
	"encoding/json"
	"fmt"
	"hash/crc32"
	"math/rand"
	"os"
	"strconv"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/CosmWasm/wasmd/x/wasm/ioutils"
	wasm "github.com/CosmWasm/wasmd/x/wasm/types"

	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
)

type packed struct {
	Packed   []byte  `json:"packed"`
	Limit    int     `json:"limit"`
	Error    *string `json:"error"`
	Size     int     `json:"size"`
	Checksum uint32  `json:"checksum"`
}

func TestPacked(t *testing.T) {
	setting := func(name string, other int) int {
		if value := os.Getenv(name); value != "" {
			n, err := strconv.Atoi(value)
			require.NoError(t, err)
			return n
		}
		return other
	}
	r := rand.New(rand.NewSource(int64(setting("SEED", 1))))
	cases := []packed{}
	kinds := map[string]int{}
	const large, window = 1677722, 32768
	add := func(code []byte, limit int) {
		if len(code) < 3 || !ioutils.IsGzip(code) {
			return
		}
		c := packed{Packed: append([]byte{}, code...), Limit: limit}
		plain, err := ioutils.Uncompress(code, int64(limit))
		kind := "fine"
		if err != nil {
			text := err.Error()
			c.Error = &text
			kind = strings.TrimRight(text, "0123456789")
		} else {
			c.Size, c.Checksum = len(plain), crc32.ChecksumIEEE(plain)
		}
		kinds[kind]++
		cases = append(cases, c)
	}
	// Writes blocks, and what else the function does.
	pack := func(level int, header gzip.Header, write func(*gzip.Writer)) []byte {
		var out bytes.Buffer
		w, err := gzip.NewWriterLevel(&out, level)
		require.NoError(t, err)
		w.Header = header
		write(w)
		require.NoError(t, w.Close())
		return out.Bytes()
	}
	content := func() []byte {
		out := []byte{}
		for range r.Intn(6) {
			piece := make([]byte, r.Intn(60))
			switch r.Intn(4) {
			case 0:
				r.Read(piece)
			case 1:
				for i := range piece {
					piece[i] = byte(r.Intn(4))
				}
			case 2:
				piece = []byte("some text, some more text, and text")
			}
			out = append(out, piece...)
			if len(out) > 10 && r.Intn(3) == 0 {
				out = append(out, out[r.Intn(len(out)):]...)
			}
		}
		if r.Intn(20) == 0 {
			out = append(bytes.Repeat(out, 1+r.Intn(4*window/(len(out)+1))), out...)
		}
		return out
	}
	levels := []int{flate.NoCompression, 1, 5, 9, flate.HuffmanOnly}
	random := func() []byte {
		return pack(levels[r.Intn(len(levels))], gzip.Header{}, func(w *gzip.Writer) {
			for range 1 + r.Intn(3) {
				_, err := w.Write(content())
				require.NoError(t, err)
				if r.Intn(3) == 0 {
					require.NoError(t, w.Flush())
				}
			}
		})
	}

	// Headers
	name := func(n int) string { return strings.Repeat("n", n) }
	for _, header := range []gzip.Header{
		{}, {Name: "a"}, {Comment: "é"}, {Extra: []byte{1, 2}}, {Name: "a", Comment: "b", Extra: make([]byte, 700)}, {Name: name(510)}, {Name: name(511)}, {Name: name(512)}, {Name: name(600)}, {Comment: name(511)}, {Comment: name(512)},
	} {
		code := pack(9, header, func(w *gzip.Writer) { _, _ = w.Write([]byte("plain")) })
		add(code, large)
		for n := 3; n < len(code); n += 1 + len(code)/60 {
			add(code[:n], large)
		}
		// Flags and checksums of the header
		for flags := range 256 {
			changed := append([]byte{}, code...)
			changed[3] = byte(flags)
			if flags < 32 || flags%37 == 0 {
				add(changed, large)
			}
		}
		end := len(code) - 8 - 11
		for _, at := range []int{end, end + 1, end + 2, end + 3, end + 4} {
			if at < 10 {
				continue
			}
			changed := append([]byte{}, code[:at]...)
			changed[3] |= 2
			sum := crc32.ChecksumIEEE(changed)
			add(append(append(changed, byte(sum), byte(sum>>8)), code[at:]...), large)
		}
	}
	// Damaged code
	for range setting("CASES", 2500) {
		code := random()
		for len(code) > 2500 || len(code) > 250 && r.Intn(20) != 0 {
			code = random()
		}
		for range r.Intn(3) {
			switch r.Intn(6) {
			case 0:
				code = code[:3+r.Intn(len(code)-2)]
			case 1, 2:
				at := min(10+r.Intn(30), len(code)-1)
				code[at] ^= 1 << r.Intn(8)
			case 3:
				code[r.Intn(len(code))] ^= 1 << r.Intn(8)
			case 4:
				code = append(code, content()...)
			case 5:
				if len(code) > 10 {
					code = code[:10]
				}
				more := make([]byte, 1+r.Intn(80))
				r.Read(more)
				if r.Intn(2) == 0 {
					more[0] = more[0]&^7 | byte(4+r.Intn(2)) // codes of its own
				}
				code = append(code, more...)
			}
		}
		add(code, large)
	}
	// Around the limit
	for _, limit := range []int{1000, window - 1, window, window + 1, 2 * window, large} {
		for _, size := range []int{limit - 1, limit, limit + 1} {
			for _, level := range levels {
				if limit == large && (level == flate.NoCompression || level == flate.HuffmanOnly) {
					continue
				}
				for ending := range 4 {
					code := pack(level, gzip.Header{}, func(w *gzip.Writer) {
						_, err := w.Write(make([]byte, size))
						require.NoError(t, err)
						for range ending % 3 {
							require.NoError(t, w.Flush())
						}
					})
					if len(code) > 5000 {
						continue
					}
					if ending == 3 {
						code = code[:len(code)-9]
					}
					add(code, limit)
					code[len(code)-1] ^= 1
					add(code, limit)
				}
			}
		}
	}
	for kind, count := range kinds {
		fmt.Println(count, kind)
	}
	bz, err := json.Marshal(cases)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), append(bz, '\n'), 0o600))
}

func TestStoredCode(t *testing.T) {
	recorded = append(recorded, "wasm")
	app, start := setup(t)
	r := newRecorder(t, app, start)
	gov, user := authtypes.NewModuleAddress("gov").String(), authtypes.NewModuleAddress("user").String()
	store := func(name string, code []byte) {
		nothing := func(sdk.Context) {}
		r.after("store "+name, &wasm.MsgStoreCode{Sender: user, WASMByteCode: code}, nothing)
		r.after("store for clients "+name, ibcwasm.NewMsgStoreCode(gov, code), nothing)
	}
	zip := func(code []byte) []byte {
		var out bytes.Buffer
		w := gzip.NewWriter(&out)
		_, err := w.Write(code)
		require.NoError(t, err)
		require.NoError(t, w.Close())
		return out.Bytes()
	}
	code := asker("execute")
	packed := zip(code)
	store("plain", code)
	store("packed", packed)
	for _, n := range []int{3, 9, 10, 11, 20, len(packed) / 2, len(packed) - 9, len(packed) - 8, len(packed) - 1} {
		store(fmt.Sprintf("the first %d bytes", n), packed[:n])
	}
	for _, at := range []int{3, 10, 11, 12, 15, 20, 40, len(packed) / 2, len(packed) - 12, len(packed) - 8, len(packed) - 1} {
		for bit := range 8 {
			changed := append([]byte{}, packed...)
			changed[at] ^= 1 << bit
			store(fmt.Sprintf("with another bit %d at %d", bit, at), changed)
		}
	}
	for _, limit := range []int{wasm.MaxWasmSize, int(ibcwasm.MaxWasmSize)} {
		for _, size := range []int{limit - 1, limit, limit + 1} {
			large := zip(append(append([]byte{}, code...), make([]byte, size-len(code))...))
			store(fmt.Sprintf("with %d bytes", size), large)
			store(fmt.Sprintf("with %d bytes, damaged", size), append(append([]byte{}, large[:len(large)-1]...), 9))
		}
	}
	r.save()
}
