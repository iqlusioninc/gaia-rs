// Writes json_types.json, with which src/interchain/json.rs reads messages in
// JSON: the fields that gogoproto's jsonpb finds in the Go type of each message
// that Gaia knows. In a checkout of Gaia v29.2.1, put this file, recorder_test.go
// and client_code_test.go into a directory of their own below app/ and run
//
//	OUT=<path of json_types.json> go test -run JSONTypes ./app/<directory>/
package clientcode

import (
	"encoding"
	"encoding/json"
	"os"
	"reflect"
	"sort"
	"strings"
	"testing"
	"time"
	"unsafe"

	"github.com/stretchr/testify/require"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"
	"github.com/cosmos/gogoproto/jsonpb"
	"github.com/cosmos/gogoproto/proto"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"

	icatypes "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/types"

	gaia "github.com/cosmos/gaia/v29/app"
)

// A shape has one word for each level of the Go type: "*" for a pointer, "[" for
// a slice, "M:<name>" for a message, "Any", "Time", "Duration", "bytes",
// "J:<type>" for bytes with JSON methods, "C:<type>" for another type with these,
// "I" for a oneof, "AccessType" for wasmd's, or the kind of a number, string or bool.
type jsonField struct {
	Name     string `json:"name"`
	JSONName string `json:"json_name,omitempty"`
	Number   int    `json:"number,omitempty"`
	Wire     string `json:"wire,omitempty"`
	Packed   bool   `json:"packed,omitempty"`
	Enum     string `json:"enum,omitempty"`
	Shape    string `json:"shape"`
	// The members of a oneof
	Members []jsonField `json:"members,omitempty"`
}

type registered struct {
	Interfaces []string `json:"interfaces,omitempty"`
	// Reads anything and keeps nothing
	IgnoresBytes      bool `json:"ignores_bytes,omitempty"`
	UnpacksInterfaces bool `json:"unpacks_interfaces,omitempty"`
}

type jsonTypes struct {
	URLs     map[string]registered       `json:"urls"`
	Messages map[string][]jsonField      `json:"messages"`
	Enums    map[string]map[string]int32 `json:"enums"`
}

type wellKnown interface{ XXX_WellKnownType() string }

func TestJSONTypes(t *testing.T) {
	app, _ := setup(t)
	bz, err := json.MarshalIndent(jsonTypesOf(t, app), "", " ")
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), append(bz, '\n'), 0o600))
}

