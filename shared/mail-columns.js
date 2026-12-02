(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowMailColumns = api;
})(typeof window === "object" ? window : globalThis, function () {
  const defaults = ["star", "date", "recipient", "sender", "subject"];
  const available = [...defaults, "location"];
  function normalize(value) {
    const order = [];
    for (const key of Array.isArray(value) ? value : []) if (available.includes(key) && !order.includes(key)) order.push(key);
    // Preserve the old Date position and the relative order of existing columns.
    if (!order.includes("star")) order.unshift("star");
    return order.concat(defaults.filter(key => !order.includes(key)));
  }
  function move(order, source, target, after = false) {
    const current = normalize(order);
    if (!current.includes(source) || !current.includes(target) || source === target) return current;
    const next = current.filter(key => key !== source);
    next.splice(next.indexOf(target) + (after ? 1 : 0), 0, source);
    return next;
  }
  // Subject remains visible so corrupt settings cannot produce an empty list.
  function normalizeHidden(value) {
    return available.filter(key => key !== "subject" && Array.isArray(value) && value.includes(key));
  }
  function visible(order, hidden) {
    const excluded = normalizeHidden(hidden);
    return normalize(order).filter(key => !excluded.includes(key));
  }
  const widthBounds = Object.freeze({ star: Object.freeze([32, 120]), date: Object.freeze([80, 360]),
    recipient: Object.freeze([100, 640]), sender: Object.freeze([100, 640]), subject: Object.freeze([140, 1200]), location: Object.freeze([100, 640]) });
  function normalizeWidths(value) {
    const widths = {};
    if (!value || typeof value !== "object" || Array.isArray(value)) return widths;
    for (const key of available) {
      if (!Object.hasOwn(value, key) || typeof value[key] !== "number" || !Number.isFinite(value[key])) continue;
      const [min, max] = widthBounds[key];
      widths[key] = Math.max(min, Math.min(max, Math.round(value[key])));
    }
    return widths;
  }
  return { defaults, available, normalize, move, normalizeHidden, visible, widthBounds, normalizeWidths };
});
