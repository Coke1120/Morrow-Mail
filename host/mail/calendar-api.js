const { apiJson, safeId, cleanName, safeNext } = require("./provider-http");
const { projectDates } = require("./calendar-dates-rust");

const GOOGLE_ROOT = "https://www.googleapis.com/calendar/v3";
const GRAPH_ROOT = "https://graph.microsoft.com/v1.0/me";
const MAX_PAGES = 5;
const MAX_EVENTS = 500;

function calendarPath(provider, calendarId, suffix) {
  const id = safeId(calendarId);
  if (!id) return "";
  if (provider === "google") {
    return `${GOOGLE_ROOT}/calendars/${encodeURIComponent(id)}${suffix}`;
  }
  if (provider === "microsoft") {
    return `${GRAPH_ROOT}/calendars/${encodeURIComponent(id)}${suffix}`;
  }
  return "";
}

function normalizeGoogleCalendar(item) {
  if (!item || !safeId(item.id)) return null;
  const id = safeId(item.id);
  return {
    id,
    name: cleanName(item.summary) || id,
    primary: item.primary === true,
  };
}

function normalizeGraphCalendar(item) {
  if (!item || !safeId(item.id)) return null;
  const id = safeId(item.id);
  return {
    id,
    name: cleanName(item.name) || id,
    primary: item.isDefaultCalendar === true,
  };
}

function plainDescription(value, limit = 8000) {
  const stripped = String(value || "")
    .replace(/<a\b[^>]*\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))[^>]*>([\s\S]*?)<\/a>/gi,
      (match, double, single, bare, label) => {
        const target = double || single || bare || "";
        return /^(https?:\/\/|mailto:)/i.test(target) ? `${label} (${target})` : label;
      })
    .replace(/<br\s*\/?>/gi, "\n")
    .replace(/<\/p>/gi, "\n")
    .replace(/<[^>]*>/g, " ")
    .replace(/&nbsp;/gi, " ")
    .replace(/&amp;/gi, "&")
    .replace(/&lt;/gi, "<")
    .replace(/&gt;/gi, ">")
    .replace(/\r\n/g, "\n")
    .replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/g, "")
    .replace(/[ \t]+\n/g, "\n")
    .replace(/[ \t]{2,}/g, " ")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
  if (!stripped) return "";
  return limit > 0 && stripped.length > limit ? stripped.slice(0, limit) : stripped;
}

function eventTitle(value) {
  const title = String(value || "");
  // Read previews are not replacement values. Keep a bounded preview and let
  // the editor omit unchanged titles, including untitled and longer events.
  return { title: title.slice(0, 200), ...(title.length > 200 ? { titleTruncated: true } : {}) };
}

function normalizeGoogleEvent(item, calendarId) {
  if (!item || !safeId(item.id) || item.status === "cancelled") return null;
  const start = item.start && (item.start.dateTime || item.start.date) || "";
  const end = item.end && (item.end.dateTime || item.end.date) || "";
  if (!start) return null;
  const allDay = !!(item.start && item.start.date && !item.start.dateTime);
  const fullDescription = plainDescription(item.description, 0);
  return {
    id: safeId(item.id),
    calendarId: safeId(calendarId) || "",
    ...eventTitle(item.summary),
    start: allDay ? String(start).slice(0, 10) : start,
    end: end ? (allDay ? String(end).slice(0, 10) : end) : "",
    allDay,
    ...(item.transparency === "transparent" ? { blocksAvailability: false } : {}),
    location: cleanName(item.location) || "",
    description: fullDescription.slice(0, 8000),
    ...(fullDescription.length > 8000 ? { descriptionTruncated: true } : {}),
  };
}

function zonedDateTime(value, timeZone, allDay) {
  const raw = String(value || "").trim();
  if (!raw) return "";
  if (allDay) return raw.slice(0, 10);
  if (/[zZ]$|[+-]\d{2}:?\d{2}$/.test(raw)) return raw;
  if (String(timeZone || "").toUpperCase() === "UTC") return raw.replace(/\.0+$/, "") + "Z";
  return raw;
}

