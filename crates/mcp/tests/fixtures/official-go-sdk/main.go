// Deterministic offline interoperability fixture, backed by the unmodified
// official github.com/modelcontextprotocol/go-sdk v1.7.0 (MIT licensed).
package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"log"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"sync"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func main() {
	dir := flag.String("gates", "", "directory holding expand/retract file gates and trace output")
	httpMode := flag.Bool("http", false, "serve Streamable HTTP on loopback instead of stdio")
	stateless := flag.Bool("stateless", false, "enable modern stateless HTTP transport")
	flag.Parse()
	if *dir == "" {
		log.Fatal("-gates is required")
	}
	trace, err := os.OpenFile(filepath.Join(*dir, "trace.jsonl"), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0600)
	if err != nil {
		log.Fatal(err)
	}
	defer trace.Close()
	var mu sync.Mutex
	record := func(event any) {
		mu.Lock()
		defer mu.Unlock()
		if err := json.NewEncoder(trace).Encode(event); err != nil {
			log.Fatal(err)
		}
	}
	record(map[string]any{"event": "start", "sdk": "github.com/modelcontextprotocol/go-sdk@v1.7.0"})
	server := mcp.NewServer(&mcp.Implementation{Name: "bruh-sdk-contract", Version: "1.7.0"}, nil)
	middleware := func(direction string) mcp.Middleware {
		return func(next mcp.MethodHandler) mcp.MethodHandler {
			return func(ctx context.Context, method string, request mcp.Request) (mcp.Result, error) {
				record(map[string]any{"direction": direction, "method": method, "params": request.GetParams()})
				result, err := next(ctx, method, request)
				if method == "initialize" || method == "server/discover" {
					record(map[string]any{"event": "negotiated", "method": method, "result": result})
				}
				return result, err
			}
		}
	}
	server.AddReceivingMiddleware(middleware("receive"))
	server.AddSendingMiddleware(middleware("send"))
	add := func(name string) {
		mcp.AddTool(server, &mcp.Tool{Name: name, Description: "Offline contract fixture"},
			func(context.Context, *mcp.CallToolRequest, struct{}) (*mcp.CallToolResult, any, error) {
				return &mcp.CallToolResult{Content: []mcp.Content{&mcp.TextContent{Text: "official SDK result"}}}, nil, nil
			})
	}
	add("authenticate")
	wait := func(gate string) {
		for {
			if _, err := os.Stat(filepath.Join(*dir, gate)); err == nil {
				return
			}
			time.Sleep(5 * time.Millisecond)
		}
	}
	go func() {
		wait("expand")
		add("device_query")
		record(map[string]any{"event": "expanded"})
		wait("retract")
		server.RemoveTools("device_query")
		record(map[string]any{"event": "retracted"})
	}()
	if !*httpMode {
		if err := server.Run(context.Background(), &mcp.StdioTransport{}); err != nil {
			log.Fatal(err)
		}
		return
	}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		log.Fatal(err)
	}
	handler := mcp.NewStreamableHTTPHandler(func(*http.Request) *mcp.Server { return server }, &mcp.StreamableHTTPOptions{Stateless: *stateless})
	if err := os.WriteFile(filepath.Join(*dir, "endpoint"), []byte(fmt.Sprintf("http://%s/mcp", listener.Addr())), 0600); err != nil {
		log.Fatal(err)
	}
	log.Fatal(http.Serve(listener, handler))
}
