// Go order pipeline — the same story as examples/demo.rs, from Go, to prove
// another language flows through the unchanged debugger + UI.
//
//	trace-collector --db go.db --socket /tmp/trace.sock &
//	TRACE_COLLECTOR_SOCK=/tmp/trace.sock go run ./demo    # from collectors/go
package main

import (
	"context"
	"fmt"
	"os"

	t "tracedbg"
)

func validate(ctx context.Context, order int) {
	ctx, done := t.Span(ctx, "validate", map[string]any{"order": order})
	defer done()
	t.Event(ctx, "INFO", "checking inventory", nil)
	t.TPrint(ctx, fmt.Sprintf("order %d: 3 items in stock", order))
}

func callGateway(ctx context.Context, order, amountCents int) bool {
	ctx, done := t.Span(ctx, "call_gateway", map[string]any{"order": order})
	defer done()
	t.Event(ctx, "INFO", "contacting payment gateway", map[string]any{"amount_cents": amountCents})
	approved := order%3 != 0
	if approved {
		t.Event(ctx, "INFO", "gateway approved", nil)
	} else {
		t.Event(ctx, "WARN", "gateway declined", map[string]any{"code": "insufficient_funds"})
	}
	return approved
}

func charge(ctx context.Context, order int) bool {
	ctx, done := t.Span(ctx, "charge", map[string]any{"order": order})
	defer done()
	amountCents := 1999 + order*100
	t.Event(ctx, "INFO", "charging card", map[string]any{"amount_cents": amountCents})
	ok := callGateway(ctx, order, amountCents)
	result := "succeeded"
	if !ok {
		result = "FAILED"
	}
	t.TPrint(ctx, fmt.Sprintf("order %d: charge %s", order, result))
	return ok
}

func ship(ctx context.Context, order int) {
	ctx, done := t.Span(ctx, "ship", map[string]any{"order": order})
	defer done()
	t.Event(ctx, "INFO", "printing shipping label", nil)
	t.TPrint(ctx, fmt.Sprintf("order %d: shipped", order))
}

func processOrder(ctx context.Context, order int) {
	ctx, done := t.Span(ctx, "process_order", map[string]any{"order": order})
	defer done()
	t.Event(ctx, "INFO", "received order", nil)
	validate(ctx, order)
	if charge(ctx, order) {
		ship(ctx, order)
		t.Event(ctx, "INFO", "order complete", nil)
	} else {
		t.Event(ctx, "WARN", "order canceled — payment failed", nil)
	}
}

func main() {
	t.Init(os.Getenv("TRACE_COLLECTOR_SOCK"), "")
	ctx := context.Background()
	for _, order := range []int{1, 2, 3} {
		processOrder(ctx, order)
	}
	t.Close()
}
