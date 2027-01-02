const assert = (condition, message) => { if (!condition) throw new Error(message); };
const wait = async (predicate, message, steps = 240) => {
  for (let i = 0; i < steps; i++) {
    const value = await predicate();
    if (value) return value;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  const text = typeof message === "function" ? message() : message;
  throw new Error(text);
};
const nextPaint = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
const currentOverlayHost = () => {
  const modals = [...document.querySelectorAll("dialog[open]")].sort(
    (a, b) => Number(a.style?.getPropertyValue("--wk-modal-z") || 0) - Number(b.style?.getPropertyValue("--wk-modal-z") || 0),
  );
  return modals.at(-1) ?? document.body;
};
const settleAnimations = async (el) => {
  if (!el) return;
  await wait(
    () => !(el.getAnimations?.() || []).some(a => a.playState === "running"),
    `Animations did not settle on #${el.id || "element"}`,
    60,
  );
  await nextPaint();
};
const assertSmokeTargetVisible = (el, label) => {
  assert(!el.closest?.("[inert]"), `${label} is inside an inert subtree`);
  const rect = el.getBoundingClientRect();
  const cx = rect.left + rect.width / 2;
  const cy = rect.top + rect.height / 2;
  assert(rect.width > 0 && rect.height > 0, `${label} has zero bounds`);
  const hit = document.elementFromPoint(cx, cy);
  assert(hit && el.contains(hit), `${label} obscured at (${cx}, ${cy}) by ${hit?.tagName}#${hit?.id}`);
  return { x: cx, y: cy };
};
const clickInjectedSmokeTarget = async (el, label, onVerified) => {
  let clicked = false;
  el.addEventListener("click", () => { clicked = true; });
  const mountAndMeasure = async () => {
    const host = currentOverlayHost();
    await settleAnimations(host);
    if (el.parentElement !== host) host.appendChild(el);
    await nextPaint();
    return assertSmokeTargetVisible(el, label);
  };
  try {
    const point = await mountAndMeasure();
    const clickRes = await morrow.invoke("live:smokeWindowAction", {
      action: "smokeClickPoint",
      x: point.x,
      y: point.y,
    });
    assert(clickRes?.ok === true, `smokeClickPoint failed for ${label}: ${JSON.stringify(clickRes)}`);
    await wait(() => clicked, `${label} did not receive DOM click`, 40).catch(async () => {
      const retryPoint = await mountAndMeasure();
      const retryRes = await morrow.invoke("live:smokeWindowAction", {
        action: "smokeClickPoint",
        x: retryPoint.x,
        y: retryPoint.y,
      });
      assert(retryRes?.ok === true, `smokeClickPoint retry failed for ${label}: ${JSON.stringify(retryRes)}`);
      await wait(() => clicked, `${label} did not receive DOM click after retry`, 40);
    });
    if (onVerified) await onVerified();
  } finally {
    el.remove();
  }
};
const rejection = (channel, payload) => morrow.invoke(channel, payload).then(
  () => "", error => error.message,
);

if (location.search === "?role=reader") {
  const seed = await morrow.pullReaderSeed();
  if (seed?.accountId === "__morrow_local__") {
    assert(typeof seed?.messageId === "string" && seed.messageId.startsWith("local-message:"), "Live local Reader seed mismatch");
    const localOpened = await morrow.invoke("mail:openEmail", { accountId: "__morrow_local__", emailId: seed.messageId });
    assert(localOpened?.success === true && localOpened.data?.email?.subject?.includes("Local Reader Smoke"),
      `Live local Reader openEmail failed: ${JSON.stringify(localOpened)}`);

    const bogusPath = await morrow.invoke("live:smokeWindowAction", {
      action: "smokeScratchPath",
      filename: "bogus-bypass.eml",
    });
    assert(typeof bogusPath === "string" && bogusPath.endsWith("bogus-bypass.eml"),
      `Failed to resolve scratch bogus path: ${JSON.stringify(bogusPath)}`);
    const savedRes = await morrow.invoke("mail:exportLocalMessage", {
      accountId: "__morrow_local__",
      emailId: seed.messageId,
      filename: "reader-saved.eml",
      filePath: bogusPath,
      destination: bogusPath,
      path: bogusPath,
    });
    assert(savedRes?.success === true && savedRes.data?.saved === true,
      `Reader mail:exportLocalMessage failed: ${JSON.stringify(savedRes)}`);

    const cancelRes = await morrow.invoke("mail:exportLocalMessage", {
      accountId: "__morrow_local__",
      emailId: seed.messageId,
      filename: "reader-cancelled.eml",
      filePath: bogusPath,
      destination: bogusPath,
      path: bogusPath,
    });
    assert(cancelRes?.success === true && cancelRes.data?.cancelled === true,
      `Reader cancelled mail:exportLocalMessage failed: ${JSON.stringify(cancelRes)}`);

    const preCancelledRes = await morrow.invoke("mail:exportLocalMessage", {
      accountId: "__morrow_local__",
      emailId: seed.messageId,
      cancelled: true,
      filePath: bogusPath,
      destination: bogusPath,
      path: bogusPath,
    });
    assert(preCancelledRes?.success === true && preCancelledRes.data?.cancelled === true,
      `Reader pre-cancelled mail:exportLocalMessage failed: ${JSON.stringify(preCancelledRes)}`);

    assert(
      await rejection("mail:exportLocalMbox", { accountId: "__morrow_local__", action: "save", folderId: "local-folder:archive" }) === "Unsupported channel",
      "Reader admitted mail:exportLocalMbox",
    );

    const mismatchErr = await rejection("mail:exportLocalMessage", {
      accountId: "__morrow_local__",
      emailId: "local-message:mismatch",
      filename: "reader-mismatch.eml",
    });
    assert(mismatchErr === "Unknown message",
      `Reader mail:exportLocalMessage accepted mismatched emailId: ${JSON.stringify(mismatchErr)}`);

    return "Live local Reader Save EML passed";
  }
  assert(seed?.accountId === "syn-live" && seed?.messageId === "msg-1", "Live Reader seed mismatch");
  const opened = await morrow.invoke("mail:openEmail", { accountId: "syn-live", emailId: "msg-1" });
  assert(opened?.success === true && opened.data?.email?.subject?.includes("Quarterly Invoice") &&
    opened.data?.isThread === false && opened.data?.threadMessages?.length === 0,
    "Live Reader openEmail or thread isolation failed");
  assert(await rejection("mail:openEmail", { accountId: "syn-live", emailId: "msg-2" }) === "Unknown message",
    "Reader allowed cross-seed openEmail");
  assert(await rejection("mail:prepareSummary", { reqId: "r-x", accountId: "syn-live", emailId: "msg-2", bodyEpoch: 0 }) === "Unknown message",
    "Reader allowed cross-seed prepareSummary");
  assert(await rejection("reader:copyLocalMessageLink", { accountId: "syn-live", messageId: "msg-2" }) === "Unknown message",
    "Reader allowed cross-seed copyLocalMessageLink");
  assert(await rejection("config:setTheme", "light") === "Unsupported channel", "Reader admitted settings write");
  assert(await rejection("mail:send", {}) === "Unsupported channel", "Reader admitted mail:send");
  const spoofedLink = await morrow.invoke("reader:copyLocalMessageLink", {
    accountId: "syn-live", messageId: "msg-1", proof: "a1".repeat(32),
  });
  assert(spoofedLink?.ok === false, "Reader accepted untrusted caller proof");
  const staleLink = await morrow.invoke("reader:copyLocalMessageLink", {
    accountId: "syn-live", messageId: "msg-1", bodyEpoch: 1,
  });
  assert(staleLink?.ok === false, "Reader accepted stale bodyEpoch local link");
  const goodLink = await morrow.invoke("reader:copyLocalMessageLink", {
    accountId: "syn-live",
    messageId: "msg-1",
    bodyEpoch: 0,
  });
  assert(
    goodLink?.ok === true && Object.keys(goodLink).length === 1,
    "Reader copyLocalMessageLink must return strictly { ok: true }",
  );
  const smokeCopied = await morrow.invoke("live:smokeWindowAction", { action: "readClipboard" });
  assert(
    typeof smokeCopied === "string" && smokeCopied.startsWith("morrow-message://open/v1/"),
    "Reader failed host-derived local link AEAD sealing/validation in smoke clipboard",
  );
  assert(
    await rejection("reader:copyLocalMessageLink", {
      accountId: "syn-live",
      messageId: "msg-1",
      link: smokeCopied,
    }) === "Unknown message",
    "Reader allowed link parameter on copyLocalMessageLink",
  );
  assert(
    await rejection("reader:open", { link: smokeCopied }) === "Unsupported channel",
    "Reader admitted reader:open",
  );
  await morrow.invoke("reader:clearLocalMessageLink");
  if ((await morrow.invoke("reader:smokeStatus")) === 4) {
    const arrangedOpen = await morrow.arrangeReaderPair();
    assert(
      arrangedOpen?.ok === true,
      `reader:arrangePair should succeed while Reader is open: ${JSON.stringify(arrangedOpen)}`,
    );
    const pairFrames = await morrow.invoke("live:smokeWindowAction", { action: "windowFrames" });
    assert(
      pairFrames?.main
        && pairFrames?.reader
        && pairFrames.main.width > 0
        && pairFrames.reader.width > 0
        && pairFrames.main.x + pairFrames.main.width <= pairFrames.reader.x + 1
        && Math.abs(pairFrames.main.height - pairFrames.reader.height) <= 1,
      `Side-by-side reader frames overlapped or invalid: ${JSON.stringify(pairFrames)}`,
    );
    const readerChrome = await morrow.invoke("live:smokeWindowAction", { action: "inspectWindowChrome" });
    assert(
      readerChrome?.reader?.appearance === "NSAppearanceNameDarkAqua"
        && readerChrome?.reader?.backgroundColorHex === "#141414"
        && readerChrome?.reader?.contentMinSize?.width > 0
        && readerChrome?.reader?.contentMinSize?.width <= 520
        && readerChrome?.reader?.contentMinSize?.height > 0
        && readerChrome?.reader?.contentMinSize?.height <= 420
        && readerChrome?.reader?.fullSizeContentView === false
        && readerChrome?.reader?.titlebarAppearsTransparent === false
        && readerChrome?.reader?.titleVisibility === "visible",
      `Reader window appearance/titlebar/minSize mismatch: ${JSON.stringify(readerChrome)}`,
    );
    assert(
      document.documentElement.dataset.macosTitlebar === undefined,
      `Auxiliary Reader must not set data-macos-titlebar, got ${JSON.stringify(document.documentElement.dataset.macosTitlebar)}`,
    );
    assert(
      window.webkit?.messageHandlers?.morrowTitlebar === undefined,
      "Auxiliary Reader must not expose morrowTitlebar script message handler",
    );
    await morrow.invoke("live:smokeWindowAction", {
      action: "saveReaderBounds",
      width: 780,
      height: 520,
    });
    window.close();
  }
  return "Live Reader passed";
}

if (location.search === "?role=compose") {
  assert(
    document.documentElement.dataset.macosTitlebar === undefined,
    `Auxiliary Compose must not set data-macos-titlebar, got ${JSON.stringify(document.documentElement.dataset.macosTitlebar)}`,
  );
  assert(
    window.webkit?.messageHandlers?.morrowTitlebar === undefined,
    "Auxiliary Compose must not expose morrowTitlebar script message handler",
  );
  const seed = await morrow.pullComposeSeed();
  if (seed?.subject === "Reader email link") {
    await wait(() => $("compose")?.open && !state.composeInitializing, "Email-link Compose did not open", 80);
    assert($("compose-to").value === "team@example.invalid"
      && $("compose-subject").value === seed.subject
      && $("compose-body").value === "Hello from the Reader",
    "Email-link Compose did not populate the editable fields");
    morrow.on("compose:requestClose", () => morrow.allowComposeClose());
    await morrow.setComposeTitle("Reader email link ready");
    return "Live email-link Compose passed";
  }
  if (seed?.title === "New message") {
    await wait(() => document.getElementById("compose")?.open === true, "New Mail compose UI did not open", 80);
    morrow.on("compose:requestClose", () => {
      morrow.allowComposeClose();
    });
    await morrow.setComposeTitle("New Mail Menu Ready");
    return "Live New Mail Compose passed";
  }
  assert(
    seed?.subject === "Live Compose Assist" || seed?.subject === "Live Compose Upload",
    "Live Compose seed mismatch",
  );
  await wait(
    () => document.getElementById("compose")?.open === true && !state.composeInitializing && !document.getElementById("compose-attach")?.disabled,
    "Standalone Compose dialog did not finish initializing",
    80,
  );
  assert(await rejection("config:setTheme", "light") === "Unsupported channel", "Compose admitted settings write");

  const emptySel = await morrow.invoke("compose:translateSelection", {
    action: "prepare", text: "   ", source: "auto", target: "en",
  });
  assert(emptySel?.ok === false && emptySel.message.includes("1–3,000"), "Compose translateSelection allowed blank text");

  const sameLang = await morrow.invoke("compose:translateSelection", {
    action: "prepare", text: "Hello world", source: "en", target: "en",
  });
  assert(sameLang?.ok === false && sameLang.message.includes("different target language"), "Compose translateSelection allowed same language");

  const validSel = await morrow.invoke("compose:translateSelection", {
    action: "prepare", text: "Hello world", source: "auto", target: "zh-Hant",
  });
  assert(validSel?.ok === false && validSel.message === "Set up a saved AI connection first." && validSel.validatedTarget === "zh-Hant",
    "Compose translateSelection boundary mismatch");

  const draftEvents = [];
  const offDraft = morrow.on("aiDraftWrite:event", event => draftEvents.push(event));
  const badDraft = await morrow.invoke("aiDraftWrite:start", { reqId: "compose-bad", body: { mode: "reply" } });
  assert(badDraft?.success === false && badDraft.error?.code === "invalid-draft-body", "Compose draft validation failed");

  const okDraft = await morrow.invoke("aiDraftWrite:start", {
    reqId: "compose-1",
    body: { mode: "custom", user_prompt: "Confirm invoice #42. " + "x".repeat(5000) },
  });
  assert(okDraft?.success === true && okDraft.data?.reqId === "compose-1", "Compose >4KB draft start failed");
  const cancelDraft = await morrow.invoke("aiDraftWrite:cancel", { reqId: "compose-1" });
  assert(cancelDraft?.success === true && cancelDraft.cancelled === true, "Compose draft cancel failed");
  await wait(() => draftEvents.some(e => e.reqId === "compose-1" && e.type === "error"), "Compose draft cancel event missing");
  offDraft();

  morrow.on("compose:requestClose", () => {
    morrow.allowComposeClose();
  });
  const settleComposeAttachReady = async () => {
    await settleAnimations(document.getElementById("compose"));
    document.getElementById("compose-attach")?.scrollIntoView({ block: "center", inline: "center" });
    await nextPaint();
  };
  if (seed?.subject === "Live Compose Upload") {
    await settleComposeAttachReady();
    await morrow.setComposeTitle("Live Compose Upload Ready");
    await wait(() => {
      const err = document.querySelector("#compose-attach-error")?.textContent?.trim() || "";
      const pending = typeof composeFilesPending === "function" ? composeFilesPending() : false;
      const files = document.querySelectorAll("#compose-attachments li.compose-file");
      if (!pending && err) {
        throw new Error(`Unexpected compose attach error: ${err}`);
      }
      return !pending
        && document.querySelectorAll("#compose-attachments li").length === 1
        && files.length === 1
        && !!files[0].querySelector(".name")?.textContent;
    }, () => {
      const err = document.querySelector("#compose-attach-error")?.textContent?.trim() || "";
      const html = document.querySelector("#compose-attachments")?.innerHTML || "";
      return `Compose #compose-attach did not attach file (err=${err}, list=${html})`;
    }, 120);
    const errText = document.querySelector("#compose-attach-error")?.textContent?.trim() || "";
    assert(!errText, `Unexpected compose attach error: ${errText}`);
    const attachedName = document.querySelector("#compose-attachments li.compose-file .name")?.textContent || "";
    assert(attachedName === "README.md", `Expected README.md in #compose-attachments, got ${attachedName}`);
    const attachedMeta = state.composeAttachments?.[0];
    assert(attachedMeta?.storageUrl?.startsWith("local:") && attachedMeta.size > 0,
      `Missing compose attachment metadata: ${JSON.stringify(attachedMeta)}`);
    const fetchedReadme = await morrow.invoke("mail:fetchAttachmentBytes", { storageUrl: attachedMeta.storageUrl });
    assert(fetchedReadme?.success === true && fetchedReadme.data instanceof Uint8Array &&
      fetchedReadme.data.byteLength === attachedMeta.size,
      `mail:fetchAttachmentBytes failed for README.md: ${JSON.stringify(fetchedReadme?.error || fetchedReadme?.success)}`);

    const chunkedLen = 131077;
    const chunkedBytes = new Uint8Array(chunkedLen);
    for (let i = 0; i < chunkedLen; i += 1) chunkedBytes[i] = (i * 31 + 7) & 255;
    const chunkedUp = await morrow.invoke("mail:uploadAttachment", {
      filename: "chunked-compose.bin",
      mimeType: "application/octet-stream",
      fileBytes: chunkedBytes,
    });
    assert(chunkedUp?.success === true && chunkedUp.data?.size === chunkedLen &&
      chunkedUp.data?.storageUrl?.startsWith("local:"),
      `Compose >64KB Uint8Array upload failed: ${JSON.stringify(chunkedUp)}`);
    const fetchedChunked = await morrow.invoke("mail:fetchAttachmentBytes", { storageUrl: chunkedUp.data.storageUrl });
    assert(fetchedChunked?.success === true && fetchedChunked.data instanceof Uint8Array &&
      fetchedChunked.data.byteLength === chunkedLen,
      "Compose >64KB Uint8Array fetch length mismatch");
    for (let i = 0; i < chunkedLen; i += 4093) {
      assert(fetchedChunked.data[i] === chunkedBytes[i], `Byte mismatch at offset ${i}`);
    }

    const capBytes = 25 * 1024 * 1024;
    const maxUpload = new Uint8Array(capBytes);
    maxUpload[0] = 0xde;
    maxUpload[1] = 0xad;
    maxUpload[capBytes - 2] = 0xbe;
    maxUpload[capBytes - 1] = 0xef;
    const maxUp = await morrow.invoke("mail:uploadAttachment", {
      filename: "exact-25mib.bin",
      mimeType: "application/octet-stream",
      fileBytes: maxUpload,
    });
    assert(maxUp?.success === true && maxUp.data?.size === capBytes &&
      maxUp.data?.storageUrl?.startsWith("local:"),
      `Compose 25 MiB Uint8Array upload failed: ${JSON.stringify(maxUp)}`);

    const overUpload = new Uint8Array(capBytes + 1);
    const overUp = await morrow.invoke("mail:uploadAttachment", {
      filename: "over-25mib.bin",
      mimeType: "application/octet-stream",
      fileBytes: overUpload,
    });
    assert(overUp?.success === false && overUp.error?.code === "too-large",
      `Expected too-large for 25 MiB + 1 upload, got ${JSON.stringify(overUp)}`);

    await morrow.setComposeTitle("Live Compose Upload Passed");
    return "Live Compose Upload passed";
  }
  await settleComposeAttachReady();
  await morrow.setComposeTitle("Live Compose Ready");
  return "Live Compose passed";
}

if (location.search === "?role=translate") {
  assert(
    document.documentElement.dataset.macosTitlebar === undefined,
    `Auxiliary Translate must not set data-macos-titlebar, got ${JSON.stringify(document.documentElement.dataset.macosTitlebar)}`,
  );
  assert(
    window.webkit?.messageHandlers?.morrowTitlebar === undefined,
    "Auxiliary Translate must not expose morrowTitlebar script message handler",
  );
  const snap = await morrow.pullTranslateSeed();
  assert(snap?.reqId === "live-tr-win", "Live Translate seed mismatch");
  window.close();
  return "Live Translate passed";
}

// Main window checks
assert(document.title === "Morrow Mail", "Expected real renderer");
await wait(() => typeof notificationShellReady !== "undefined" && notificationShellReady, "Renderer did not boot");

const bootState = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
if (bootState?.coldStartLinkCount > 0) {
  assert(bootState.pasteboardUnchanged === true, "Cold-start smoke mutated host pasteboard");
  assert(localStorage.getItem("morrow.smokeEphemeral") === null,
    "Smoke run leaked localStorage across restarts instead of using nonPersistentDataStore");
  if (bootState.readerOpen) {
    assert(bootState.lastReaderKeepUnread === true, "Cold-start morrow-message link must keepUnread");
    assert(bootState.linkNoticeCount === 0, "Valid cold-start link emitted unexpected notice");
    await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 1,
      "Cold-start morrow-message Reader did not close", 320);
    const recoveredState = await morrow.invoke("host:updateGetState");
    assert(
      typeof recoveredState?.error === "string" && recoveredState.error.includes("Recovered interrupted update swap"),
      "Startup journal recovery diagnostic missing from host:updateGetState",
    );
    return "Live cold-start URL and journal recovery passed";
  }
  assert(
    bootState.lastLinkNotice === "That local message link is unavailable." && bootState.linkNoticeCount === 1,
    "Invalid cold-start morrow-message link did not emit generic unavailable notice",
  );
  return "Live cold-start invalid URL rejection passed";
}