function normalizeGraphEvent(item, calendarId, dates) {
  if (!item || !safeId(item.id)) return null;
  const rawStart = item.start && item.start.dateTime || "";
  const rawEnd = item.end && item.end.dateTime || "";
  if (!rawStart) return null;
  const allDay = item.isAllDay === true;
  const startZone = item.start && item.start.timeZone;
  const endZone = item.end && item.end.timeZone;
  const fullDescription = item.body && String(item.body.contentType).toLowerCase() === "text"
    ? String(item.body.content || "") : plainDescription((item.body && item.body.content) || item.bodyPreview, 0);
  return {
    id: safeId(item.id),
    calendarId: safeId(calendarId) || "",
    ...eventTitle(item.subject),
    start: dates?.[0] ?? zonedDateTime(rawStart, startZone, allDay),
    end: dates?.[1] ?? (rawEnd ? zonedDateTime(rawEnd, endZone, allDay) : ""),
    allDay,
    ...(item.showAs === "free" ? { blocksAvailability: false } : {}),
    location: cleanName(item.location && item.location.displayName) || "",
    description: fullDescription.slice(0, 8000),
    ...(fullDescription.length > 8000 ? { descriptionTruncated: true } : {}),
  };
}

function googleEventBody(draft) {
  const allDay = !!(draft && draft.allDay);
  const body = {};
  if (Object.prototype.hasOwnProperty.call(draft, "title")) body.summary = draft.title;
  if (Object.hasOwn(draft, "start") && allDay) {
    body.start = { date: String(draft.start).slice(0, 10) };
    body.end = { date: String(draft.end).slice(0, 10) };
  } else if (Object.hasOwn(draft, "start")) {
    body.start = { dateTime: draft.start, timeZone: "UTC" };
    body.end = { dateTime: draft.end, timeZone: "UTC" };
  }
  const location = cleanName(draft && draft.location);
  if (draft && Object.prototype.hasOwnProperty.call(draft, "location")) body.location = location;
  if (draft && Object.prototype.hasOwnProperty.call(draft, "description")) {
    body.description = String(draft.description || "").replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  }
  return body;
}

function graphEventBody(draft) {
  const allDay = !!(draft && draft.allDay);
  const body = Object.hasOwn(draft, "allDay") ? { isAllDay: allDay } : {};
  if (Object.prototype.hasOwnProperty.call(draft, "title")) body.subject = draft.title;
  if (Object.hasOwn(draft, "start") && allDay) {
    body.start = { dateTime: String(draft.start).slice(0, 10) + "T00:00:00", timeZone: "UTC" };
    body.end = { dateTime: String(draft.end).slice(0, 10) + "T00:00:00", timeZone: "UTC" };
  } else if (Object.hasOwn(draft, "start")) {
    body.start = { dateTime: draft.start, timeZone: "UTC" };
    body.end = { dateTime: draft.end, timeZone: "UTC" };
  }
  const location = cleanName(draft && draft.location);
  if (draft && Object.prototype.hasOwnProperty.call(draft, "location")) body.location = { displayName: location };
  if (draft && Object.prototype.hasOwnProperty.call(draft, "description")) {
    body.body = { contentType: "Text", content: String(draft.description || "") };
  }
  return body;
}

function incompleteCalendarList(source) {
  const error = new Error(source + " returned an incomplete calendar list. Saved calendar selections have not been changed; try again or use the provider.");
  error.code = "provider";
  return error;
}

function pageToken(value) {
  const token = String(value || "");
  if (!/^[A-Za-z0-9_\-]{1,512}$/.test(token)) return "";
  return token;
}

