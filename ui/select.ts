// Which rows are selected after a click or key press, the same way for both.
export function pick<T>(order: T[], selected: Set<T>, anchor: T | null, target: T, shift: boolean, toggle: boolean) {
  // A row that has since been deleted can't be extended from.
  const from = anchor !== null && order.includes(anchor) ? anchor : target;
  if (shift) {
    const [a, b] = [order.indexOf(from), order.indexOf(target)].sort((x, y) => x - y);
    return { selected: new Set(order.slice(a, b + 1)), anchor: from };
  }
  if (!toggle) return { selected: new Set([target]), anchor: target };
  const next = new Set(selected);
  if (!next.delete(target)) next.add(target);
  return { selected: next, anchor: target };
}

// Each selected row one step up (-1) or down (1). Ones already at that end stay together there.
export function step<T>(order: T[], selected: Set<T>, by: -1 | 1) {
  const next = by < 0 ? [...order] : [...order].reverse();
  for (let i = 1; i < next.length; i++) {
    if (selected.has(next[i]) && !selected.has(next[i - 1])) [next[i - 1], next[i]] = [next[i], next[i - 1]];
  }
  return by < 0 ? next : next.reverse();
}

// The dragged rows, kept in their order, put before or after the one they were dropped on.
export function move<T>(order: T[], dragged: Set<T>, target: T, after: boolean) {
  if (dragged.has(target)) return order;
  const rest = order.filter((row) => !dragged.has(row));
  rest.splice(rest.indexOf(target) + Number(after), 0, ...order.filter((row) => dragged.has(row)));
  return rest;
}

// `all` with the rows that are in `shown` rearranged as they are there, and the rest where they were.
export function refill<T>(all: T[], shown: T[]) {
  const moving = new Set(shown);
  let next = 0;
  return all.map((row) => (moving.has(row) ? shown[next++] : row));
}