// 0. Ephemeral localStorage marker for --smoke nonPersistentDataStore verification, plus pending-quit smoke branch.
assert(localStorage.getItem("morrow.smokeEphemeral") === null, "Expected clean nonPersistentDataStore at smoke start");
localStorage.setItem("morrow.smokeEphemeral", "1");

const scheduledCheck = await morrow.invoke("mail:listScheduled", {});
if (Array.isArray(scheduledCheck?.data)
    && scheduledCheck.data.some(row => row.status === "pending" || row.status === "sending")) {
  let shown = 0;
  const offConfirm = morrow.on("app:confirmQuitScheduled", () => { shown++; });
  const firstAttempt = await morrow.invoke("live:smokeWindowAction", {
    action: "triggerTerminate",
    allowWithoutCompose: true,
  });
  assert(firstAttempt?.terminated === false && firstAttempt?.shellClosed === false,
    `Quit with pending scheduled mail was not intercepted: ${JSON.stringify(firstAttempt)}`);
  await wait(() => $("quit-scheduled")?.open === true && shown >= 1,
    "Pending scheduled quit did not open #quit-scheduled", 60);
  assert($("quit-scheduled-list")?.textContent?.includes("Pending Smoke"),
    "Pending scheduled subject missing from #quit-scheduled");
  $("quit-scheduled-stay").click();
  await wait(() => !$("quit-scheduled")?.open, "#quit-scheduled did not close on Stay open", 40);
  offConfirm();
  assert(typeof (await morrow.invoke("app:getVersion")) === "string",
    "Main window stopped responding after Stay open");

  morrow.on("app:confirmQuitScheduled", () => {
    setTimeout(() => {
      const btn = $("quit-scheduled-quit");
      if (btn && $("quit-scheduled")?.open) btn.click();
    }, 20);
  });
  await morrow.invoke("live:smokeWindowAction", { action: "armTerminateOnFinish" });
  return "Live pending scheduled quit guard passed";
}

