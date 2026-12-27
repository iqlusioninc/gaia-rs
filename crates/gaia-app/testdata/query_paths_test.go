// Lists the gRPC queries that a node of Gaia answers, for src/query/paths.txt.
package clientcode

import (
	"fmt"
	"os"
	"slices"
	"strings"
	"testing"

	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/reflect/protoreflect"

	"github.com/cosmos/cosmos-sdk/client"
	"github.com/cosmos/cosmos-sdk/server/config"

	"github.com/cosmos/gaia/v29/app/helpers"
)

func TestQueryPaths(t *testing.T) {
	app := helpers.Setup(t)
	// What `gaiad start` adds.
	ctx := client.Context{}.WithInterfaceRegistry(app.InterfaceRegistry())
	app.RegisterTxService(ctx)
	app.RegisterTendermintService(ctx)
	app.RegisterNodeService(ctx, *config.DefaultConfig())

	paths := []string{}
	proto.HybridResolver.RangeFiles(func(file protoreflect.FileDescriptor) bool {
		for i := range file.Services().Len() {
			service := file.Services().Get(i)
			for j := range service.Methods().Len() {
				path := fmt.Sprintf("/%s/%s", service.FullName(), service.Methods().Get(j).Name())
				if app.GRPCQueryRouter().Route(path) != nil {
					paths = append(paths, path)
				}
			}
		}
		return true
	})
	slices.Sort(paths)
	require.NoError(t, os.WriteFile("query_paths.txt", []byte(strings.Join(slices.Compact(paths), "\n")+"\n"), 0o600))
}