func jsonTypesOf(t *testing.T, app *gaia.GaiaApp) jsonTypes {
	all := jsonTypes{URLs: map[string]registered{}, Messages: map[string][]jsonField{}, Enums: map[string]map[string]int32{}}
	var add func(reflect.Type) string
	var shape func(reflect.Type) string
	implements := func(kind reflect.Type, i any) bool {
		return reflect.PointerTo(kind).Implements(reflect.TypeOf(i).Elem())
	}
	shape = func(kind reflect.Type) string {
		if kind == reflect.TypeOf(wasm.AccessTypeNobody) {
			return "AccessType"
		}
		require.False(t, implements(kind, (*jsonpb.JSONPBUnmarshaler)(nil)), kind)
		require.False(t, implements(kind, (*jsonpb.JSONPBMarshaler)(nil)), kind)
		if kind.Kind() == reflect.Pointer {
			return "* " + shape(kind.Elem())
		}
		if implements(kind, (*wellKnown)(nil)) {
			name := reflect.New(kind).Interface().(wellKnown).XXX_WellKnownType()
			require.Contains(t, []string{"Any", "Timestamp", "Duration"}, name, kind)
			if name != "Any" {
				name = "W:" + name
			}
			return name
		}
		switch kind {
		case reflect.TypeOf(time.Time{}):
			return "Time"
		case reflect.TypeOf(time.Duration(0)):
			return "Duration"
		}
		hasJSON := implements(kind, (*json.Unmarshaler)(nil)) || implements(kind, (*json.Marshaler)(nil))
		if kind.Kind() == reflect.Struct && implements(kind, (*proto.Message)(nil)) {
			// jsonpb does not see those of pointers, like CompactBitArray's
			require.False(t, kind.Implements(reflect.TypeOf((*json.Marshaler)(nil)).Elem()), kind)
			return "M:" + add(kind)
		}
		require.False(t, !hasJSON && implements(kind, (*encoding.TextMarshaler)(nil)), kind)
		switch {
		case kind.Kind() == reflect.Slice && kind.Elem().Kind() == reflect.Uint8 && hasJSON:
			return "J:" + kind.String()
		case kind.Kind() == reflect.Slice && kind.Elem().Kind() == reflect.Uint8:
			return "bytes"
		case kind.Kind() == reflect.Slice:
			return "[ " + shape(kind.Elem())
		case kind.Kind() == reflect.Interface:
			return "I"
		case hasJSON && kind.Kind() != reflect.Int32:
			return "C:" + kind.String()
		}
		switch kind.Kind() {
		case reflect.String, reflect.Bool, reflect.Int32, reflect.Int64, reflect.Uint32, reflect.Uint64, reflect.Float64:
			if hasJSON {
				return "J:" + kind.String()
			}
			return kind.Kind().String()
		}
		require.Fail(t, "unknown", "%v %v", kind, kind.Kind())
		return ""
	}
	field := func(p *proto.Properties, kind reflect.Type) jsonField {
		require.Nil(t, p.MapKeyProp)
		if p.Enum != "" {
			all.Enums[p.Enum] = proto.EnumValueMap(p.Enum)
		}
		f := jsonField{Name: p.OrigName, JSONName: p.JSONName, Number: p.Tag, Wire: p.Wire, Packed: p.Packed, Enum: p.Enum, Shape: shape(kind)}
		return f
	}
	add = func(kind reflect.Type) string {
		name := proto.MessageName(reflect.New(kind).Interface().(proto.Message))
		if _, ok := all.Messages[name]; ok {
			return name
		}
		all.Messages[name] = []jsonField{}
		properties := proto.GetProperties(kind)
		fields := []jsonField{}
		for i := range kind.NumField() {
			at := kind.Field(i)
			if strings.HasPrefix(at.Name, "XXX_") {
				continue
			}
			require.Empty(t, at.PkgPath, "%v.%s", kind, at.Name)
			f := field(properties.Prop[i], at.Type)
			if f.Shape == "I" {
				f.Name = at.Name
				for _, member := range properties.OneofTypes {
					if member.Field == i {
						f.Members = append(f.Members, field(member.Prop, member.Type.Elem().Field(0).Type))
					}
				}
				sort.Slice(f.Members, func(i, j int) bool { return f.Members[i].Number < f.Members[j].Number })
			}
			fields = append(fields, f)
		}
		all.Messages[name] = fields
		return name
	}
	interfaces := map[string][]string{}
	for _, name := range app.InterfaceRegistry().ListAllInterfaces() {
		for _, url := range app.InterfaceRegistry().ListImplementations(name) {
			interfaces[url] = append(interfaces[url], name)
			sort.Strings(interfaces[url])
		}
	}
	urls := reflect.ValueOf(app.InterfaceRegistry()).Elem().FieldByName("typeURLMap")
	urls = reflect.NewAt(urls.Type(), unsafe.Pointer(urls.UnsafeAddr())).Elem()
	for url, kind := range urls.Interface().(map[string]reflect.Type) {
		require.False(t, implements(kind.Elem(), (*wellKnown)(nil)), url)
		at := registered{Interfaces: interfaces[url], UnpacksInterfaces: implements(kind.Elem(), (*codectypes.UnpackInterfacesMessage)(nil))}
		if strings.HasPrefix(url, "/interchain_security.") {
			require.True(t, implements(kind.Elem(), (*jsonpb.JSONPBUnmarshaler)(nil)), url)
			at.IgnoresBytes = true
		} else {
			require.Equal(t, url, "/"+add(kind.Elem()))
		}
		all.URLs[url] = at
	}
	add(reflect.TypeOf(icatypes.CosmosTx{}))
	return all
}
