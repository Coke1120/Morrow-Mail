(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowCalendarSearch = api;
})(typeof window === "object" ? window : globalThis, function () {
  "use strict";

  const MAX_QUERY_LENGTH = 200;

  function pad2(value) {
    return String(value).padStart(2, "0");
  }

  function dayStamp(year, month, day) {
    return `${String(year).padStart(4, "0")}-${pad2(month + 1)}-${pad2(day)}`;
  }

  function eventCoversMonth(event, year, month) {
    if (!event || !event.start) return false;
    if (!Number.isInteger(year) || !Number.isInteger(month) || month < 0 || month > 11) return false;
    const first = new Date(year, month, 1);
    const after = new Date(year, month + 1, 1);
    const firstStamp = dayStamp(year, month, 1);
    const afterStamp = dayStamp(after.getFullYear(), after.getMonth(), after.getDate());
    if (event.allDay) {
      const startDay = String(event.start).slice(0, 10);
      if (!/^\d{4}-\d{2}-\d{2}$/.test(startDay)) return false;
      const endDay = String(event.end || "").slice(0, 10);
      if (/^\d{4}-\d{2}-\d{2}$/.test(endDay) && endDay > startDay) {
        return startDay < afterStamp && endDay > firstStamp;
      }
      return startDay >= firstStamp && startDay < afterStamp;
    }
    const startMs = Date.parse(event.start);
    if (!Number.isFinite(startMs)) return false;
    const endMs = Date.parse(event.end);
    if (Number.isFinite(endMs) && endMs > startMs) {
      return startMs < after.getTime() && endMs > first.getTime();
    }
    return startMs >= first.getTime() && startMs < after.getTime();
  }

  function startSortValue(event) {
    if (!event || !event.start) return NaN;
    if (event.allDay && /^\d{4}-\d{2}-\d{2}/.test(String(event.start))) {
      return Date.parse(String(event.start).slice(0, 10) + "T00:00:00");
    }
    return Date.parse(event.start);
  }

  function compareEvents(left, right, calendarNames) {
    const timeDiff = startSortValue(left) - startSortValue(right);
    if (Number.isFinite(timeDiff) && timeDiff !== 0) return timeDiff;
    if (!!left?.allDay !== !!right?.allDay) return left?.allDay ? -1 : 1;
    const rawDiff = String(left?.start || "").localeCompare(String(right?.start || ""));
    if (rawDiff !== 0) return rawDiff;
    const titleDiff = String(left?.title || "").localeCompare(String(right?.title || ""), undefined, { sensitivity: "base" });
    if (titleDiff !== 0) return titleDiff;
    const leftCal = calendarNames.get(String(left?.calendarId || "")) || String(left?.calendarId || "");
    const rightCal = calendarNames.get(String(right?.calendarId || "")) || String(right?.calendarId || "");
    const calDiff = leftCal.localeCompare(rightCal, undefined, { sensitivity: "base" });
    if (calDiff !== 0) return calDiff;
    return String(left?.id || "").localeCompare(String(right?.id || ""));
  }

  function search(query, context = {}) {
    const raw = typeof query === "string" ? query.slice(0, MAX_QUERY_LENGTH).trim() : "";
    if (!raw) return { ok: true, query: "", results: [] };
    if (context.authFailed) return { ok: false, reason: "needs_auth", query: raw, results: [] };

    const payload = context.payload;
    if (!payload || typeof payload !== "object" || Array.isArray(payload) || payload.api !== true) {
      return { ok: false, reason: (payload && payload.reason) || "needs_auth", query: raw, results: [] };
    }
    const accountId = context.accountId ? String(context.accountId) : "";
    if (accountId && payload.accountId && String(payload.accountId) !== accountId) {
      return { ok: false, reason: "account_mismatch", query: raw, results: [] };
    }

    const calendars = (Array.isArray(payload.calendars) ? payload.calendars : [])
      .filter((calendar) => calendar && calendar.id);
    if (!calendars.length) return { ok: false, reason: "no_calendars", query: raw, results: [] };

    const calendarNames = new Map(calendars.map((calendar) => [String(calendar.id), String(calendar.name || calendar.id)]));
    const checkedIds = Array.isArray(context.checkedCalendarIds) ? context.checkedCalendarIds : [];
    const checkedSet = new Set(checkedIds.map((id) => String(id || "")).filter((id) => id && calendarNames.has(id)));
    if (!checkedSet.size) return { ok: true, query: raw, results: [] };

    const filterMonth = Number.isInteger(context.year) && Number.isInteger(context.month);
    const needle = raw.toLowerCase();
    const events = Array.isArray(payload.events) ? payload.events : [];
    const matched = [];

    for (const event of events) {
      if (!event || !event.id || !event.start) continue;
      const calendarId = String(event.calendarId || "");
      if (!calendarId || !checkedSet.has(calendarId)) continue;
      if (filterMonth && !eventCoversMonth(event, context.year, context.month)) continue;
      // Only event title and location are indexed; descriptions and meeting links stay out of search.
      const title = typeof event.title === "string" ? event.title : "";
      const location = typeof event.location === "string" ? event.location : "";
      if (!title.toLowerCase().includes(needle) && !location.toLowerCase().includes(needle)) continue;
      matched.push(event);
    }

    matched.sort((left, right) => compareEvents(left, right, calendarNames));
    return {
      ok: true,
      query: raw,
      results: matched.map((event) => ({
        event,
        calendarName: calendarNames.get(String(event.calendarId)) || String(event.calendarId),
      })),
    };
  }

  return {
    MAX_QUERY_LENGTH,
    eventCoversMonth,
    compareEvents,
    search,
  };
});