// 1. Settings read/write + validation (desktop-runtime)
assert(await morrow.invoke("config:getTheme") === "light", "Initial theme mismatch");
const lightChrome = await morrow.invoke("live:smokeWindowAction", { action: "inspectWindowChrome" });
assert(
  lightChrome?.theme === "light"
    && lightChrome?.main?.appearance === "NSAppearanceNameAqua"
    && lightChrome?.main?.backgroundColorHex === "#f6f7f5"
    && lightChrome?.main?.contentMinSize?.width > 0
    && lightChrome?.main?.contentMinSize?.width <= 760
    && lightChrome?.main?.contentMinSize?.height > 0
    && lightChrome?.main?.contentMinSize?.height <= 520
    && lightChrome?.main?.fullSizeContentView === true
    && lightChrome?.main?.titlebarAppearsTransparent === true
    && lightChrome?.main?.titleVisibility === "hidden",
  `Initial light window appearance/titlebar/minSize mismatch: ${JSON.stringify(lightChrome)}`,
);
assert(
  document.documentElement.dataset.macosTitlebar === "inset",
  `Main window missing data-macos-titlebar="inset": ${JSON.stringify(document.documentElement.dataset.macosTitlebar)}`,
);
assert(
  window.webkit?.messageHandlers?.morrowTitlebar === undefined,
  "Main pageWorld must not directly expose morrowTitlebar handler",
);
const cspViolations = [];
const consoleErrors = [];
const onCspViolation = (event) => {
  cspViolations.push(`${event.violatedDirective || event.effectiveDirective}: ${event.blockedURI || ""}`);
};
const origConsoleError = console.error;
document.addEventListener("securitypolicyviolation", onCspViolation);
console.error = (...args) => {
  consoleErrors.push(args.map((item) => String(item)).join(" "));
  return origConsoleError.apply(console, args);
};
try {
  await nextPaint();
  const railEl = document.querySelector(".rail");
  const railBrandEl = document.querySelector(".rail-brand");
  const composeOpenEl = $("compose-open");
  assert(railEl && railBrandEl && composeOpenEl, "Missing .rail / .rail-brand / #compose-open for macOS titlebar checks");
  assert(
    document.documentElement.dataset.nav === "collapsed",
    `Expected collapsed rail at 1240x792 boot, got data-nav=${JSON.stringify(document.documentElement.dataset.nav)}`,
  );
  await wait(
    () => Math.round(railEl.getBoundingClientRect().width) >= 78
      && document.documentElement.style.getPropertyValue("--rail-w") === "78px",
    () => `Expected collapsed .rail width >= 78px with --rail-w=78px, got width=${railEl.getBoundingClientRect().width} var=${document.documentElement.style.getPropertyValue("--rail-w")}`,
    60,
  );
  await settleAnimations(railEl);
  const collapsedRailRect = railEl.getBoundingClientRect();
  assert(
    collapsedRailRect.width >= 78,
    `Expected collapsed .rail width >= 78px, got ${collapsedRailRect.width}`,
  );
  const composeOpenRect = composeOpenEl.getBoundingClientRect();
  assert(
    composeOpenRect.width > 0 && composeOpenRect.height > 0,
    `#compose-open has invalid rect: ${JSON.stringify(composeOpenRect)}`,
  );
  const overlapsTrafficLights = composeOpenRect.left < 76
    && composeOpenRect.right > 0
    && composeOpenRect.top < 32
    && composeOpenRect.bottom > 0;
  assert(
    !overlapsTrafficLights && composeOpenRect.left >= 76,
    `#compose-open overlaps traffic-light zone (x<76, top<32): rect=${JSON.stringify({ left: composeOpenRect.left, top: composeOpenRect.top, right: composeOpenRect.right, bottom: composeOpenRect.bottom })}`,
  );
  const railBrandTop = railBrandEl.getBoundingClientRect().top;
  assert(
    railBrandTop >= 38,
    `Expected .rail-brand top >= 38px below traffic lights, got ${railBrandTop}`,
  );

  // Toggling expanded nav must clear --rail-w and restore 196px; collapsing restores 78px.
  setNavCollapsed(false, { persist: false });
  await wait(
    () => document.documentElement.style.getPropertyValue("--rail-w") === ""
      && Math.round(railEl.getBoundingClientRect().width) === 196,
    () => `Expected expanded .rail width 196px with --rail-w cleared, got width=${railEl.getBoundingClientRect().width} var=${JSON.stringify(document.documentElement.style.getPropertyValue("--rail-w"))}`,
    60,
  );
  setNavCollapsed(true, { persist: false });
  await wait(
    () => document.documentElement.style.getPropertyValue("--rail-w") === "78px"
      && Math.round(railEl.getBoundingClientRect().width) === 78,
    () => `Expected re-collapsed .rail width 78px, got width=${railEl.getBoundingClientRect().width} var=${JSON.stringify(document.documentElement.style.getPropertyValue("--rail-w"))}`,
    60,
  );
  await settleAnimations(railEl);

  // Fullscreen notification: non-main ignored; main enter clears --rail-w (52px) & disables drag; exit restores 78px.
  await morrow.invoke("live:smokeWindowAction", { action: "simulateFullScreenNotification", enter: true, nonMain: true });
  await nextPaint();
  assert(
    document.documentElement.dataset.macosFullscreen !== "1",
    "Non-main window fullscreen notification mutated main data-macos-fullscreen",
  );
  await morrow.invoke("live:smokeWindowAction", { action: "simulateFullScreenNotification", enter: true });
  await wait(
    () => document.documentElement.dataset.macosFullscreen === "1"
      && document.documentElement.style.getPropertyValue("--rail-w") === ""
      && Math.round(railEl.getBoundingClientRect().width) === 52,
    () => `windowDidEnterFullScreen did not restore collapsed .rail to 52px (fullscreen=${document.documentElement.dataset.macosFullscreen}, var=${document.documentElement.style.getPropertyValue("--rail-w")}, width=${railEl.getBoundingClientRect().width})`,
    60,
  );
  await settleAnimations(railEl);
  const railBrandTopFullscreen = railBrandEl.getBoundingClientRect().top;
  assert(
    railBrandTopFullscreen < 38,
    `Expected .rail-brand top < 38px in fullscreen mode, got ${railBrandTopFullscreen}`,
  );
  const dismissStartupModals = async () => {
    for (const modal of document.querySelectorAll("dialog[open]")) {
      if (typeof closeDialog === "function" && modal.id) closeDialog(modal.id);
      else modal.close();
    }
    await wait(() => !railEl.closest("[inert]"), "Main shell remained inert after dismissing startup modals", 40);
    await nextPaint();
  };
  await dismissStartupModals();
  const dragStateInFsBefore = await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" });
  assert(
    dragStateInFsBefore?.isInsetSubclass === true,
    `Main WKWebView must use MorrowInsetTitlebarWebView subclass: ${JSON.stringify(dragStateInFsBefore)}`,
  );
  const fsBrandPoint = assertSmokeTargetVisible(railBrandEl, ".rail-brand (fullscreen)");
  const fsBrandClick = await morrow.invoke("live:smokeWindowAction", {
    action: "smokeClickPoint",
    x: fsBrandPoint.x,
    y: fsBrandPoint.y,
  });
  assert(fsBrandClick?.ok === true, `Fullscreen .rail-brand click failed: ${JSON.stringify(fsBrandClick)}`);
  await nextPaint();
  const dragStateInFsAfter = await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" });
  assert(
    dragStateInFsAfter?.dragCount === dragStateInFsBefore.dragCount,
    `Fullscreen click unexpectedly triggered titlebar drag: before=${JSON.stringify(dragStateInFsBefore)} after=${JSON.stringify(dragStateInFsAfter)}`,
  );

  await morrow.invoke("live:smokeWindowAction", { action: "simulateFullScreenNotification", enter: false });
  await wait(
    () => document.documentElement.dataset.macosFullscreen === ""
      && document.documentElement.style.getPropertyValue("--rail-w") === "78px"
      && Math.round(railEl.getBoundingClientRect().width) === 78,
    () => `windowDidExitFullScreen did not restore collapsed .rail to 78px (fullscreen=${document.documentElement.dataset.macosFullscreen}, var=${document.documentElement.style.getPropertyValue("--rail-w")}, width=${railEl.getBoundingClientRect().width})`,
    60,
  );
  await settleAnimations(railEl);
  const railBrandTopRestored = railBrandEl.getBoundingClientRect().top;
  assert(
    railBrandTopRestored >= 38,
    `Expected .rail-brand top >= 38px after exiting fullscreen, got ${railBrandTopRestored}`,
  );

  // Non-interactive top drag zones (y < 38 strip & .rail-brand) must trigger native drag; dblclick triggers zoom.
  await dismissStartupModals();
  const dragBefore = await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" });
  const topStripRect = railEl.getBoundingClientRect();
  const topStripX = topStripRect.left + topStripRect.width / 2;
  const topStripY = 30;
  const topStripHit = document.elementFromPoint(topStripX, topStripY);
  assert(topStripHit && railEl.contains(topStripHit), `Top drag strip obscured by ${topStripHit?.tagName}#${topStripHit?.id}`);
  const topStripClick = await morrow.invoke("live:smokeWindowAction", {
    action: "smokeClickPoint",
    x: topStripX,
    y: topStripY,
  });
  assert(topStripClick?.ok === true, `Top drag strip click failed: ${JSON.stringify(topStripClick)}`);
  await wait(
    async () => (await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" }))?.dragCount === dragBefore.dragCount + 1,
    `Top drag strip (y=30) did not trigger native titlebar drag handler (click=${JSON.stringify(topStripClick)})`,
    60,
  );

  const brandPoint = assertSmokeTargetVisible(railBrandEl, ".rail-brand");
  const brandDragClick = await morrow.invoke("live:smokeWindowAction", {
    action: "smokeClickPoint",
    x: brandPoint.x,
    y: brandPoint.y,
  });
  assert(brandDragClick?.ok === true, `.rail-brand drag click failed: ${JSON.stringify(brandDragClick)}`);
  await wait(
    async () => (await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" }))?.dragCount === dragBefore.dragCount + 2,
    `.rail-brand did not trigger native titlebar drag handler (click=${JSON.stringify(brandDragClick)})`,
    60,
  );

  const zoomBefore = (await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" })).zoomCount;
  const brandDblClick = await morrow.invoke("live:smokeWindowAction", {
    action: "smokeClickPoint",
    x: brandPoint.x,
    y: brandPoint.y,
    doubleClick: true,
  });
  assert(brandDblClick?.ok === true, `.rail-brand dblclick failed: ${JSON.stringify(brandDblClick)}`);
  await wait(
    async () => (await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" }))?.zoomCount === zoomBefore + 1,
    `.rail-brand dblclick did not trigger native titlebar zoom handler (click=${JSON.stringify(brandDblClick)})`,
    60,
  );

  // Interactive controls (#compose-open, button in .list-head, input in .list-head) must NOT trigger drag.
  await dismissStartupModals();
  const interactiveBefore = await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" });
  const composeClickPoint = assertSmokeTargetVisible(composeOpenEl, "#compose-open");
  const composeClickY = Math.min(composeClickPoint.y, 30);
  const composeClickRes = await morrow.invoke("live:smokeWindowAction", {
    action: "smokeClickPoint",
    x: composeClickPoint.x,
    y: composeClickY,
  });
  assert(composeClickRes?.ok === true, `#compose-open click failed: ${JSON.stringify(composeClickRes)}`);
  await wait(
    () => $("compose")?.open === true && $("compose")?.dataset?.composeMode === "docked" && !state.composeInitializing,
    "#compose-open click did not open docked Compose",
    100,
  );
  $("compose-head-close")?.click();
  await wait(
    () => $("compose")?.open === false,
    "Docked Compose opened by #compose-open did not close",
    80,
  );
  const afterComposeDragState = await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" });
  assert(
    afterComposeDragState?.dragCount === interactiveBefore.dragCount,
    `#compose-open click unexpectedly triggered titlebar drag: before=${JSON.stringify(interactiveBefore)} after=${JSON.stringify(afterComposeDragState)}`,
  );

  const listHeadBtn = $("mail-view-open");
  assert(listHeadBtn, "Missing #mail-view-open button inside .list-head");
  const listHeadBtnPoint = assertSmokeTargetVisible(listHeadBtn, "#mail-view-open");
  const listHeadBtnClick = await morrow.invoke("live:smokeWindowAction", {
    action: "smokeClickPoint",
    x: listHeadBtnPoint.x,
    y: listHeadBtnPoint.y,
  });
  assert(listHeadBtnClick?.ok === true, `#mail-view-open click failed: ${JSON.stringify(listHeadBtnClick)}`);
  await nextPaint();
  if (!$("mail-view-menu")?.hidden) {
    listHeadBtn.click();
    await nextPaint();
  }
  const afterBtnDragState = await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" });
  assert(
    afterBtnDragState?.dragCount === interactiveBefore.dragCount,
    `#mail-view-open button click inside .list-head unexpectedly triggered titlebar drag: before=${JSON.stringify(interactiveBefore)} after=${JSON.stringify(afterBtnDragState)}`,
  );

  const searchInput = $("list-filter")?.offsetParent ? $("list-filter") : $("search-query");
  assert(searchInput, "Missing visible search input inside .list-head");
  const searchInputPoint = assertSmokeTargetVisible(searchInput, `#${searchInput.id}`);
  const searchInputClick = await morrow.invoke("live:smokeWindowAction", {
    action: "smokeClickPoint",
    x: searchInputPoint.x,
    y: searchInputPoint.y,
  });
  assert(searchInputClick?.ok === true, `#${searchInput.id} click failed: ${JSON.stringify(searchInputClick)}`);
  await nextPaint();
  searchInput.blur();
  const afterInputDragState = await morrow.invoke("live:smokeWindowAction", { action: "titlebarDragState" });
  assert(
    afterInputDragState?.dragCount === interactiveBefore.dragCount,
    `#${searchInput.id} input click inside .list-head unexpectedly triggered titlebar drag: before=${JSON.stringify(interactiveBefore)} after=${JSON.stringify(afterInputDragState)}`,
  );

  assert(cspViolations.length === 0, `Unexpected CSP violations during macOS titlebar checks: ${JSON.stringify(cspViolations)}`);
  assert(consoleErrors.length === 0, `Unexpected console.error calls during macOS titlebar checks: ${JSON.stringify(consoleErrors)}`);
} finally {
  document.removeEventListener("securitypolicyviolation", onCspViolation);
  console.error = origConsoleError;
}
assert(await morrow.invoke("morrow:configGetTimeFormat") === "24h", "Initial timeFormat mismatch");
assert(await morrow.invoke("config:setTheme", "dark") === "dark", "setTheme failed");
const darkChrome = await morrow.invoke("live:smokeWindowAction", { action: "inspectWindowChrome" });
assert(
  darkChrome?.theme === "dark"
    && darkChrome?.main?.appearance === "NSAppearanceNameDarkAqua"
    && darkChrome?.main?.backgroundColorHex === "#141414",
  `Dark window appearance sync mismatch: ${JSON.stringify(darkChrome)}`,
);
assert(await morrow.invoke("morrow:configSetAccent", "#112233") === "#112233", "setAccent failed");
assert(await morrow.invoke("morrow:configSetUndoSendDelaySeconds", 15) === 15, "setUndoSendDelaySeconds failed");
assert(await morrow.invoke("morrow:configSetTranslateTargetLanguage", "Japanese") === "ja", "setTranslateTargetLanguage failed");
assert(await rejection("config:setTheme", "neon") === "Theme must be light or dark", "Invalid theme admitted");
const afterInvalidThemeChrome = await morrow.invoke("live:smokeWindowAction", { action: "inspectWindowChrome" });
assert(
  afterInvalidThemeChrome?.theme === "dark"
    && afterInvalidThemeChrome?.main?.appearance === "NSAppearanceNameDarkAqua",
  `Invalid setTheme corrupted native appearance: ${JSON.stringify(afterInvalidThemeChrome)}`,
);
const systemResetCheck = await morrow.invoke("live:smokeWindowAction", { action: "verifySystemAppearanceReset" });
assert(
  systemResetCheck?.ok === true && systemResetCheck.systemAppearanceIsNil === true && systemResetCheck.restored === true,
  `System appearance nil reset check failed: ${JSON.stringify(systemResetCheck)}`,
);
assert(await rejection("morrow:configSetUndoSendDelaySeconds", 99) === "Undo send delay must be 0 to 30 seconds", "Invalid undo delay admitted");

// 2. Window state save + placement (desktop-runtime) + zero-drift NSWindowStyleMaskFullSizeContentView round-trip
const placement = await morrow.invoke("live:smokeWindowAction", {
  action: "saveMainBounds", width: 840, height: 540,
});
assert(
  placement?.bounds?.width === 840 && placement?.bounds?.height === 540,
  `Saved main window bounds did not round-trip: ${JSON.stringify(placement?.bounds)}`,
);
const roundTrip = await morrow.invoke("live:smokeWindowAction", {
  action: "verifyMainBoundsRoundTrip", width: 840, height: 540,
});
assert(
  roundTrip?.ok === true
    && roundTrip.heightDelta === 0
    && roundTrip.widthDelta === 0
    && roundTrip.placedHeightDelta === 0
    && roundTrip.restoredFrameWidth === 840
    && roundTrip.restoredFrameHeight === 540
    && roundTrip.restoredContentHeight === 540
    && roundTrip.fullSizeContentView === true
    && roundTrip.titlebarAppearsTransparent === true
    && roundTrip.titleVisibility === "hidden",
  `Main window saveWindowState -> placeWindow round-trip drifted: ${JSON.stringify(roundTrip)}`,
);

// 3. SQLite/FTS synthetic mailbox list, search, openEmail, readCachedBody, error envelopes
const accounts = await morrow.invoke("mail:listAccounts");
assert(accounts?.success === true && accounts.data?.length === 2, "Live accounts list mismatch");

const inbox = await morrow.invoke("mail:listFromCache", { accountId: "syn-live", folderId: "INBOX" });
assert(inbox?.success === true && inbox.data?.total === 2 && inbox.data?.emails?.length === 2, "Live inbox list mismatch");

const badFolder = await morrow.invoke("mail:listFromCache", { accountId: "syn-live", folderId: "NOPE" });
assert(badFolder?.success === false && badFolder.error?.code === "unknown_folder" &&
  badFolder.error.status === 0 && badFolder.error.retryable === false, "Unknown folder error envelope mismatch");

const ftsHits = await morrow.invoke("mail:searchLocal", {
  query: "東京",
  accountId: "syn-live",
  filterToMe: true,
  dateFrom: "2026-07-01",
  dateThrough: "2026-07-31",
});
assert(ftsHits?.success === true && ftsHits.data?.length === 1 && ftsHits.data[0].id === "msg-1",
  "SQLite/FTS filtered search mismatch");

const badScope = await morrow.invoke("mail:searchLocal", { query: "invoice", accountId: "missing" });
assert(badScope?.success === false && badScope.error?.code === "search_scope", "Search scope error envelope mismatch");

const badDate = await morrow.invoke("mail:searchLocal", { query: "invoice", accountId: "syn-live", dateFrom: "2026-02-30" });
assert(badDate?.success === false && badDate.error?.code === "search_date", "Search date error envelope mismatch");

const opened = await morrow.invoke("mail:openEmail", { accountId: "syn-live", emailId: "msg-1" });
assert(opened?.success === true && opened.data?.isThread === true && opened.data?.threadMessages?.length === 2,
  "Live openEmail thread mismatch");

const staleEpoch = await morrow.invoke("mail:readCachedBody", { accountId: "syn-live", emailId: "msg-1", bodyEpoch: 1 });
assert(staleEpoch?.success === false && staleEpoch.error?.code === "message_changed", "Stale bodyEpoch error envelope mismatch");

// 4. Compose-assist: translateStart/Cancel + prepareSummary/summarizeEmail/cancelSummary
const translateEvents = [];
const offTr = morrow.on("mail:translate:event", event => translateEvents.push(event));
const badTrLang = await morrow.invoke("mail:translateStart", { reqId: "tr-bad", targetLanguage: "klingon", nodes: [] });
assert(badTrLang?.success === false && badTrLang.error?.code === "translate-language", "Bad translate language error envelope mismatch");

const startedTr = await morrow.invoke("mail:translateStart", {
  reqId: "tr-live",
  targetLanguage: "en",
  nodes: [{ node_id: "n1", text: "你好世界 " + "a".repeat(5000) }],
});
assert(startedTr?.success === true && startedTr.data?.batches >= 1 && startedTr.data?.pieces >= 1, "mail:translateStart >4KB failed");
const cancelledTr = await morrow.invoke("mail:translateCancel", { reqId: "tr-live" });
assert(cancelledTr?.success === true && cancelledTr.cancelled === true, "mail:translateCancel failed");
await wait(() => translateEvents.some(e => e.reqId === "tr-live" && e.type === "error"), "Translate cancel event missing");
offTr();

const noContentSummary = await morrow.invoke("mail:prepareSummary", {
  reqId: "sum-empty", accountId: "syn-live", emailId: "msg-3", bodyEpoch: 0,
});
assert(noContentSummary?.success === false && noContentSummary.error?.code === "summary-no-content",
  "Empty message summary should return summary-no-content");

const preparedSummary = await morrow.invoke("mail:prepareSummary", {
  reqId: "sum-1", accountId: "syn-live", emailId: "msg-1", bodyEpoch: 0,
});
assert(preparedSummary?.success === true && typeof preparedSummary.data?.planId === "string" && preparedSummary.data.characters > 0,
  "mail:prepareSummary failed");
const aiBlocked = await morrow.invoke("mail:summarizeEmail", {
  planId: preparedSummary.data.planId, reqId: "sum-1", accountId: "syn-live", emailId: "msg-1", bodyEpoch: 0, scope: "full",
});
assert(aiBlocked?.success === false && aiBlocked.error?.code === "ai-unconfigured", "Summary AI boundary mismatch");
const cancelSum = await morrow.invoke("mail:cancelSummary", { reqId: "sum-1" });
assert(cancelSum?.success === true && cancelSum.data === true, "mail:cancelSummary failed");

// 5. Open Compose window and exercise compose-assist, standalone attach panel + close
const composeWin = await morrow.openComposeWindow({ title: "Live Compose", subject: "Live Compose Assist", body: "Draft" });
assert(composeWin?.ok === true && Number.isSafeInteger(composeWin.id), "Failed to open Compose window");
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: composeWin.id })) === "Live Compose Ready — Morrow Mail",
  "Compose window did not become ready");