async function listGoogleCalendars(accessToken, fetchImpl) {
  const url = new URL(`${GOOGLE_ROOT}/users/me/calendarList`);
  url.searchParams.set("maxResults", "100");
  const rows = [];
  const seen = new Set();
  for (let page = 0; page < MAX_PAGES; page += 1) {
    const json = await apiJson(url.toString(), accessToken, { fetchImpl });
    if (!Array.isArray(json.items)) {
      const error = new Error("Google Calendar did not return a calendar list.");
      error.code = "provider";
      throw error;
    }
    rows.push(...json.items.map(normalizeGoogleCalendar).filter(Boolean));
    if (!json.nextPageToken) return rows;
    const token = pageToken(json.nextPageToken);
    if (!token || seen.has(token)) break;
    seen.add(token);
    url.searchParams.set("pageToken", token);
  }
  throw incompleteCalendarList("Google Calendar");
}

async function listGraphCalendars(accessToken, fetchImpl) {
  const url = new URL(`${GRAPH_ROOT}/calendars`);
  url.searchParams.set("$top", "100");
  url.searchParams.set("$select", "id,name,isDefaultCalendar");
  const rows = [];
  let next = url.toString();
  const seen = new Set();
  let pages = 0;
  while (next) {
    pages += 1;
    if (pages > MAX_PAGES || seen.has(next)) throw incompleteCalendarList("Outlook");
    seen.add(next);
    const json = await apiJson(next, accessToken, { fetchImpl });
    const items = Array.isArray(json.value) ? json.value : null;
    if (!items) {
      const error = new Error("Outlook did not return a calendar list.");
      error.code = "provider";
      throw error;
    }
    rows.push(...items.map(normalizeGraphCalendar).filter(Boolean));
    const rawNext = json["@odata.nextLink"];
    if (rawNext == null || rawNext === "") return rows;
    next = safeNext(rawNext, "graph.microsoft.com");
    if (!next) throw incompleteCalendarList("Outlook");
  }
  return rows;
}

async function listCalendars(provider, accessToken, fetchImpl) {
  if (provider === "google") return listGoogleCalendars(accessToken, fetchImpl);
  if (provider === "microsoft") return listGraphCalendars(accessToken, fetchImpl);
  return [];
}

async function listGoogleEvents(accessToken, calendarId, range, fetchImpl) {
  const events = [];
  const result = { events, truncated: true };
  let token = "";
  const seen = new Set();
  for (let page = 0; page < MAX_PAGES; page += 1) {
    const url = new URL(calendarPath("google", calendarId, "/events"));
    url.searchParams.set("timeMin", range.timeMin);
    url.searchParams.set("timeMax", range.timeMax);
    url.searchParams.set("singleEvents", "true");
    url.searchParams.set("orderBy", "startTime");
    url.searchParams.set("maxResults", "100");
    if (token) url.searchParams.set("pageToken", token);
    const key = url.toString();
    if (seen.has(key)) break;
    seen.add(key);
    const json = await apiJson(key, accessToken, { fetchImpl });
    const items = Array.isArray(json.items) ? json.items : null;
    if (!items) {
      const error = new Error("Google Calendar did not return events.");
      error.code = "provider";
      throw error;
    }
    for (const item of items) {
      const event = normalizeGoogleEvent(item, calendarId);
      if (event) events.push(event);
      else if (item && safeId(item.id) && item.status !== "cancelled") result.availabilityIncomplete = true;
      if (events.length >= MAX_EVENTS) return result;
    }
    const rawToken = json.nextPageToken;
    if (rawToken == null || rawToken === "") {
      result.truncated = false;
      return result;
    }
    token = typeof rawToken === "string" ? pageToken(rawToken) : "";
    if (!token) break;
  }
  return result;
}

