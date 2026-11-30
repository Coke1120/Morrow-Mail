(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowMailChips = api;
})(typeof window === "object" ? window : globalThis, function () {
  const aggregate = Object.freeze([
    ["inbox", "Inbox"], ["sent", "Sent"], ["drafts", "Drafts"], ["unread", "Unread"], ["starred", "Starred"],
  ].map(([id, label]) => Object.freeze({ id, label })));
  const strips = new WeakMap();

  function render(strip, items, current, scope, select) {
    const key = JSON.stringify([scope, items.map(({ id, label, name }) => [id, label, name])]);
    let state = strips.get(strip);
    if (!state || state.key !== key) {
      const document = strip.ownerDocument;
      const buttons = items.map(({ id, label, name }) => {
        const button = document.createElement("button");
        button.type = "button";
        button.className = "chip";
        button.textContent = label;
        if (name && name !== label) button.title = name;
        button.addEventListener("click", () => strips.get(strip).select(id));
        return button;
      });
      state = { key, buttons, select };
      strips.set(strip, state);
      strip.replaceChildren(...buttons);
    }
    state.select = select;
    strip.hidden = items.length === 0;
    items.forEach(({ id }, index) => {
      const button = state.buttons[index];
      if (id === current) button.setAttribute("aria-current", "true");
      else button.removeAttribute("aria-current");
    });
  }

  return { aggregate, render };
});
