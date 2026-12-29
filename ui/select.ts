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