const composePanelsBefore = (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" })).openPanelCount || 0;
const composeAttachRect = await morrow.invoke("live:smokeWindowAction", { action: "composeAttachRect", composeId: composeWin.id });
assert(composeAttachRect?.ok === true && Number.isFinite(composeAttachRect.x) && Number.isFinite(composeAttachRect.y),
  `Failed to query #compose-attach rect in standalone Compose window: ${JSON.stringify(composeAttachRect)}`);
await morrow.invoke("live:smokeWindowAction", { action: "queueOpenPanel", cancelled: true });
const composeClickRes = await morrow.invoke("live:smokeWindowAction", {
  action: "smokeClickPoint", target: "compose", composeId: composeWin.id, x: composeAttachRect.x, y: composeAttachRect.y,
});
assert(composeClickRes?.ok === true, `Standalone Compose smokeClickPoint failed: ${JSON.stringify(composeClickRes)}`);
await wait(async () => ((await morrow.invoke("live:smokeWindowAction", { action: "receiptState" })).openPanelCount || 0) === composePanelsBefore + 1,
  "Standalone Compose #compose-attach click did not invoke WKUIDelegate runOpenPanelWithParameters", 80);
await morrow.invoke("compose:smokeWindow", { id: composeWin.id, close: true });
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: composeWin.id })) === null,
  "Compose window did not close");

if (accounts.data?.some(a => a.label === "Synthetic Compose Attach")) {
  const upWin = await morrow.openComposeWindow({
    title: "Live Compose Upload",
    subject: "Live Compose Upload",
    body: "Draft upload",
    accountId: "syn-live",
  });
  assert(upWin?.ok === true && Number.isSafeInteger(upWin.id), "Failed to open Compose Upload window");
  await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: upWin.id })) === "Live Compose Upload Ready — Morrow Mail",
    "Compose Upload window did not become ready", 100);
  const upRect = await morrow.invoke("live:smokeWindowAction", { action: "composeAttachRect", composeId: upWin.id });
  assert(upRect?.ok === true && Number.isFinite(upRect.x) && Number.isFinite(upRect.y),
    `Failed to query #compose-attach rect in Compose Upload window: ${JSON.stringify(upRect)}`);
  await morrow.invoke("live:smokeWindowAction", { action: "queueOpenPanel", sampleReadme: true });
  const upClickRes = await morrow.invoke("live:smokeWindowAction", {
    action: "smokeClickPoint", target: "compose", composeId: upWin.id, x: upRect.x, y: upRect.y,
  });
  assert(upClickRes?.ok === true, `Compose Upload smokeClickPoint failed: ${JSON.stringify(upClickRes)}`);
  await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: upWin.id })) === "Live Compose Upload Passed — Morrow Mail",
    "Standalone Compose window file attach + 25 MiB Uint8Array upload did not complete", 240);
  await morrow.invoke("compose:smokeWindow", { id: upWin.id, close: true });
  await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: upWin.id })) === null,
    "Compose Upload window did not close", 80);
}

// 6. Open Reader window -> triggers inert Receipt PDF generation + preview + cancel + Reader close
const openedReader = await morrow.openReaderWindow({ accountId: "syn-live", messageId: "msg-1" });
assert(openedReader?.ok === true, "Failed to open Reader window");
const savedReaderBounds = await morrow.invoke("live:smokeWindowAction", {
  action: "saveReaderBounds", width: 780, height: 520,
});
assert(savedReaderBounds === true, "Failed to save Reader window bounds");
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 1,
  "Live Reader + Receipt PDF preview did not complete", 320);

// 6b. ClipboardSink { ok: true } contract, AEAD link round-trip, tamper rejection, and OS openURLs activation
const mintedLink = await morrow.invoke("reader:copyLocalMessageLink", {
  accountId: "syn-live",
  messageId: "msg-1",
  bodyEpoch: 0,
});
assert(
  mintedLink?.ok === true && Object.keys(mintedLink).length === 1,
  "Main copyLocalMessageLink must return strictly { ok: true }",
);
const sealedUri = await morrow.invoke("live:smokeWindowAction", { action: "readClipboard" });
assert(
  typeof sealedUri === "string" && sealedUri.startsWith("morrow-message://open/v1/"),
  "Main AEAD local message link missing from smoke clipboard",
);
const linkPrefix = "morrow-message://open/v1/";
const linkToken = [...sealedUri.slice(linkPrefix.length)];
const tamperPos = linkToken.length - 3;
linkToken[tamperPos] = linkToken[tamperPos] === "A" ? "B" : "A";
const tamperedUri = linkPrefix + linkToken.join("");
assert(
  await rejection("reader:open", { link: tamperedUri }) === "That local message link is unavailable.",
  "Main reader:open accepted tampered AEAD local message link",
);
assert(
  await rejection("reader:open", { link: "morrow-message://open/v1/!invalid!" }) === "That local message link is unavailable.",
  "Main reader:open accepted malformed local message link URI",
);
assert(
  await rejection("reader:open", { link: sealedUri, accountId: "syn-live", messageId: "msg-1" }) === "That local message link is unavailable.",
  "Main reader:open accepted mixed link and raw target payload",
);
const reopenedViaLink = await morrow.invoke("reader:open", { link: sealedUri, keepUnread: true });
assert(reopenedViaLink?.ok === true, "Failed to open Reader via valid AEAD local message link");
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 2,
  "Live Reader AEAD link round-trip did not close", 320);

const ignoredOpen = await morrow.invoke("live:smokeWindowAction", {
  action: "simulateOpenUrls",
  urls: ["https://example.invalid/ignored", "mailto:ignored@example.invalid"],
});
assert(ignoredOpen?.readerOpen === false && ignoredOpen?.linkNoticeCount === 0,
  "Non-morrow-message URLs should be ignored silently: " + JSON.stringify(ignoredOpen));

const badOpen = await morrow.invoke("live:smokeWindowAction", {
  action: "simulateOpenUrls",
  urls: [tamperedUri],
});
assert(
  badOpen?.readerOpen === false
    && badOpen?.lastLinkNotice === "That local message link is unavailable."
    && badOpen?.linkNoticeCount === 1,
  "Invalid openURLs did not display generic unavailable notice",
);

const goodOpen = await morrow.invoke("live:smokeWindowAction", {
  action: "simulateOpenUrls",
  urls: ["https://example.invalid/also-ignored", sealedUri],
});
assert(goodOpen?.readerOpen === true && goodOpen?.linkNoticeCount === 1,
  "Valid openURLs did not open native Reader");
await wait(async () => {
  const st = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return st?.readersClosed === 3 && st?.lastReaderKeepUnread === true && st?.childWindowCount === 0;
}, "openURLs native Reader with keepUnread=true did not complete", 320);

