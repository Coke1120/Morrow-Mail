(function () {
  "use strict";

  function createReaderQuestion(doc, { invoke, body, source, find }) {
    const win = doc.defaultView;
    const panel = doc.createElement("section");
    panel.className = "reader-question";
    panel.setAttribute("aria-label", "Ask about this email");
    panel.hidden = true;

    function element(tag, text) {
      const node = doc.createElement(tag);
      if (text) node.textContent = text;
      return node;
    }
    function button(label, action) {
      const node = element("button", label);
      node.type = "button";
      node.className = "ghost";
      node.addEventListener("click", action);
      return node;
    }
    const heading = element("h3", "Ask about this email");
    const review = element("div");
    const question = element("textarea");
    question.maxLength = 600;
    question.rows = 2;
    question.setAttribute("aria-label", "Question about this email");
    const form = element("form");
    const askButton = element("button", "Get answer");
    askButton.type = "submit";
    askButton.disabled = true;
    const closeButton = button("Close", () => close(true));
    const again = button("Review another question", () => {
      const target = origin;
      const text = question.value;
      close();
      if (open(target)) question.value = text;
    });
    again.hidden = true;
    const status = element("p");
    status.setAttribute("role", "status");
    const result = element("div");
    form.append(question, askButton, again, closeButton);
    panel.append(heading, review, form, status, result);

    let active = null;
    let origin = null;
    const bodyChanges = new win.MutationObserver(() => {
      if (active && (!same(active) || (active.sections && !find.matchesReviewedText(active.body, active.sections)))) close();
    });
    function same(session) {
      const current = source();
      return session === active && !!current && ["accountId", "emailId", "bodyEpoch", "format"]
        .every(key => current[key] === session.identity[key]) && body() === session.body && session.body.isConnected;
    }
    function ready() {
      askButton.disabled = !active?.id || active.busy || !question.value.trim();
    }
    function close(restoreFocus = false) {
      const session = active;
      active = null;
      bodyChanges.disconnect();
      if (session) {
        find.clearPassage(session.body);
        Promise.resolve().then(() => invoke("reader-question:cancel", { requestId: session.requestId })).catch(() => {});
      }
      panel.hidden = true;
      panel.remove();
      review.replaceChildren();
      result.replaceChildren();
      question.value = "";
      status.textContent = "";
      ready();
      if (restoreFocus && origin?.isConnected) origin.focus({ preventScroll: true });
      origin = null;
    }
    function showError(message) {
      again.hidden = false;
      status.textContent = message || "Could not answer this question. Check the saved AI connection or try again.";
    }

    function showReview(data, identity) {
      const title = element("p", data.subject);
      const account = element("p", `Source account: ${identity.accountLabel || identity.accountId}`);
      const destination = element("p", `AI destination: ${data.provider} · ${data.destination} · Model: ${data.model}`);
      const disclosure = element("details");
      const amount = data.sections.reduce((size, section) => size + Array.from(section.text).length, 0);
      disclosure.append(element("summary", `Review message text (${amount} characters)`));
      for (const section of data.sections) {
        const item = element("div");
        item.append(element("strong", section.quoted ? "Quoted message text" : "Message text"),
          element("p", section.text));
        disclosure.append(item);
      }
      review.replaceChildren(title, account, destination, disclosure,
        element("p", "Get answer sends your question and the reviewed text to this AI connection."));
    }

    async function prepare(session) {
      try {
        const { success, data, error } = await invoke("reader-question:prepare", {
          accountId: session.identity.accountId,
          emailId: session.identity.emailId,
          bodyEpoch: session.identity.bodyEpoch,
          format: session.identity.format,
          requestId: session.requestId,
        });
        if (!same(session)) return;
        if (!success) return showError(error?.message);
        if (!find.matchesReviewedText(session.body, data.sections)) {
          return showError("The reviewed text differs from what is visible. Try the plain-text version and review again.");
        }
        session.sections = data.sections;
        session.id = data.id;
        showReview(data, session.identity);
        status.textContent = "";
      } catch {
        if (same(session)) showError();
      } finally {
        if (same(session)) ready();
      }
    }

    async function jump(session, passage) {
      if (!same(session)) return;
      try {
        const result = await invoke("reader-question:current", { id: session.id });
        if (!same(session)) return;
        if (result.success && find.highlightPassage(session.body, passage.text, passage.quoted)) return;
        find.clearPassage(session.body);
      } catch {
        if (!same(session)) return;
      }
      showError("This passage is no longer available. Review the current message again.");
      result.replaceChildren();
    }

    function showAnswer(session, answer) {
      if (answer.status === "unsupported" ||
          !answer.passages.every(item => find.locatePassage(session.body, item.text, item.quoted))) {
        status.textContent = "No supported answer in the reviewed text.";
        return;
      }
      if (answer.status === "conflicting") {
        status.textContent = "The reviewed text contains conflicting instructions. Check both passages.";
      } else {
        status.textContent = "Check the supporting passages before acting.";
        result.append(element("h4", "Tentative answer"), element("p", answer.answer));
      }
      for (const item of answer.passages) {
        const quote = element("blockquote", item.text);
        const label = item.quoted ? "Quoted message text" : "Message text";
        result.append(element("p", label), quote, button("Show in message", () => jump(session, item)));
      }
    }

    form.addEventListener("submit", async event => {
      event.preventDefault();
      const session = active;
      if (!session || !same(session) || askButton.disabled) return;
      if (!find.matchesReviewedText(session.body, session.sections)) {
        session.id = null;
        ready();
        return showError("The message text has changed. Review the current message again.");
      }
      session.busy = true;
      ready();
      closeButton.textContent = "Cancel";
      question.readOnly = true;
      result.replaceChildren();
      status.textContent = "Getting an answer…";
      try {
        const reply = await invoke("reader-question:ask", { id: session.id, question: question.value });
        if (!same(session)) return;
        if (reply.success) showAnswer(session, reply.data);
        else showError(reply.error?.message);
      } catch {
        if (same(session)) showError();
      } finally {
        if (same(session)) {
          closeButton.textContent = "Close";
          question.readOnly = false;
          again.hidden = false;
        }
      }
    });
    question.addEventListener("input", ready);
    panel.addEventListener("keydown", event => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      close(true);
    });
    function open(button) {
      const selectedBody = body();
      const identity = source();
      if (!identity || !selectedBody?.isConnected) return false;
      if (active && same(active)) {
        question.focus();
        return true;
      }
      close();
      origin = button;
      const session = active = { identity: { ...identity }, body: selectedBody, requestId: win.crypto.randomUUID() };
      bodyChanges.observe(selectedBody, { childList: true, subtree: true, characterData: true,
        attributes: true, attributeFilter: ["hidden", "open", "class", "style"] });
      question.readOnly = false;
      again.hidden = true;
      closeButton.textContent = "Close";
      status.textContent = "Preparing local source review…";
      selectedBody.before(panel);
      panel.hidden = false;
      question.focus();
      void prepare(session);
      return true;
    }
    async function recheck() {
      const session = active;
      if (!session) return;
      if (!same(session)) return close();
      if (!session.id) return;
      try {
        const reply = await invoke("reader-question:current", { id: session.id });
        if (active === session && !reply.success) close();
      } catch { if (active === session) close(); }
    }

    return { open, close, recheck, retire(requestId) { if (active?.requestId === requestId) close(); } };
  }

  let disposePrevious;
  function mount(pane, controls, body, { identity, current, allowAsk, api }) {
    disposePrevious?.();
    const doc = pane.ownerDocument;
    const win = doc.defaultView;
    if (!win.CSS?.highlights || typeof win.Highlight !== "function") return;
    const ranges = win.morrowReaderFind;
    let search, question;
    const unsubscribe = [];
    const source = () => current() && body.isConnected ? identity : null;
    function openFind() {
      search ||= ranges.createReaderFind(doc);
      search.open(body);
    }
    function openQuestion(node) {
      if (!question) {
        question = createReaderQuestion(doc, {
          invoke: (channel, params) => api.invoke(channel, params), body: () => body, source, find: ranges,
        });
        unsubscribe.push(
          api.on("reader-question:retired", data => question.retire(data?.requestId)),
          api.on("mail:accountsUpdated", question.recheck),
          api.on("mail:emailsUpdated", question.recheck),
          api.on("mail:bodyUpdated", data => {
            if (data?.accountId === identity.accountId && data.emailId === identity.emailId) question.recheck();
          }),
        );
      }
      question.open(node);
    }
    function button(label, act) {
      const node = doc.createElement("button");
      node.type = "button";
      node.className = "ghost";
      node.textContent = label;
      node.addEventListener("click", () => { if (source()) act(node); });
      controls.appendChild(node);
      return node;
    }
    const findButton = button("Find in this email", openFind);
    findButton.setAttribute("aria-keyshortcuts", "Control+f Meta+f");
    const askButton = allowAsk && button("Ask about this email", openQuestion);
    function onKey(event) {
      if (event.defaultPrevented || event.key.toLowerCase() !== "f" || !(event.metaKey || event.ctrlKey) ||
          event.altKey || event.shiftKey || doc.querySelector("dialog[open]") || !body.getClientRects().length ||
          (!pane.contains(event.target) && event.target.closest?.("input, textarea, [contenteditable=true]")) || !source()) return;
      event.preventDefault();
      event.stopPropagation();
      openFind();
    }
    doc.addEventListener("keydown", onKey, true);
    const removal = new win.MutationObserver(() => {
      if (!body.isConnected || !pane.contains(body) || !current()) dispose();
    });
    removal.observe(pane, { subtree: true, childList: true });
    function dispose() {
      removal.disconnect();
      doc.removeEventListener("keydown", onKey, true);
      for (const off of unsubscribe) off?.();
      search?.close();
      question?.close();
      findButton.remove();
      if (askButton) askButton.remove();
      disposePrevious = null;
    }
    disposePrevious = dispose;
  }

  window.morrowReaderQuestion = { createReaderQuestion, mount };
})();
