// Node order pipeline — the same story as examples/demo.rs, from Node.js, to
// prove another language flows through the unchanged debugger + UI.
//
//   trace-collector --db node.db --socket /tmp/trace.sock &
//   TRACE_COLLECTOR_SOCK=/tmp/trace.sock node collectors/node/demo.js
'use strict';
const t = require('./tracedbg');

const validate = (order) =>
  t.span('validate', () => {
    t.event('INFO', 'checking inventory');
    t.tprint(`order ${order}: 3 items in stock`);
  }, { order });

const callGateway = (order, amountCents) =>
  t.span('call_gateway', () => {
    t.event('INFO', 'contacting payment gateway', { amount_cents: amountCents });
    const approved = order % 3 !== 0;
    if (approved) t.event('INFO', 'gateway approved');
    else t.event('WARN', 'gateway declined', { code: 'insufficient_funds' });
    return approved;
  }, { order });

const charge = (order) =>
  t.span('charge', () => {
    const amountCents = 1999 + order * 100;
    t.event('INFO', 'charging card', { amount_cents: amountCents });
    const ok = callGateway(order, amountCents);
    t.tprint(`order ${order}: charge ${ok ? 'succeeded' : 'FAILED'}`);
    return ok;
  }, { order });

const ship = (order) =>
  t.span('ship', () => {
    t.event('INFO', 'printing shipping label');
    t.tprint(`order ${order}: shipped`);
  }, { order });

const processOrder = (order) =>
  t.span('process_order', () => {
    t.event('INFO', 'received order');
    validate(order);
    if (charge(order)) {
      ship(order);
      t.event('INFO', 'order complete');
    } else {
      t.event('WARN', 'order canceled — payment failed');
    }
  }, { order });

async function main() {
  t.init(process.env.TRACE_COLLECTOR_SOCK);
  for (const order of [1, 2, 3]) processOrder(order);
  await t.close();
}

main();
