"use strict";

const { isNativeError } = require("node:util").types;

const OWNERS = new Set(["bus", "main", "reader", "compose", "translate", "aiSetup", "receiptPdf"]);

function payloadShape(channel, args) {
  if (args.length === 0) return "none";
  if (args.length !== 1) throw new TypeError("Invalid payload");
  const [value] = args;
  if (value == null) return "empty";
  if (typeof value === "string") return "string";
  if (typeof value !== "object" || Object.getPrototypeOf(value) !== Object.prototype) return "other";
  if (["host:updatePrepared", "app:quitScheduledShown", "app:quitScheduledChoice"].includes(channel) &&
      typeof value.nonce === "string") {
    if (channel === "host:updatePrepared" && typeof value.ok === "boolean") return "updatePreparation";
    if (channel === "app:quitScheduledShown") return "quitShown";
    if (channel === "app:quitScheduledChoice" && ["quit", "stay", "view"].includes(value.choice)) return "quitChoice";
  }
  return "object";
}

// The host binds one adapter per authenticated top-level document. ownsEvent
// must verify the Electron sender/frame; isCurrent and dispose invalidate the
// binding at navigation or destruction, including during an async decision.
// decide transports metadata to the Rust dispatcher. handlers retain the real
// Electron event and original structured-clone args, plus existing host gates.
function bindRustIpc({ window, isCurrent, ownsEvent, decide, handlers }) {
  let disposed = false;
  const subscriptions = new Set();
  const current = () => !disposed && isCurrent();
  const authorized = event => current() && ownsEvent(event);

  async function route(operation, channel, payload) {
    if (typeof channel !== "string" || channel.length > 180) {
      return { rejection: "unsupportedChannel" };
    }
    return decide({ request: "route", window, operation, channel, payload });
  }

  async function dispatch(operation, event, channel, args) {
    if (!authorized(event)) throw new Error("Unsupported channel");
    const decision = await route(operation, channel, payloadShape(channel, args));
    if (!authorized(event)) throw new Error("Unsupported channel");
    if (decision?.rejection === "invalidPayload") throw new TypeError("Invalid payload");
    const owner = decision?.owner;
    if (!OWNERS.has(owner)) throw new Error("Unsupported channel");
    const handle = handlers[owner]?.[operation];
    if (typeof handle !== "function") throw new Error("Unsupported channel");
    return handle(event, channel, ...args);
  }

  return {
    invoke: (event, channel, ...args) => dispatch("invoke", event, channel, args),
    send: (event, channel, ...args) => dispatch("send", event, channel, args),
    subscribe(event, channel, handler) {
      if (!authorized(event) || typeof handler !== "function") return () => {};
      const subscription = { channel, handler };
      subscription.admitted = route("subscribe", channel, "none")
        .then(decision => decision?.owner === "event" && authorized(event))
        .catch(() => false);
      subscriptions.add(subscription);
      subscription.admitted.then(admitted => { if (!admitted) subscriptions.delete(subscription); });
      return () => { subscriptions.delete(subscription); };
    },
    async publish(channel, data) {
      // Publishers address this document's adapter, never all subscribers
      // across windows. Only subscriptions present when published may receive.
      const targets = [...subscriptions].filter(subscription => subscription.channel === channel);
      await Promise.all(targets.map(async subscription => {
        if (await subscription.admitted && current() && subscriptions.has(subscription)) {
          subscription.handler(data);
        }
      }));
    },
    dispose() {
      disposed = true;
      subscriptions.clear();
    },
  };
}

// Use only after the feature has selected a public error with the standard
// envelope. Existing Electron replies and transport rejections pass through.
function normalizeRustIpcError(decide, error) {
  if (isNativeError(error)) {
    const { code, message, status, retryable } = error;
    return decide({ request: "normalizeError", error: { code, message, status, retryable } });
  }
  return decide({ request: "normalizeError", error: error ?? null });
}

module.exports = { bindRustIpc, normalizeRustIpcError };