// Replace an open Reader window in-place via consecutive openURLs without child-window pinning
const replacedOpen = await morrow.invoke("live:smokeWindowAction", {
  action: "simulateOpenUrls",
  urls: [sealedUri, sealedUri],
});
assert(
  replacedOpen?.readerOpen === true && replacedOpen?.childWindowCount === 0,
  "Consecutive openURLs attached unexpected child window to main: " + JSON.stringify(replacedOpen),
);
await wait(async () => {
  const st = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return st?.readersClosed === 4 && st?.childWindowCount === 0;
}, "Replaced native Reader did not run IPC and close cleanly", 320);

// W1-B: WKUIDelegate (window.confirm, runOpenPanelWithParameters + <input type="file"> cancel guard,
// createWebViewWithConfiguration / external link policy, secondary window.close on Reader & Translate)
await morrow.invoke("live:smokeWindowAction", { action: "queueConfirm", result: false });
const unsubRes = await morrow.invoke("mail:unsubscribe", { accountId: "syn-live", emailId: "msg-1" });
assert(
  unsubRes?.success === true && unsubRes.data?.status === "unavailable",
  "mail:unsubscribe confirm-queue interception did not return structured result: " + JSON.stringify(unsubRes),
);
await morrow.invoke("live:smokeWindowAction", { action: "queueConfirm", result: true });
assert(window.confirm("Confirm W1-B action?") === true, "window.confirm did not consume queued true after unsubscribe popped its entry");
assert((await morrow.invoke("live:smokeWindowAction", { action: "lastConfirmMessage" })) === "Confirm W1-B action?",
  "window.confirm did not forward prompt message");
await morrow.invoke("live:smokeWindowAction", { action: "queueConfirm", result: false });
assert(window.confirm("Cancel W1-B action?") === false, "window.confirm did not return queued false");

openDialog("compose");
await wait(() => $("compose")?.open === true, "Compose dialog did not open for file input test", 40);
await settleAnimations($("compose"));
const openPanelsBefore = (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" })).openPanelCount || 0;
await morrow.invoke("live:smokeWindowAction", { action: "queueOpenPanel", cancelled: true });
const attachBtn = $("compose-attach");
attachBtn.scrollIntoView({ block: "center", inline: "center" });
await nextPaint();
const attachPoint = assertSmokeTargetVisible(attachBtn, "#compose-attach");
const attachClickRes = await morrow.invoke("live:smokeWindowAction", {
  action: "smokeClickPoint",
  x: attachPoint.x,
  y: attachPoint.y,
});
assert(attachClickRes?.ok === true, `Main #compose-attach smokeClickPoint failed: ${JSON.stringify(attachClickRes)}`);
await wait(async () => ((await morrow.invoke("live:smokeWindowAction", { action: "receiptState" })).openPanelCount || 0) === openPanelsBefore + 1,
  "Attach files button click did not invoke WKUIDelegate runOpenPanelWithParameters", 60);
await nextPaint();
await new Promise(resolve => setTimeout(resolve, 100));
assert($("compose")?.open === true, "<input type='file'> cancel closed <dialog id='compose'>");

const probeFileInput = document.createElement("input");
probeFileInput.type = "file";
probeFileInput.style.cssText = "position:fixed;left:16px;top:16px;width:160px;height:40px;z-index:999999;opacity:0.01;";
$("compose").appendChild(probeFileInput);
await nextPaint();
const probePoint = assertSmokeTargetVisible(probeFileInput, "probeFileInput");
await morrow.invoke("live:smokeWindowAction", { action: "queueOpenPanel", sampleReadme: true });
const probeClickRes = await morrow.invoke("live:smokeWindowAction", {
  action: "smokeClickPoint",
  x: probePoint.x,
  y: probePoint.y,
});
assert(probeClickRes?.ok === true, `probeFileInput smokeClickPoint failed: ${JSON.stringify(probeClickRes)}`);
await wait(() => (probeFileInput.files?.length || 0) === 1, "runOpenPanelWithParameters did not attach README.md", 60);
assert(probeFileInput.files[0].name === "README.md", "Attached sample filename mismatch");
probeFileInput.remove();
closeDialog("compose");
await wait(
  () => $("compose")?.open === false
    && $("compose")?.dataset.closing !== "1"
    && !$("compose")?.dataset?.wkModal
    && document.querySelectorAll(".wk-dialog-backdrop").length === document.querySelectorAll('dialog[open][data-wk-modal="1"]').length,
  () => `Compose dialog did not close cleanly (open=${$("compose")?.open}, closing=${$("compose")?.dataset?.closing}, backdrops=${document.querySelectorAll(".wk-dialog-backdrop").length}, openDialogs=${[...document.querySelectorAll("dialog[open]")].map(d => d.id).join(",")})`,
  60,
);
await nextPaint();

const extUrlsBefore = await morrow.invoke("live:smokeWindowAction", { action: "readExternalUrls" });
const linkFixture = document.createElement("div");
const linkControls = document.createElement("div");
const readerHttps = "https://example.invalid/reader-links";
for (const url of [
  "mailto:team@example.invalid?subject=Reader%20email%20link&body=Hello%20from%20the%20Reader",
  "mailto:team@example.invalid?subject=bad%0Aline",
  readerHttps,
  "http://example.invalid/reader-blocked",
]) {
  const link = document.createElement("a");
  link.setAttribute("href", url);
  link.target = "_blank";
  link.textContent = "Reader link";
  linkFixture.append(link);
}
document.body.append(linkControls, linkFixture);
window.morrowReaderLinks.mount(linkFixture, () => true, linkControls);
linkControls.querySelector("button").click();
const linksDialog = $("reader-links-dialog");
const openReaderLink = index => linksDialog.querySelector(`[aria-label="Open link ${index}"]`).click();
const linkStatus = linksDialog.querySelector('[role="status"]');
const beforeReaderCompose = (await morrow.invoke("live:smokeWindowAction", { action: "windowFrames" })).compose.length;
openReaderLink(2);
await wait(() => linkStatus.textContent.includes("Invalid email link"), "Malformed mailto was not shown in the dialog", 40);
assert((await morrow.invoke("live:smokeWindowAction", { action: "windowFrames" })).compose.length === beforeReaderCompose,
  "Malformed mailto opened Compose");
openReaderLink(1);
const readerComposeId = await wait(async () => {
  const { compose } = await morrow.invoke("live:smokeWindowAction", { action: "windowFrames" });
  const id = compose.at(-1)?.id;
  if (compose.length === beforeReaderCompose + 1
      && await morrow.invoke("compose:smokeWindow", { id }) === "Reader email link ready — Morrow Mail") return id;
}, "Email link did not open editable Compose", 60);
await morrow.invoke("compose:smokeWindow", { id: readerComposeId, close: true });
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: readerComposeId })) === null,
  "Email-link Compose did not close after smoke", 40);
openReaderLink(4);
await wait(() => linkStatus.textContent.includes("Only loopback"), "External host rejection was not shown in the dialog", 40);
assert(linksDialog.open, "External host rejection closed the dialog");
openReaderLink(3);
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "readExternalUrls" })).includes(readerHttps),
  "Reader HTTPS link did not reach the external URL host", 40);
for (const url of ["file:///invalid", "javascript:void(0)", "data:text/plain,invalid"]) {
  assert(await rejection("reader:openExternalLink", { url }), "Reader bridge admitted an illegal scheme");
}
window.morrowReaderLinks.clear();
linkFixture.remove();
linkControls.remove();

const extLink = document.createElement("a");
extLink.href = "https://example.com/w1b-external";
extLink.target = "_blank";
extLink.textContent = "External";
extLink.style.cssText = "display:block;position:fixed;left:16px;top:16px;width:160px;height:40px;z-index:999999;background:#fff;";
await clickInjectedSmokeTarget(extLink, "external target=_blank link", async () => {
  await wait(async () => {
    const urls = await morrow.invoke("live:smokeWindowAction", { action: "readExternalUrls" });
    return Array.isArray(urls) && urls.includes("https://example.com/w1b-external");
  }, "External target=_blank link did not route through OpenExternalLink", 60);
});

const popupBtn = document.createElement("button");
popupBtn.type = "button";
popupBtn.textContent = "Open Popup";
popupBtn.style.cssText = "display:block;position:fixed;left:16px;top:16px;width:160px;height:40px;z-index:999999;background:#fff;";
popupBtn.addEventListener("click", () => {
  window.open("https://example.com/w1b-popup", "_blank");
});
await clickInjectedSmokeTarget(popupBtn, "window.open popup button", async () => {
  await wait(async () => {
    const urls = await morrow.invoke("live:smokeWindowAction", { action: "readExternalUrls" });
    return Array.isArray(urls) && urls.includes("https://example.com/w1b-popup");
  }, "External window.open link did not route through OpenExternalLink", 60);
});

const badExtLink = document.createElement("a");
badExtLink.href = "http://evil.invalid/w1b-blocked";
badExtLink.target = "_blank";
badExtLink.textContent = "Blocked External";
badExtLink.style.cssText = "display:block;position:fixed;left:16px;top:16px;width:160px;height:40px;z-index:999999;background:#fff;";
await clickInjectedSmokeTarget(badExtLink, "blocked external link", async () => {
  await nextPaint();
  await new Promise(resolve => setTimeout(resolve, 100));
});
const extUrlsAfter = await morrow.invoke("live:smokeWindowAction", { action: "readExternalUrls" });
assert(extUrlsAfter.length === extUrlsBefore.length + 3
  && extUrlsAfter.includes("https://example.com/w1b-external")
  && extUrlsAfter.includes("https://example.com/w1b-popup")
  && !extUrlsAfter.some(u => u.includes("evil.invalid")),
  `Unexpected external URL list: ${JSON.stringify(extUrlsAfter)}`);
assert(location.href === "morrow://local/renderer/index.html", "External link navigated main WKWebView");

// Verify simulated native panel injection works cleanly without blocking smoke.
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", cancelled: true });
const cancelledMbox = await morrow.invoke("mail:mboxPick");
assert(cancelledMbox?.success === true && cancelledMbox.data?.cancelled === true,
  `Simulated cancelled mail:mboxPick failed: ${JSON.stringify(cancelledMbox)}`);

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", path: "relative/unsafe-timeline.md" });
const timelineBypassRejected = await morrow.invoke("timeline:export", {
  id: "00000000-0000-4000-8000-000000000001",
  revision: 1,
  format: "markdown",
  confirmed: true,
  targetPath: "/tmp/should-be-ignored-by-shell.md",
});
assert(
  timelineBypassRejected?.success === false && timelineBypassRejected.error?.code === "invalid",
  `macOS timeline:export with pre-filled targetPath bypassed Save panel queue: ${JSON.stringify(timelineBypassRejected)}`,
);

// Verify secondary window.close() closes both Translate and Reader via host:closeSecondaryWindow.
const trWin = await morrow.openTranslateWindow({
  reqId: "live-tr-win",
  subject: "Live Translate",
  language: "Japanese",
  original: "Hello",
  nodeIds: ["n1"],
});
assert(trWin?.ok === true && Number.isSafeInteger(trWin.id), "Failed to open Translate window");
await wait(async () => (await morrow.invoke("translate:smokeWindow", { id: trWin.id })) === null,
  "Translate window did not close via window.close()", 80);

const readerCloseTest = await morrow.openReaderWindow({ accountId: "syn-live", messageId: "msg-1" });
assert(readerCloseTest?.ok === true, "Failed to open Reader for window.close() test");
await wait(async () => {
  const st = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return st?.readersClosed === 5 && st?.childWindowCount === 0;
}, "Reader window did not close via window.close()", 120);
assert((await morrow.invoke("live:smokeWindowAction", { action: "secondaryClosedCount" })) >= 2,
  "Expected both Translate and Reader to close via host:closeSecondaryWindow");

// Seed a Local Folders (__morrow_local__) message and verify independent Reader Save EML dialog gate + path stripping
const localRawEml = [
  "From: local@example.invalid",
  "To: user@example.invalid",
  "Subject: Local Reader Smoke",
  "Date: Fri, 18 Dec 2026 10:00:00 +0000",
  "Message-ID: <loc-smoke@example.invalid>",
  "MIME-Version: 1.0",
  "Content-Type: text/plain; charset=utf-8",
  "",
  "Hello local reader.",
  "",
].join("\r\n");
const seedEmlExport = await morrow.invoke("live:smokeWindowAction", {
  action: "writeSmokeScratchFile",
  filename: "seed-local.eml",
  content: localRawEml,
});
assert(seedEmlExport?.ok === true && typeof seedEmlExport.path === "string",
  `Failed to stage seed-local.eml: ${JSON.stringify(seedEmlExport)}`);
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", paths: [seedEmlExport.path] });
const emlPicked = await morrow.invoke("mail:emlPick");
assert(emlPicked?.success === true && typeof emlPicked.data?.id === "string",
  `mail:emlPick failed for local Reader smoke: ${JSON.stringify(emlPicked)}`);
let emlJob = await morrow.invoke("mail:mboxStart", {
  jobId: emlPicked.data.id,
  folderId: "local-folder:archive",
});
assert(emlJob?.success === true, `mail:mboxStart failed: ${JSON.stringify(emlJob)}`);
if (emlJob.data?.running === true) {
  await wait(async () => {
    const st = await morrow.invoke("mail:mboxStatus", { jobId: emlPicked.data.id });
    if (st?.success === true && st.data?.running === false) {
      emlJob = st;
      return true;
    }
    return false;
  }, "mail:mboxStart did not finish for local Reader smoke", 120);
}
assert(emlJob.data?.status === "completed" && emlJob.data?.imported === 1,
  `Local EML import did not complete: ${JSON.stringify(emlJob)}`);
