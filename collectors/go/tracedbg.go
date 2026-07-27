// Package tracedbg is a thin Go collector for the trace debugger. It emits the
// NDJSON wire format (docs/wire-format-v1.md) to the trace-collector daemon over
// a Unix socket (or stdout). Spans propagate through context.Context (the Go
// idiom); events/prints capture the caller's file:line via runtime.Caller.
//
//	t.Init(os.Getenv("TRACE_COLLECTOR_SOCK"), "")
//	ctx, done := t.Span(ctx, "charge", map[string]any{"order": 3}); defer done()
//	t.Event(ctx, "INFO", "charging card", nil)
package tracedbg

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"sync"
	"time"
)

type ctxKey struct{}

var spanKey = ctxKey{}

var (
	out        io.Writer
	writeMu    sync.Mutex
	idMu       sync.Mutex
	counter    int64
	sourceRoot string
)

// Init connects the collector. dest is a Unix socket path; if it's empty or
// missing, NDJSON is written to stdout (pipe it into trace-collector).
func Init(dest, producer string) {
	if producer == "" {
		producer = "go/0.1"
	}
	sourceRoot, _ = os.Getwd()
	if dest != "" {
		if _, err := os.Stat(dest); err == nil {
			if c, err := net.Dial("unix", dest); err == nil {
				out = c
			}
		}
	}
	if out == nil {
		out = os.Stdout
	}
	send(map[string]any{"t": "hello", "schema_version": 1, "producer": producer, "source_root": sourceRoot})
}

func send(obj map[string]any) {
	if out == nil {
		return
	}
	b, err := json.Marshal(obj)
	if err != nil {
		return
	}
	writeMu.Lock()
	_, _ = out.Write(append(b, '\n'))
	writeMu.Unlock()
}

func nextID() int64 {
	idMu.Lock()
	counter++
	id := counter
	idMu.Unlock()
	return id
}

func rel(file string) string {
	if r, err := filepath.Rel(sourceRoot, file); err == nil {
		return r
	}
	return file
}

// loc returns (file, line) `skip` frames above loc's own frame.
func loc(skip int) (any, any) {
	_, file, line, ok := runtime.Caller(skip)
	if !ok {
		return nil, nil
	}
	return rel(file), line
}

func spanOf(ctx context.Context) any {
	if v := ctx.Value(spanKey); v != nil {
		return v
	}
	return nil
}

// Span opens a span and returns a child context plus a close function:
//
//	ctx, done := t.Span(ctx, "charge", nil)
//	defer done()
func Span(ctx context.Context, name string, fields map[string]any) (context.Context, func()) {
	id := nextID()
	file, line := loc(2)
	if fields == nil {
		fields = map[string]any{}
	}
	send(map[string]any{"t": "span_open", "span": id, "parent": spanOf(ctx), "name": name,
		"file": file, "line": line, "module": nil, "fields": fields, "ts": time.Now().UnixNano()})
	child := context.WithValue(ctx, spanKey, id)
	return child, func() {
		send(map[string]any{"t": "span_close", "span": id, "ts": time.Now().UnixNano()})
	}
}

// Event records a log event at the caller's location, inside ctx's span.
func Event(ctx context.Context, level, message string, fields map[string]any) {
	file, line := loc(2)
	if fields == nil {
		fields = map[string]any{}
	}
	send(map[string]any{"t": "event", "span": spanOf(ctx), "level": level, "message": message,
		"file": file, "line": line, "module": nil, "fields": fields, "ts": time.Now().UnixNano()})
}

// TPrint is like fmt.Println, but also recorded as a breakpointable PRINT event.
func TPrint(ctx context.Context, args ...any) {
	msg := fmt.Sprint(args...)
	fmt.Println(msg)
	file, line := loc(2)
	send(map[string]any{"t": "event", "span": spanOf(ctx), "level": "PRINT", "message": msg,
		"file": file, "line": line, "module": nil, "fields": map[string]any{}, "ts": time.Now().UnixNano()})
}

// Close flushes and closes the socket. Call before exit.
func Close() {
	if c, ok := out.(io.Closer); ok && out != os.Stdout {
		_ = c.Close()
	}
}
