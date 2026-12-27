// Writes texts.json, which src/router.rs reads: how Go prints messages, as it
// does in errors that are stored with proposals. In a checkout of Gaia v29.2.1,
// put this file, recorder_test.go and what that needs into a directory of their
// own below app/ and run
//
//	OUT=<path of texts.json> IN=<path of json_messages.json> go test -run MessageTexts ./app/<directory>/
package clientcode

import (
	"encoding/json"
	"fmt"
	"os"
	"sort"
	"testing"

	"github.com/stretchr/testify/require"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
)

func TestMessageTexts(t *testing.T) {
	app, _ := setup(t)
	bz, err := os.ReadFile(os.Getenv("IN"))
	require.NoError(t, err)
	var from []jsonCase
	require.NoError(t, json.Unmarshal(bz, &from))
	type text struct {
		URL   string `json:"url"`
		Value []byte `json:"value"`
		Text  []byte `json:"text"`
	}
	texts, seen := []text{}, map[string]int{}
	add := func(url string, value []byte) {
		key := url + string(value)
		var msg sdk.Msg
		if seen[key] > 0 || seen[url] >= 8 || app.InterfaceRegistry().UnpackAny(&codectypes.Any{TypeUrl: url, Value: value}, &msg) != nil {
			return
		}
		seen[key]++
		seen[url]++
		texts = append(texts, text{url, value, []byte(fmt.Sprintf("%v", msg))})
	}
	// The longest are the most interesting.
	all := []*jsonMessage{}
	for _, c := range from {
		for _, message := range c.Messages {
			if message != nil && len(message.Value) < 3000 {
				all = append(all, message)
			}
		}
	}
	sort.SliceStable(all, func(i, j int) bool { return len(all[i].Value) > len(all[j].Value) })
	urls := app.InterfaceRegistry().ListImplementations(sdk.MsgInterfaceProtoName)
	sort.Strings(urls)
	for _, url := range urls {
		add(url, nil)
	}
	for _, message := range all {
		add(message.URL, message.Value)
	}
	fmt.Println(len(texts), "texts of", len(urls), "messages")
	bz, err = json.Marshal(texts)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), append(bz, '\n'), 0o600))
}