async function listGraphEvents(accessToken, calendarId, range, fetchImpl) {
  const events = [];
  const result = { events, truncated: true };
  const url = new URL(calendarPath("microsoft", calendarId, "/calendarView"));
  url.searchParams.set("startDateTime", range.timeMin);
  url.searchParams.set("endDateTime", range.timeMax);
  url.searchParams.set("$top", "100");
  url.searchParams.set("$select", "id,subject,start,end,isAllDay,location,bodyPreview,showAs");
  let next = url.toString();
  const seen = new Set();
  let pages = 0;
  while (next) {
    pages += 1;
    if (pages > MAX_PAGES || seen.has(next)) break;
    seen.add(next);
    const json = await apiJson(next, accessToken, { fetchImpl });
    const items = Array.isArray(json.value) ? json.value : null;
    if (!items) {
      const error = new Error("Outlook did not return events.");
      error.code = "provider";
      throw error;
    }
    const projected = projectDates(items);
    const dates = projected && await projected;
    if (projected) accessToken?.check?.();
    for (const [index, item] of items.entries()) {
      const event = normalizeGraphEvent(item, calendarId, dates?.[index]);
      if (event) events.push(event);
      else if (item && safeId(item.id)) result.availabilityIncomplete = true;
      if (events.length >= MAX_EVENTS) return result;
    }
    const rawNext = json["@odata.nextLink"];
    if (rawNext == null || rawNext === "") {
      result.truncated = false;
      return result;
    }
    next = safeNext(rawNext, "graph.microsoft.com");
  }
  return result;
}

async function listEvents(provider, accessToken, calendarId, range, fetchImpl) {
  if (!calendarPath(provider, calendarId, "")) {
    const error = new Error("Choose a calendar.");
    error.code = "invalid";
    throw error;
  }
  if (provider === "google") return listGoogleEvents(accessToken, calendarId, range, fetchImpl);
  if (provider === "microsoft") return listGraphEvents(accessToken, calendarId, range, fetchImpl);
  return { events: [], truncated: false };
}

async function listEventsForIds(provider, accessToken, calendarIds, range, fetchImpl) {
  const events = [];
  const fetched = [];
  const incompleteCalendarIds = [];
  let truncated = false;
  const ids = Array.isArray(calendarIds) ? calendarIds : [];
  const results = new Array(ids.length);
  let cursor = 0, failure = null;
  await Promise.all(Array.from({ length: Math.min(2, ids.length) }, async () => {
    while (!failure && cursor < ids.length) {
      const index = cursor++;
      try { results[index] = await listEvents(provider, accessToken, ids[index], range, fetchImpl); }
      catch (error) { failure ||= error; }
    }
  }));
  if (failure) throw failure;
  for (const [index, listed] of results.entries()) {
    fetched.push(ids[index]);
    if (listed.events.length) events.push(...listed.events);
    if (listed.truncated) truncated = true;
    if (listed.truncated || listed.availabilityIncomplete) incompleteCalendarIds.push(ids[index]);
  }
  return { events, truncated, calendarIds: fetched, ...(incompleteCalendarIds.length ? { incompleteCalendarIds } : {}) };
}

function invalidEvent(message) {
  const error = new Error(message);
  error.code = "invalid";
  return error;
}

function writeEvent(draft, updating = false) {
  const title = cleanName(draft && draft.title);
  const hasTitle = !!draft && Object.prototype.hasOwnProperty.call(draft, "title");
  if ((!updating || hasTitle) && !title) throw invalidEvent("Add a title of at most 200 characters.");
  const location = cleanName(draft && draft.location);
  const optional = hasTitle ? { title } : {};
  if (draft && Object.prototype.hasOwnProperty.call(draft, "description")) {
    optional.description = String(draft.description || "").replace(/\r\n/g, "\n")
      .replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/g, "").trim();
    if (optional.description.length > 8000) throw invalidEvent("This description is too long for this editor. Leave it unchanged or edit it with the calendar provider.");
  }
  if (draft && Object.prototype.hasOwnProperty.call(draft, "location")) optional.location = location;
  if (updating && !["start", "end", "allDay"].some((field) => Object.hasOwn(draft, field))) return optional;
  if (draft && draft.allDay === true) {
    const start = String(draft.start || "").slice(0, 10);
    const end = String(draft.end || "").slice(0, 10);
    if (!/^\d{4}-\d{2}-\d{2}$/.test(start) || !/^\d{4}-\d{2}-\d{2}$/.test(end) || end <= start) {
      throw invalidEvent("Pick a start date and a later end date.");
    }
    return { start, end, allDay: true, ...optional };
  }
  const startMs = Date.parse(draft && draft.start);
  const endMs = Date.parse(draft && draft.end);
  if (!Number.isFinite(startMs) || !Number.isFinite(endMs) || endMs <= startMs) {
    throw invalidEvent("Pick a start and a later end.");
  }
  const body = {
    start: new Date(startMs).toISOString(),
    end: new Date(endMs).toISOString(),
    allDay: false,
    ...optional,
  };
  return body;
}