const localList = await morrow.invoke("mail:listFromCache", {
  accountId: "__morrow_local__",
  folderId: "local-folder:archive",
});
assert(localList?.success === true && localList.data?.emails?.length >= 1,
  `mail:listFromCache missing imported local message: ${JSON.stringify(localList)}`);
const localMsgId = localList.data.emails[0].id;
const bogusEmlPath = seedEmlExport.path.slice(0, -"seed-local.eml".length) + "bogus-bypass.eml";
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", scratchFilename: "reader-saved.eml" });
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", cancelled: true });
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", scratchFilename: "reader-mismatch.eml" });
const localReaderOpen = await morrow.openReaderWindow({
  accountId: "__morrow_local__",
  messageId: localMsgId,
});
assert(localReaderOpen?.ok === true, `Failed to open local Reader window: ${JSON.stringify(localReaderOpen)}`);
await wait(async () => {
  const st = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return st?.readersClosed === 6 && st?.childWindowCount === 0;
}, "Local Reader Save EML smoke did not complete", 320);
const savedEmlFile = await morrow.invoke("live:smokeWindowAction", {
  action: "readSmokeScratchFile",
  filename: "reader-saved.eml",
});
assert(savedEmlFile?.ok === true && savedEmlFile.exists === true && savedEmlFile.content === localRawEml,
  `Reader Save EML did not write exact raw EML bytes: ${JSON.stringify(savedEmlFile)}`);
const bogusBypassFile = await morrow.invoke("live:smokeWindowAction", {
  action: "readSmokeScratchFile",
  filename: "bogus-bypass.eml",
});
assert(bogusBypassFile?.ok === true && bogusBypassFile.exists === false,
  `Pre-filled filePath bypassed Save panel and wrote bogus file: ${JSON.stringify(bogusBypassFile)}`);
const cancelledEmlFile = await morrow.invoke("live:smokeWindowAction", {
  action: "readSmokeScratchFile",
  filename: "reader-cancelled.eml",
});
assert(cancelledEmlFile?.ok === true && cancelledEmlFile.exists === false,
  `Cancelled Reader Save EML created file unexpectedly: ${JSON.stringify(cancelledEmlFile)}`);
const mismatchEmlFile = await morrow.invoke("live:smokeWindowAction", {
  action: "readSmokeScratchFile",
  filename: "reader-mismatch.eml",
});
assert(mismatchEmlFile?.ok === true && mismatchEmlFile.exists === false,
  `Mismatched Reader emailId wrote file unexpectedly: ${JSON.stringify(mismatchEmlFile)}`);

// Verify non-panel fallthrough (empty queue) strips renderer-supplied path keys on mail:exportLocalMessage
const fallthroughCancel = await morrow.invoke("mail:exportLocalMessage", {
  accountId: "__morrow_local__",
  emailId: localMsgId,
  filePath: bogusEmlPath,
  destination: bogusEmlPath,
  path: bogusEmlPath,
});
assert(fallthroughCancel?.success === true && fallthroughCancel.data?.cancelled === true,
  `Non-panel fallthrough mail:exportLocalMessage leaked renderer path: ${JSON.stringify(fallthroughCancel)}`);
const fallthroughBogusFile = await morrow.invoke("live:smokeWindowAction", {
  action: "readSmokeScratchFile",
  filename: "bogus-bypass.eml",
});
assert(fallthroughBogusFile?.ok === true && fallthroughBogusFile.exists === false,
  `Non-panel fallthrough wrote bogus file: ${JSON.stringify(fallthroughBogusFile)}`);

// The live smoke profile's connected rows are cache-only. A confirmed Save panel must
// reach original validation and refuse those snippets.
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", scratchFilename: "connected-original.eml" });
const connectedSave = await morrow.invoke("mail:exportLocalMessage", {
  action: "saveSingle", accountId: "syn-live", emailId: "msg-1", filePath: bogusEmlPath,
});
assert(connectedSave?.success === false, `Connected cached snippet was exported: ${JSON.stringify(connectedSave)}`);
assert(!(await morrow.invoke("live:smokeWindowAction", { action: "readSmokeScratchFile", filename: "connected-original.eml" })).exists,
  "Connected snippet created an EML file");

const secondRawEml = localRawEml.replace("<loc-smoke@example.invalid>", "<second-smoke@example.invalid>");
const secondEml = await morrow.invoke("live:smokeWindowAction", {
  action: "writeSmokeScratchFile", filename: "seed-local-second.eml", content: secondRawEml,
});
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", paths: [secondEml.path] });
const secondPick = await morrow.invoke("mail:emlPick");
const secondJobId = secondPick?.data?.id;
assert(secondJobId, `Second synthetic EML pick failed: ${JSON.stringify(secondPick)}`);
await morrow.invoke("mail:mboxStart", { jobId: secondJobId, folderId: "local-folder:archive" });
await wait(async () => (await morrow.invoke("mail:mboxStatus", { jobId: secondJobId }))?.data?.status === "completed",
  "Second synthetic EML never completed", 120);
const batchList = await morrow.invoke("mail:listFromCache", { accountId: "__morrow_local__", folderId: "local-folder:archive" });
const secondLocal = batchList.data.emails.find(row => row.id !== localMsgId && row.subject === "Local Reader Smoke");
assert(secondLocal, "Second synthetic original is missing");
const batchReview = await morrow.invoke("mail:exportLocalMessage", {
  action: "reviewBatch",
  items: [localMsgId, secondLocal.id].map(emailId => ({ accountId: "__morrow_local__", emailId })),
});
const sessionId = batchReview?.data?.sessionId;
assert(sessionId, `Batch EML review failed: ${JSON.stringify(batchReview)}`);
const directory = seedEmlExport.path.slice(0, seedEmlExport.path.lastIndexOf("/"));
const injectedFolder = await morrow.invoke("mail:exportLocalMessage", { action: "chooseBatchFolder", sessionId, directory });
assert(injectedFolder?.success === false, "Renderer supplied an EML batch directory");
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", directory });
const chosenFolder = await morrow.invoke("mail:exportLocalMessage", { action: "chooseBatchFolder", sessionId });
assert(chosenFolder?.data?.ready === true, `Native EML folder picker failed: ${JSON.stringify(chosenFolder)}`);
const firstBatch = await morrow.invoke("mail:exportLocalMessage", { action: "exportBatchItem", sessionId, index: 0, directory: bogusEmlPath });
const secondBatch = await morrow.invoke("mail:exportLocalMessage", { action: "exportBatchItem", sessionId, index: 1 });
assert(firstBatch?.data?.filename === "Local Reader Smoke.eml" && secondBatch?.data?.filename === "Local Reader Smoke (1).eml",
  `EML batch collision handling failed: ${JSON.stringify([firstBatch, secondBatch])}`);
const batchBytes = await morrow.invoke("live:smokeWindowAction", { action: "readSmokeScratchFile", filename: secondBatch.data.filename });
assert(batchBytes.content === secondRawEml, "EML batch did not preserve original bytes");
const batchReveal = await morrow.invoke("mail:exportLocalMessage", { action: "reveal", token: secondBatch.data.savedLocation.token });
const batchShell = await morrow.invoke("live:smokeWindowAction", { action: "lastShellAction" });
assert(batchReveal?.data?.revealed === true && batchShell?.channel === "mail:exportLocalMessage"
  && batchShell.kind === "selectInFolder" && batchShell.path === secondBatch.data.path,
  `Unexpected EML reveal action: ${JSON.stringify(batchShell)}`);

// Verify macOS attachment reveal/external-open fail-closed shell guards and attachedSheet close guard
await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", scratchFilename: "saved-notes.txt" });
const dlOk = await morrow.invoke("mail:downloadAttachment", {
  accountId: "syn-live", emailId: "msg-2", attachmentId: "att-txt", filename: "notes.txt", renameStem: "saved-notes",
});
assert(dlOk?.success === true && typeof dlOk.data?.savedLocation?.token === "string" && dlOk.data?.path?.endsWith("saved-notes.txt"),
  `macOS mail:downloadAttachment failed: ${JSON.stringify(dlOk)}`);
const revOk = await morrow.invoke("mail:revealSavedAttachment", { token: dlOk.data.savedLocation.token });
assert(revOk?.success === true && revOk.data?.revealed === true, `macOS mail:revealSavedAttachment failed: ${JSON.stringify(revOk)}`);
const revAct = await morrow.invoke("live:smokeWindowAction", { action: "lastShellAction" });
assert(revAct?.channel === "mail:revealSavedAttachment" && revAct.kind === "selectInFolder" && revAct.path?.endsWith("saved-notes.txt"),
  `Unexpected macOS reveal action: ${JSON.stringify(revAct)}`);

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", scratchFilename: "saved-notes-2.txt" });
const dlFail = await morrow.invoke("mail:downloadAttachment", {
  accountId: "syn-live", emailId: "msg-2", attachmentId: "att-txt", filename: "notes.txt", renameStem: "saved-notes-2",
});
assert(dlFail?.success === true && typeof dlFail.data?.savedLocation?.token === "string", "Second download failed");
await morrow.invoke("live:smokeWindowAction", { action: "failNextShellAction" });
const revFail = await morrow.invoke("mail:revealSavedAttachment", { token: dlFail.data.savedLocation.token });
assert(revFail?.success === false && revFail.error?.code === "invalid",
  `macOS revealSavedAttachment did not fail closed when reveal failed: ${JSON.stringify(revFail)}`);

const openTxt = await morrow.invoke("mail:openAttachmentExternally", {
  accountId: "syn-live", emailId: "msg-2", attachmentId: "att-txt", filename: "notes.txt",
});
assert(openTxt?.success === true && openTxt.data?.path?.endsWith(".txt"), `macOS openAttachmentExternally .txt failed: ${JSON.stringify(openTxt)}`);
const openTxtAct = await morrow.invoke("live:smokeWindowAction", { action: "lastShellAction" });
assert(openTxtAct?.channel === "mail:openAttachmentExternally" && openTxtAct.kind === "launchFile" && openTxtAct.downgradedToSelect === false,
  `Expected launchFile for .txt: ${JSON.stringify(openTxtAct)}`);

const openSh = await morrow.invoke("mail:openAttachmentExternally", {
  accountId: "syn-live", emailId: "msg-2", attachmentId: "att-sh", filename: "script.sh",
});
assert(openSh?.success === true && openSh.data?.path?.endsWith("script.sh"), `macOS openAttachmentExternally .sh failed: ${JSON.stringify(openSh)}`);
const openShAct = await morrow.invoke("live:smokeWindowAction", { action: "lastShellAction" });
assert(openShAct?.channel === "mail:openAttachmentExternally" && openShAct.kind === "selectInFolder" && openShAct.downgradedToSelect === true,
  `Expected selectInFolder downgrade for .sh: ${JSON.stringify(openShAct)}`);

await morrow.invoke("live:smokeWindowAction", { action: "failNextShellAction" });
const openFail = await morrow.invoke("mail:openAttachmentExternally", {
  accountId: "syn-live", emailId: "msg-2", attachmentId: "att-txt", filename: "notes.txt",
});
assert(openFail?.success === false && openFail.error?.code === "invalid",
  `macOS openAttachmentExternally did not fail closed when NSWorkspace failed: ${JSON.stringify(openFail)}`);

const shellGuards = await morrow.invoke("live:smokeWindowAction", { action: "verifyAttachmentShellGuards" });
assert(shellGuards?.ok === true, `macOS shell attachment guard check failed: ${JSON.stringify(shellGuards)}`);

const extUrlGuards = await morrow.invoke("live:smokeWindowAction", { action: "verifyExternalBrowserUrlGuard" });
assert(extUrlGuards?.ok === true, `macOS external browser URL guard check failed: ${JSON.stringify(extUrlGuards)}`);

const sheetGuard = await morrow.invoke("live:smokeWindowAction", { action: "testSheetCloseGuard" });
assert(sheetGuard?.ok === true, `macOS reader/pdf attachedSheet close guard failed: ${JSON.stringify(sheetGuard)}`);

// 6c. In-process secrets-store sandbox & updater-policy + quiescence gate
const secretsSvc = await morrow.invoke("live:smokeWindowAction", { action: "secretsService" });
assert(secretsSvc === "memory", `Expected sandbox MemoryStore service, got ${secretsSvc}`);

const updInitial = await morrow.invoke("host:updateGetState");
assert(updInitial?.platform === "darwin" && updInitial?.enabled === false && updInitial?.requiresExplicitInstall === true,
  "host:updateGetState snapshot mismatch");
const updChecked = await morrow.invoke("host:updateCheck");
assert(typeof updChecked?.lastCheckedAt === "string", "host:updateCheck did not update lastCheckedAt");
const updManual = await morrow.invoke("host:updateManual");
assert(updManual?.manualRequired === true, "host:updateManual did not mark manualRequired");

