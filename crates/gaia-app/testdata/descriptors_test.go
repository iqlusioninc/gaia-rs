// Writes gaia.binpb, the descriptors of all of Gaia's messages, with which
// amino JSON signatures are checked. In a checkout of Gaia v29.2.1, put this
// file, recorder_test.go and client_code_test.go into a directory of their own
// below app/ and run
//
//	OUT=<path of gaia.binpb> go test -run Descriptors ./app/<directory>/
package clientcode

import (
	"os"
	"slices"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	protov2 "google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protodesc"
	"google.golang.org/protobuf/reflect/protoreflect"
	"google.golang.org/protobuf/types/descriptorpb"

	"github.com/cosmos/gogoproto/proto"
)

func TestDescriptors(t *testing.T) {
	app, _ := setup(t)
	set := &descriptorpb.FileDescriptorSet{}
	seen := map[string]bool{}
	// The fields whose messages were registered later, in which Go knows no
	// fields.
	var empty func(protoreflect.MessageDescriptors)
	empty = func(messages protoreflect.MessageDescriptors) {
		for i := range messages.Len() {
			fields := messages.Get(i).Fields()
			for j := range fields.Len() {
				if inner := fields.Get(j).Message(); inner != nil && inner.IsPlaceholder() {
					t.Logf("(%q, %q),", messages.Get(i).FullName(), fields.Get(j).Name())
				}
			}
			empty(messages.Get(i).Messages())
		}
	}
	var add func(protoreflect.FileDescriptor)
	add = func(file protoreflect.FileDescriptor) {
		if seen[file.Path()] {
			return
		}
		seen[file.Path()] = true
		imports := file.Imports()
		for i := range imports.Len() {
			// Also what was a placeholder when this file was registered.
			found, err := proto.HybridResolver.FindFileByPath(imports.Get(i).Path())
			if err != nil {
				t.Log(err)
				continue
			}
			add(found)
		}
		empty(file.Messages())
		one := protodesc.ToFileDescriptorProto(file)
		one.SourceCodeInfo = nil
		set.File = append(set.File, one)
	}
	names := []string{"cosmos.tx.v1beta1.Tx", "cosmos.msg.v1.signer", "amino.name", "cosmos_proto.scalar", "gogoproto.customtype"}
	for _, name := range app.InterfaceRegistry().ListAllInterfaces() {
		for _, url := range app.InterfaceRegistry().ListImplementations(name) {
			names = append(names, strings.TrimPrefix(url, "/"))
		}
	}
	slices.Sort(names)
	for _, name := range names {
		found, err := proto.HybridResolver.FindDescriptorByName(protoreflect.FullName(name))
		if err != nil {
			t.Log(name, err)
			continue
		}
		add(found.ParentFile())
	}
	bz, err := protov2.MarshalOptions{Deterministic: true}.Marshal(set)
	require.NoError(t, err)
	t.Log(len(set.File), "files", len(bz), "bytes")
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), bz, 0o600))
}