async function sendEvent(provider, accessToken, calendarId, url, body, method, fetchImpl, headers) {
  if (!url) throw invalidEvent("Choose a calendar.");
  if (provider === "google") {
    const payload = googleEventBody(body);
    if (body.operationId) payload.id = body.operationId;
    const json = await apiJson(url, accessToken, { method, fetchImpl, headers, body: payload });
    const event = normalizeGoogleEvent(json, calendarId);
    if (!event) {
      const error = new Error(method === "POST" ? "Google Calendar did not return the new event." : "Google Calendar did not return the event.");
      error.code = "provider";
      throw error;
    }
    return event;
  }
  if (provider === "microsoft") {
    const payload = graphEventBody(body);
    if (body.operationId) payload.transactionId = body.operationId;
    const json = await apiJson(url, accessToken, { method, fetchImpl, headers, body: payload });
    const event = normalizeGraphEvent(json, calendarId);
    if (!event) {
      const error = new Error(method === "POST" ? "Outlook did not return the new event." : "Outlook did not return the event.");
      error.code = "provider";
      throw error;
    }
    return event;
  }
  const error = new Error("Calendar needs a Google or Microsoft account.");
  error.code = "imap_only";
  throw error;
}

async function createEvent(provider, accessToken, calendarId, draft, fetchImpl) {
  const body = writeEvent(draft);
  if (draft && Object.hasOwn(draft, "operationId")) {
    if (typeof draft.operationId !== "string" || !/^[a-f0-9]{32}$/.test(draft.operationId)) throw invalidEvent("Use a valid calendar creation operation id.");
    body.operationId = draft.operationId;
  }
  const suffix = "/events";
  const url = provider === "google" || provider === "microsoft" ? calendarPath(provider, calendarId, suffix) : "";
  try {
    return await sendEvent(provider, accessToken, calendarId, url, body, "POST", fetchImpl);
  } catch (error) {
    if (provider !== "google" || error.status !== 409 || !body.operationId) throw error;
    const existing = await apiJson(url + "/" + encodeURIComponent(body.operationId), accessToken, { fetchImpl });
    const event = normalizeGoogleEvent(existing, calendarId);
    const expected = normalizeGoogleEvent({ ...googleEventBody(body), id: body.operationId }, calendarId);
    if (event && event.id === body.operationId && ["title", "allDay", "location", "description"].every((field) => event[field] === expected[field])
        && ["start", "end"].every((field) => event.allDay ? event[field] === expected[field] : Date.parse(event[field]) === Date.parse(expected[field]))) return event;
    const conflict = new Error("An event already exists for this creation attempt with different content. Check the provider before creating another event.");
    conflict.code = "conflict";
    throw conflict;
  }
}