const prepareEvents = [];
const resumeEvents = [];
const stateEvents = [];
const offPrep = morrow.on("host:updatePrepareForInstall", e => prepareEvents.push(e));
const offResume = morrow.on("host:updateResume", e => resumeEvents.push(e));
const offUpdState = morrow.on("host:updateState", e => stateEvents.push(e));
const updInstall = await morrow.invoke("host:updateInstall");
assert(updInstall?.installing === true && updInstall?.updateQuitAndInstall === undefined,
  "host:updateInstall must prepare without updateQuitAndInstall in sandbox smoke");
await wait(
  () => prepareEvents.length >= 1 && resumeEvents.length >= 1 && !document.body.inert,
  "Update quiescence prepare/resume cycle did not settle",
);
assert(
  stateEvents.some(s => s?.installing === false) && stateEvents.every(s => s?.updateQuitAndInstall === undefined),
  "Update state must settle after resume without updateQuitAndInstall",
);
morrow.replyUpdatePreparation({ nonce: prepareEvents[0].nonce, ok: true });
const updAfterPrep = await morrow.invoke("host:updateGetState");
assert(
  updAfterPrep?.updateQuitAndInstall === undefined && typeof (await morrow.invoke("app:getVersion")) === "string",
  "Sandboxed smoke must never set updateQuitAndInstall or terminate after host:updatePrepared",
);
offPrep();
offResume();
offUpdState();
morrow.reportUpdateReady();

// 6d. W2-0 Parity (3 drifted channels), 6 system channels, 15 dedicated methods & 27-channel EventBus
for (const method of [
  "reportUpdateReady", "replyUpdatePreparation", "replyQuitScheduledShown", "replyQuitScheduled",
  "openComposeWindow", "pullComposeSeed", "setComposeTitle", "allowComposeClose",
  "openTranslateWindow", "pullTranslateSeed", "reportTranslate",
  "openReaderWindow", "openEmailForReader", "pullReaderSeed", "arrangeReaderPair",
]) {
  assert(typeof morrow[method] === "function", `Missing dedicated renderer method: ${method}`);
}

const arranged = await morrow.arrangeReaderPair();
assert(arranged?.ok === false, "reader:arrangePair should fail gracefully without two readers");

const templatesRes = await morrow.invoke("mail:listTemplates", { accountId: "syn-live" });
assert(templatesRes?.success === false && templatesRes.error?.code === "mail_not_ready",
  "mail:listTemplates macOS parity check failed");

const zipMissing = await morrow.invoke("mail:previewAttachmentData", {
  accountId: "syn-live", emailId: "msg-1", attachmentId: "missing",
});
assert(zipMissing?.success === false && zipMissing.error?.code === "not-found",
  "mail:previewAttachmentData macOS parity check failed");

const botAccess = await morrow.invoke("bot:getAccess");
assert(botAccess?.success === true && Array.isArray(botAccess.data?.accounts) && botAccess.data.accounts.length === 2 && botAccess.data.bindHost === "127.0.0.1",
  "bot:getAccess macOS parity check failed");

const debugLog = await morrow.invoke("host:getDebugLog", { limit: 50 });
assert(debugLog?.success === true && Array.isArray(debugLog.data?.lines), "host:getDebugLog failed");

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", cancelled: true });
const debugExportCancelled = await morrow.invoke("host:getDebugLog", {
  action: "export",
  filename: "morrow-debug-log.txt",
  content: "smoke debug log",
});
assert(debugExportCancelled?.success === true,
  `Simulated cancelled host:getDebugLog export failed: ${JSON.stringify(debugExportCancelled)}`);

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", path: "relative/unsafe.txt" });
const debugExportRejected = await morrow.invoke("host:getDebugLog", {
  action: "export",
  filename: "morrow-debug-log.txt",
  content: "smoke debug log",
});
assert(debugExportRejected?.success === false && debugExportRejected.error?.code === "invalid",
  `Unsafe host:getDebugLog export path was not rejected: ${JSON.stringify(debugExportRejected)}`);

const copiedTable = await morrow.invoke("mail-list:copyAsTable", [{
  from: "Alice <alice@example.invalid>",
  subject: "=SUM(1,2) " + "x".repeat(5000),
  received: "2026-07-10T10:00:00Z",
  link: { accountId: "syn-live", messageId: "msg-1", bodyEpoch: 0 },
}]);
assert(copiedTable?.ok === true && copiedTable.count === 1, "mail-list:copyAsTable >4KB failed");
const copiedTableTsv = await morrow.invoke("live:smokeWindowAction", { action: "readClipboard" });
assert(typeof copiedTableTsv === "string" && copiedTableTsv.includes("'=SUM(1,2)") && copiedTableTsv.includes("morrow-message://open/v1/"),
  "mail-list:copyAsTable TSV formula guard or local link missing");

const checklistAdd = await morrow.invoke("reader:privateChecklist", {
  accountId: "syn-live", messageId: "msg-1", bodyEpoch: 0, action: "add", text: "Check invoice total",
});
assert(checklistAdd?.ok === true && checklistAdd.items?.length === 1 && checklistAdd.items[0].text === "Check invoice total",
  "reader:privateChecklist add failed");
const checklistList = await morrow.invoke("reader:privateChecklist", {
  accountId: "syn-live", messageId: "msg-1", bodyEpoch: 0, action: "list",
});
assert(checklistList?.ok === true && checklistList.items?.length === 1, "reader:privateChecklist list failed");

// 6e. Standard macOS AppKit mainMenu + key equivalents + live WKWebView shortcut dispatch
const CMD = 1 << 20;
const SHIFT = 1 << 17;
const OPT = 1 << 19;
const MOD_MASK = CMD | SHIFT | OPT | (1 << 18);
const menuSnapshot = await morrow.invoke("live:smokeWindowAction", { action: "inspectMainMenu" });
assert(menuSnapshot?.windowsMenuMatches === true && menuSnapshot?.windowsMenuTitle === "Window",
  `NSApp.windowsMenu must be wired to Window submenu: ${JSON.stringify(menuSnapshot)}`);
assert(menuSnapshot?.previewEnabledOnMain === false,
  "Preview Reader as PDF must be disabled when Main window is active");
assert(menuSnapshot?.reloadEnabledOnMain === true,
  "View -> Reload must be enabled when Main window is active");
assert(
  JSON.stringify(menuSnapshot.submenus.map(s => s.title)) === JSON.stringify(["Morrow Mail", "File", "Edit", "View", "Window"]),
  "Unexpected NSApp.mainMenu top-level submenu layout",
);

const findMenuItem = (submenuTitle, itemTitle) => {
  const submenu = menuSnapshot.submenus.find(s => s.title === submenuTitle);
  const item = submenu?.items.find(i => !i.separator && i.title === itemTitle);
  assert(item, `Missing menu item ${submenuTitle} -> ${itemTitle}`);
  return item;
};
for (const [submenuTitle, itemTitle, action, keyEquivalent, mods, hasTarget] of [
  ["Morrow Mail", "About Morrow Mail", "openAboutMenu:", "", 0, true],
  ["Morrow Mail", "Settings…", "openSettingsMenu:", ",", CMD, true],
  ["Morrow Mail", "Hide Morrow Mail", "hide:", "h", CMD, false],
  ["Morrow Mail", "Hide Others", "hideOtherApplications:", "h", CMD | OPT, false],
  ["Morrow Mail", "Show All", "unhideAllApplications:", "", 0, false],
  ["Morrow Mail", "Quit Morrow Mail", "terminate:", "q", CMD, false],
  ["File", "New Mail", "newMailMenu:", "n", CMD, true],
  ["File", "Preview Reader as PDF…", "previewReaderPdf:", "", 0, true],
  ["File", "Print…", "printActiveView:", "p", CMD, true],
  ["File", "Close Window", "performClose:", "w", CMD, false],
  ["Edit", "Undo", "undo:", "z", CMD, false],
  ["Edit", "Redo", "redo:", "Z", CMD | SHIFT, false],
  ["Edit", "Cut", "cut:", "x", CMD, false],
  ["Edit", "Copy", "copy:", "c", CMD, false],
  ["Edit", "Paste", "paste:", "v", CMD, false],
  ["Edit", "Paste and Match Style", "pasteAsPlainText:", "V", CMD | OPT | SHIFT, false],
  ["Edit", "Delete", "delete:", "", 0, false],
  ["Edit", "Select All", "selectAll:", "a", CMD, false],
  ["Edit", "Find…", "findMenu:", "f", CMD, true],
  ["View", "Reload", "reloadActiveView:", "R", CMD | SHIFT, true],
  ["View", "Actual Size", "resetPageZoom:", "0", CMD, true],
  ["View", "Zoom In", "zoomPageIn:", "=", CMD, true],
  ["View", "Zoom Out", "zoomPageOut:", "-", CMD, true],
  ["Window", "Minimize", "performMiniaturize:", "m", CMD, false],
  ["Window", "Zoom", "performZoom:", "", 0, false],
  ["Window", "Bring All to Front", "arrangeInFront:", "", 0, false],
]) {
  const item = findMenuItem(submenuTitle, itemTitle);
  assert(item.action === action, `${submenuTitle} -> ${itemTitle} action mismatch: ${item.action}`);
  assert(item.keyEquivalent === keyEquivalent, `${submenuTitle} -> ${itemTitle} keyEquivalent mismatch: ${item.keyEquivalent}`);
  if (keyEquivalent) {
    assert((item.modifierMask & MOD_MASK) === mods,
      `${submenuTitle} -> ${itemTitle} modifierMask mismatch: ${item.modifierMask & MOD_MASK} !== ${mods}`);
  }
  assert(item.hasTarget === hasTarget, `${submenuTitle} -> ${itemTitle} target mismatch: ${item.hasTarget}`);
}

const editor = document.createElement("textarea");
editor.id = "smoke-shortcut-editor";
editor.spellcheck = false;
editor.setAttribute("autocorrect", "off");
editor.setAttribute("autocapitalize", "off");
editor.setAttribute("autocomplete", "off");
await settleAnimations(currentOverlayHost());
currentOverlayHost().appendChild(editor);
editor.focus();
await wait(() => document.activeElement === editor,
  `Shortcut smoke textarea did not focus (active=${document.activeElement?.tagName}#${document.activeElement?.id}, inert=${document.body.inert}, display=${getComputedStyle(editor).display}, vis=${getComputedStyle(editor).visibility})`, 40);
document.execCommand("insertText", false, "hello");
await new Promise(resolve => setTimeout(resolve, 60));
document.execCommand("insertText", false, " world");
await wait(() => editor.value === "hello world", `insertText failed: ${JSON.stringify(editor.value)}`, 40);

const cmdA = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "a" });
assert(cmdA?.matchedAction === "selectAll:" && cmdA?.miniaturizable === true &&
  (cmdA.windowHandled || cmdA.menuHandled || cmdA.responderDispatched),
  `Cmd+A dispatch failed: ${JSON.stringify(cmdA)}`);
await wait(() => editor.selectionStart === 0 && editor.selectionEnd === 11,
  `Cmd+A did not select textarea text (${editor.selectionStart}..${editor.selectionEnd}) after ${JSON.stringify(cmdA)}`, 20);

const cmdZ = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "z" });
assert(cmdZ?.matchedAction === "undo:" && (cmdZ.windowHandled || cmdZ.menuHandled || cmdZ.responderDispatched),
  `Cmd+Z dispatch failed: ${JSON.stringify(cmdZ)}`);
await wait(() => editor.value === "hello" || editor.value === "",
  `Cmd+Z did not undo textarea edit (${JSON.stringify(editor.value)}) after ${JSON.stringify(cmdZ)}`, 20);
const undoneValue = editor.value;

const cmdShiftZ = await morrow.invoke("live:smokeWindowAction", {
  action: "smokeMenuDispatch", target: "main", key: "Z", shift: true,
});
assert(cmdShiftZ?.matchedAction === "redo:" && (cmdShiftZ.windowHandled || cmdShiftZ.menuHandled || cmdShiftZ.responderDispatched),
  `Cmd+Shift+Z dispatch failed: ${JSON.stringify(cmdShiftZ)}`);
await wait(() => editor.value === "hello world" && editor.value !== undoneValue,
  `Cmd+Shift+Z did not redo textarea edit (${JSON.stringify(editor.value)}) after ${JSON.stringify(cmdShiftZ)}`, 20);
editor.remove();

// Verify View zoom actions (⌘=, ⌘-, ⌘0) and host:menuAction (⌘N, ⌘,).
assert(Math.abs((await morrow.invoke("live:smokeWindowAction", { action: "pageZoom" })) - 1.0) < 0.01,
  "Expected initial pageZoom === 1.0");
const cmdPlus = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "=" });
assert(cmdPlus?.matchedAction === "zoomPageIn:" && (cmdPlus.windowHandled || cmdPlus.menuHandled),
  `Cmd+= dispatch failed: ${JSON.stringify(cmdPlus)}`);
assert(Math.abs((await morrow.invoke("live:smokeWindowAction", { action: "pageZoom" })) - 1.1) < 0.01,
  "Zoom In did not step pageZoom to 1.1");
const cmdMinus = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "-" });
assert(cmdMinus?.matchedAction === "zoomPageOut:" && (cmdMinus.windowHandled || cmdMinus.menuHandled),
  `Cmd+- dispatch failed: ${JSON.stringify(cmdMinus)}`);
