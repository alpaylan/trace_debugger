"""Python order pipeline — the same story as examples/demo.rs, but from Python,
to prove a non-Rust language flows through the unchanged debugger + UI.

    trace-collector --db py.db --socket /tmp/trace.sock &
    TRACE_COLLECTOR_SOCK=/tmp/trace.sock python collectors/python/demo.py
"""
import os
import time
import tracedbg as t


def pause():
    time.sleep(float(os.environ.get("DEMO_DELAY_MS", "0")) / 1000)


@t.instrument
def validate(order):
    t.event("INFO", "checking inventory")
    pause()
    t.tprint(f"order {order}: 3 items in stock")
    pause()


@t.instrument
def call_gateway(order, amount_cents):
    t.event("INFO", "contacting payment gateway", amount_cents=amount_cents)
    pause()
    approved = order % 3 != 0
    if approved:
        t.event("INFO", "gateway approved")
    else:
        t.event("WARN", "gateway declined", code="insufficient_funds")
    pause()
    return approved


@t.instrument
def charge(order):
    amount_cents = 1999 + order * 100
    t.event("INFO", "charging card", amount_cents=amount_cents)
    pause()
    ok = call_gateway(order, amount_cents)
    t.tprint(f"order {order}: charge {'succeeded' if ok else 'FAILED'}")
    pause()
    return ok


@t.instrument
def ship(order):
    t.event("INFO", "printing shipping label")
    pause()
    t.tprint(f"order {order}: shipped")
    pause()


@t.instrument
def process_order(order):
    t.event("INFO", "received order")
    pause()
    validate(order)
    if charge(order):
        ship(order)
        t.event("INFO", "order complete")
    else:
        t.event("WARN", "order canceled — payment failed")
    pause()


def main():
    t.init(dest=os.environ.get("TRACE_COLLECTOR_SOCK"))
    for order in (1, 2, 3):
        process_order(order)
    time.sleep(0.2)  # let the socket flush


if __name__ == "__main__":
    main()