async function updateEvent(provider, accessToken, calendarId, eventId, draft, fetchImpl) {
  const id = safeId(eventId);
  if (!id) throw invalidEvent("Choose an event.");
  const body = writeEvent(draft, true);
  const suffix = "/events/" + encodeURIComponent(id);
  const url = provider === "google" || provider === "microsoft" ? calendarPath(provider, calendarId, suffix) : "";
  let headers;
  const providerName = provider === "google" ? "Google Calendar" : "Outlook";
  if (["google", "microsoft"].includes(provider) && Object.prototype.hasOwnProperty.call(body, "description")) {
    // A list description can be a preview. Validate the complete baseline and
    // condition the replacement on its revision, for both providers.
    const current = await apiJson(url, accessToken, { fetchImpl });
    const full = provider === "google"
      ? (current.description == null ? "" : typeof current.description === "string" ? plainDescription(current.description, 0) : null)
      : current.body && typeof current.body.content === "string"
        ? String(current.body.contentType).toLowerCase() === "text" ? current.body.content : plainDescription(current.body.content, 0) : null;
    if (safeId(current.id) !== id || full == null || full.length > 8000 || provider === "microsoft" && current.isOnlineMeeting === true
        || typeof draft.descriptionBase !== "string" || full.trim() !== draft.descriptionBase.trim()) {
      const error = new Error(`The full ${providerName} description cannot be safely replaced from this preview. Edit it with the calendar provider, or leave it unchanged to save other fields.`);
      error.code = "conflict";
      throw error;
    }
    const revision = provider === "google" ? current.etag : current["@odata.etag"];
    if (typeof revision !== "string" || !revision || revision.length > 1024 || /[\r\n]/.test(revision)) {
      const error = new Error(`${providerName} did not confirm the event revision. Refresh the calendar before changing its description.`);
      error.code = "conflict";
      throw error;
    }
    headers = { "if-match": revision };
  }
  try {
    return await sendEvent(provider, accessToken, calendarId, url, body, "PATCH", fetchImpl, headers);
  } catch (error) {
    if (error.status === 412) {
      error.code = "conflict";
      error.message = `This event changed in ${providerName}. Refresh the calendar and review the description before saving again.`;
    }
    throw error;
  }
}

async function deleteEvent(provider, accessToken, calendarId, eventId, fetchImpl) {
  const id = safeId(eventId);
  if (!id) throw invalidEvent("Choose an event.");
  if (provider !== "google" && provider !== "microsoft") {
    const error = new Error("Calendar needs a Google or Microsoft account.");
    error.code = "imap_only";
    throw error;
  }
  const url = calendarPath(provider, calendarId, "/events/" + encodeURIComponent(id));
  if (!url) throw invalidEvent("Choose a calendar.");
  await apiJson(url, accessToken, { method: "DELETE", fetchImpl });
  return { id, calendarId: safeId(calendarId) || "", deleted: true };
}

function preferredCalendarId(calendars) {
  const rows = Array.isArray(calendars) ? calendars : [];
  const primary = rows.find((calendar) => calendar && calendar.primary && calendar.id);
  if (primary) return primary.id;
  const first = rows.find((calendar) => calendar && calendar.id);
  return first ? first.id : "";
}

function selectedCalendarIds(calendars, params) {
  const known = new Set();
  for (const calendar of Array.isArray(calendars) ? calendars : []) {
    if (calendar && calendar.id) known.add(calendar.id);
  }
  const picked = [];
  const raw = params && Array.isArray(params.calendarIds) ? params.calendarIds : [];
  for (const item of raw) {
    const id = String(item || "");
    if (!known.has(id) || picked.includes(id)) continue;
    picked.push(id);
  }
  if (picked.length) return picked;
  const single = params && params.calendarId ? String(params.calendarId) : "";
  if (known.has(single)) return [single];
  const preferred = preferredCalendarId(calendars);
  return preferred ? [preferred] : [];
}

module.exports = {
  GOOGLE_ROOT,
  normalizeGoogleCalendar,
  normalizeGraphCalendar,
  normalizeGoogleEvent,
  normalizeGraphEvent,
  googleEventBody,
  graphEventBody,
  calendarPath,
  listCalendars,
  listEvents,
  listEventsForIds,
  createEvent,
  updateEvent,
  deleteEvent,
  plainDescription,
  writeEvent,
  preferredCalendarId,
  selectedCalendarIds,
  pageToken,
};