assert(Math.abs((await morrow.invoke("live:smokeWindowAction", { action: "pageZoom" })) - 1.0) < 0.01,
  "Zoom Out did not step pageZoom back to 1.0");
await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "=" });
const cmdZero = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "0" });
assert(cmdZero?.matchedAction === "resetPageZoom:" && (cmdZero.windowHandled || cmdZero.menuHandled),
  `Cmd+0 dispatch failed: ${JSON.stringify(cmdZero)}`);
assert(Math.abs((await morrow.invoke("live:smokeWindowAction", { action: "pageZoom" })) - 1.0) < 0.01,
  "Actual Size did not reset pageZoom to 1.0");

assert((await morrow.invoke("live:smokeWindowAction", { action: "validateMenuAction", selector: "printActiveView:" })) === true,
  "File -> Print… should be enabled on Main window");
const printBefore = await morrow.invoke("live:smokeWindowAction", { action: "printCount" });
const cmdP = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "p" });
assert(cmdP?.matchedAction === "printActiveView:" && (cmdP.windowHandled || cmdP.menuHandled),
  `Cmd+P dispatch failed: ${JSON.stringify(cmdP)}`);
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "printCount" })) === printBefore + 1,
  "Cmd+P did not increment printActiveView: counter", 40);

const menuEvents = [];
const offMenu = morrow.on("host:menuAction", ev => menuEvents.push(ev?.action));
const cmdN = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "n" });
assert(cmdN?.matchedAction === "newMailMenu:" && (cmdN.windowHandled || cmdN.menuHandled),
  `Cmd+N dispatch failed: ${JSON.stringify(cmdN)}`);
await wait(
  () => menuEvents.includes("new-mail")
    && $("compose")?.open === true
    && $("compose")?.dataset?.composeMode === "docked"
    && !state.composeInitializing,
  "Cmd+N host:menuAction did not open docked Compose",
  80,
);
$("compose-popout")?.click();
await wait(async () => {
  const st = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return $("compose")?.open === false
    && st?.composeCount === 1
    && Array.isArray(st.composeTitles)
    && st.composeTitles.includes("New Mail Menu Ready — Morrow Mail");
}, "Compose pop-out after Cmd+N did not open detached Compose window", 80);
await morrow.invoke("live:smokeWindowAction", { action: "closeComposeWindows" });
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.composeCount === 0,
  "Compose window did not close after Cmd+N", 60);

const cmdComma = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "," });
assert(cmdComma?.matchedAction === "openSettingsMenu:" && (cmdComma.windowHandled || cmdComma.menuHandled),
  `Cmd+, dispatch failed: ${JSON.stringify(cmdComma)}`);
await wait(() => menuEvents.includes("settings") && $("settings")?.open === true,
  "Cmd+, host:menuAction did not open Settings", 40);
$("settings-close")?.click();
if ($("settings")?.open) $("settings").close();

// Verify plain Cmd+R no longer matches View -> Reload, while Cmd+F and About dispatch host:menuAction.
const plainCmdR = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "r" });
assert(plainCmdR?.matchedAction === "" && !plainCmdR.menuHandled,
  `Plain Cmd+R unexpectedly matched a menu action: ${JSON.stringify(plainCmdR)}`);

assert((await morrow.invoke("live:smokeWindowAction", { action: "validateMenuAction", selector: "findMenu:" })) === true,
  "Edit -> Find… should be enabled on Main window");
const cmdF = await morrow.invoke("live:smokeWindowAction", { action: "smokeMenuDispatch", target: "main", key: "f" });
assert(cmdF?.matchedAction === "findMenu:" && (cmdF.windowHandled || cmdF.menuHandled),
  `Cmd+F dispatch failed: ${JSON.stringify(cmdF)}`);
await wait(() => menuEvents.includes("find"), "Cmd+F host:menuAction did not deliver find", 40);

assert((await morrow.invoke("live:smokeWindowAction", { action: "validateMenuAction", selector: "openAboutMenu:" })) === true,
  "Morrow Mail -> About Morrow Mail should be enabled");
const aboutRes = await morrow.invoke("live:smokeWindowAction", { action: "triggerAboutMenu" });
assert(aboutRes === true, `triggerAboutMenu failed: ${JSON.stringify(aboutRes)}`);
await wait(() => menuEvents.includes("about"), "About Morrow Mail host:menuAction did not deliver about", 40);
offMenu();

const cascade1 = await morrow.openComposeWindow({ title: "Cascade 1", subject: "Live Compose Assist", body: "Draft 1" });
assert(cascade1?.ok === true && Number.isSafeInteger(cascade1.id), "Failed to open first cascade Compose window");
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: cascade1.id })) === "Live Compose Ready — Morrow Mail",
  "First cascade Compose window did not become ready", 80);
const composeChrome = await morrow.invoke("live:smokeWindowAction", { action: "inspectWindowChrome" });
const c1Chrome = composeChrome?.compose?.find(w => w.id === cascade1.id);
assert(
  c1Chrome?.appearance === "NSAppearanceNameDarkAqua"
    && c1Chrome?.backgroundColorHex === "#141414"
    && c1Chrome?.fullSizeContentView === false
    && c1Chrome?.titlebarAppearsTransparent === false
    && c1Chrome?.titleVisibility === "visible",
  `Compose window appearance/titlebar mismatch: ${JSON.stringify(c1Chrome)}`,
);
const cascade2 = await morrow.openComposeWindow({ title: "Cascade 2", subject: "Live Compose Assist", body: "Draft 2" });
assert(cascade2?.ok === true && Number.isSafeInteger(cascade2.id), "Failed to open second cascade Compose window");
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: cascade2.id })) === "Live Compose Ready — Morrow Mail",
  "Second cascade Compose window did not become ready", 80);
const cascadeFrames = await morrow.invoke("live:smokeWindowAction", { action: "windowFrames" });
const c1Frame = cascadeFrames?.compose?.find(w => w.id === cascade1.id);
const c2Frame = cascadeFrames?.compose?.find(w => w.id === cascade2.id);
assert(
  c1Frame && c2Frame && (Math.abs(c2Frame.x - c1Frame.x) >= 12 || Math.abs(c2Frame.y - c1Frame.y) >= 12),
  `Cascade Compose windows overlapped: ${JSON.stringify({ c1Frame, c2Frame })}`,
);
await morrow.invoke("live:smokeWindowAction", { action: "closeComposeWindows" });
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.composeCount === 0,
  "Cascade Compose windows did not close", 60);

const cmdWCompose = await morrow.openComposeWindow({ title: "CmdW Compose", subject: "Live Compose Assist", body: "Draft" });
assert(cmdWCompose?.ok === true && Number.isSafeInteger(cmdWCompose.id), "Failed to open Cmd+W Compose window");
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: cmdWCompose.id })) === "Live Compose Ready — Morrow Mail",
  "Cmd+W Compose window did not become ready", 40);
const cmdWRes = await morrow.invoke("live:smokeWindowAction", {
  action: "smokeMenuDispatch", target: "compose", composeId: cmdWCompose.id, key: "w",
});
assert(cmdWRes?.matchedAction === "performClose:" && cmdWRes?.miniaturizable === true &&
  (cmdWRes.windowHandled || cmdWRes.menuHandled || cmdWRes.responderDispatched),
  `Cmd+W dispatch on Compose failed: ${JSON.stringify(cmdWRes)}`);
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: cmdWCompose.id })) === null,
  `Cmd+W did not close Compose window via windowShouldClose after ${JSON.stringify(cmdWRes)}`, 40);

// macOS standard Cmd+W on main window must hide the window without stopping the app or tearing down WebView,
// and clicking the Dock icon (applicationShouldHandleReopen:hasVisibleWindows:) must bring it back.
const cmdWMainRes = await morrow.invoke("live:smokeWindowAction", {
  action: "smokeMenuDispatch", target: "main", key: "w",
});
assert(
  cmdWMainRes?.matchedAction === "performClose:"
    && (cmdWMainRes.windowHandled || cmdWMainRes.menuHandled || cmdWMainRes.responderDispatched),
  `Cmd+W dispatch on Main window failed: ${JSON.stringify(cmdWMainRes)}`,
);
await wait(async () => {
  const st = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return st && st.mainVisible === false && st.shellClosed === false;
}, `Cmd+W on Main window did not hide Main while keeping app alive after ${JSON.stringify(cmdWMainRes)}`, 40);
const hiddenState = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
assert(hiddenState?.mainVisible === false && hiddenState?.shellClosed === false,
  `Main window unexpectedly terminated on Cmd+W: ${JSON.stringify(hiddenState)}`);
assert(await morrow.invoke("app:getVersion"), "IPC stopped responding after Main Cmd+W hide");
const reopenRes = await morrow.invoke("live:smokeWindowAction", { action: "reopenApp", hasVisibleWindows: false });
assert(reopenRes?.handled === true && reopenRes?.mainVisible === true && reopenRes?.shellClosed === false,
  `applicationShouldHandleReopen did not restore Main window: ${JSON.stringify(reopenRes)}`);

// Z2-03: Cmd+Q / terminate: must route open Compose windows through requestComposeClose instead of bypassing them.
const cmdQCompose = await morrow.openComposeWindow({ title: "CmdQ Compose", subject: "Live Compose Assist", body: "Draft" });
assert(cmdQCompose?.ok === true && Number.isSafeInteger(cmdQCompose.id), "Failed to open Cmd+Q Compose window");
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: cmdQCompose.id })) === "Live Compose Ready — Morrow Mail",
  "Cmd+Q Compose window did not become ready", 40);
const cmdWWithCompose = await morrow.invoke("live:smokeWindowAction", {
  action: "smokeMenuDispatch", target: "main", key: "w",
});
assert(
  cmdWWithCompose?.matchedAction === "performClose:"
    && (cmdWWithCompose.windowHandled || cmdWWithCompose.menuHandled || cmdWWithCompose.responderDispatched),
  `Cmd+W dispatch on Main window with Compose open failed: ${JSON.stringify(cmdWWithCompose)}`,
);
await wait(async () => {
  const st = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return st && st.mainVisible === false && st.shellClosed === false;
}, "Main window did not hide on Cmd+W while Compose was open", 40);
const reopenWithVisible = await morrow.invoke("live:smokeWindowAction", {
  action: "reopenApp", hasVisibleWindows: true,
});
assert(
  reopenWithVisible?.handled === true && reopenWithVisible?.mainVisible === true && reopenWithVisible?.shellClosed === false,
  `applicationShouldHandleReopen(hasVisibleWindows=true) did not restore hidden Main window: ${JSON.stringify(reopenWithVisible)}`,
);
const termWithCompose = await morrow.invoke("live:smokeWindowAction", { action: "triggerTerminate" });
assert(
  termWithCompose?.terminated === false && termWithCompose?.shellClosed === false,
  `terminate: bypassed open Compose protection: ${JSON.stringify(termWithCompose)}`,
);
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: cmdQCompose.id })) === null,
  "terminate: did not drive Compose window through compose:requestClose", 40);

const finalState = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
assert(finalState?.pasteboardUnchanged === true, "Smoke run modified host NSPasteboard");

// 7. Unknown channels remain rejected, and credential / destructive boundaries fail closed
for (const [channel, payload] of [
  ["mail:doesNotExist", {}],
  ["receipt-pdf:save", {}],
  ["host:updatePrepared", {}],
]) {
  assert(await rejection(channel, payload) === "Unsupported channel", `Unsupported channel leaked: ${channel}`);
}

const assertFailClosedOrUnwired = async (channel, payload) => {
  try {
    const res = await morrow.invoke(channel, payload);
    assert(
      res && (res.success === false || res.ok === false),
      `Credential/destructive boundary did not fail closed: ${channel}`,
    );
  } catch (error) {
    assert(String(error?.message ?? error) === "Unsupported channel", `Unexpected error on ${channel}: ${error?.message ?? error}`);
  }
};

for (const [channel, payload] of [
  ["mail:connectImapSmtp", {}],
  ["mail:addAccount", {}],
  ["mail:listFromNetwork", { accountId: "syn-live", folderId: "INBOX" }],
  ["mail:send", {}],
  ["mail:delete", {}],
  ["host:aiTest", {}],
  ["bot:mintGrant", {}],
]) {
  await assertFailClosedOrUnwired(channel, payload);
}

try {
  const oauth = await morrow.invoke("mail:oauthStatus", {});
  const text = JSON.stringify(oauth);
  assert(
    oauth && typeof oauth.success === "boolean" && !/refresh_token|access_token|client_secret/i.test(text),
    "mail:oauthStatus leaked credential material or invalid envelope",
  );
} catch (error) {
  assert(String(error?.message ?? error) === "Unsupported channel", `Unexpected error on mail:oauthStatus: ${error?.message ?? error}`);
}

// Z2-03: Resize Main without explicitly saving and terminate via NSApp terminate: to verify Cmd+Q persists bounds.
const resizedMain = await morrow.invoke("live:smokeWindowAction", {
  action: "resizeMainBounds", width: 860, height: 560,
});
assert(resizedMain === true, "Failed to resize Main window before terminate:");
const armedTerm = await morrow.invoke("live:smokeWindowAction", { action: "armTerminateOnFinish" });
assert(armedTerm === true, "Failed to arm terminate-on-finish");

return "Live non-credential Rust IPC handlers passed in WKWebView";
