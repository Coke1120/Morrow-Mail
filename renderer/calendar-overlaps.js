(function () {
  "use strict";

  const ISO_TIME = /^(\d{4}-\d{2}-\d{2})T(?:[01]\d|2[0-3]):[0-5]\d(?::[0-5]\d(?:\.(\d{1,9}))?)?(Z|[+-](?:[01]\d|2[0-3]):?[0-5]\d)$/i;

  function civilDateUtc(day) {
    if (typeof day !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(day)) return NaN;
    const utc = Date.parse(day + "T00:00:00Z");
    return Number.isFinite(utc) && new Date(utc).toISOString().slice(0, 10) === day ? utc : NaN;
  }

  function parseTimedInstant(value) {
    if (typeof value !== "string" || value.length > 35) return null;
    const parts = ISO_TIME.exec(value);
    if (!parts || /^-(?:00:?00)$/.test(parts[3]) || !Number.isFinite(civilDateUtc(parts[1]))) return null;
    const ms = Date.parse(value);
    if (!Number.isFinite(ms)) return null;
    const subMsNanos = Number((parts[2] || "").slice(3).padEnd(6, "0"));
    return { ms, subMsNanos };
  }

  function allDayTime(value) {
    if (typeof value !== "string") return NaN;
    let day = "";
    if (value.length === 10) {
      day = value;
    } else if (value.length <= 35) {
      const parts = ISO_TIME.exec(value);
      if (!parts || /^-(?:00:?00)$/.test(parts[3])) return NaN;
      day = parts[1];
    }
    if (!Number.isFinite(civilDateUtc(day))) return NaN;
    return Date.parse(day + "T00:00:00");
  }

  function eventInterval(startValue, endValue, allDay) {
    if (allDay === true) {
      const startMs = allDayTime(startValue);
      const endMs = allDayTime(endValue);
      if (!(startMs < endMs)) return null;
      return { startMs, endMs };
    }
    if (allDay === false) {
      const start = parseTimedInstant(startValue);
      const end = parseTimedInstant(endValue);
      if (!start || !end) return null;
      if (!(end.ms > start.ms || (end.ms === start.ms && end.subMsNanos > start.subMsNanos))) return null;
      return { startMs: start.ms, endMs: end.ms + Number(end.subMsNanos > 0) };
    }
    return null;
  }

  function inspect(proposed, checkedIds, payload, editingKey, eventKey) {
    if (!proposed || typeof proposed !== "object" || typeof proposed.allDay !== "boolean") return null;
    const proposedInterval = eventInterval(proposed.start, proposed.end, proposed.allDay);
    if (!proposedInterval) return null;
    const { startMs, endMs } = proposedInterval;

    const overlaps = new Map();
    const requestedIds = Array.isArray(checkedIds)
      ? [...new Set(checkedIds.filter(id => typeof id === "string" && id.length > 0))]
      : [];
    if (!requestedIds.length || !payload || typeof payload !== "object") {
      return { overlaps, complete: false };
    }

    const min = parseTimedInstant(payload.timeMin);
    const max = parseTimedInstant(payload.timeMax);
    const from = min ? min.ms + Number(min.subMsNanos > 0) : NaN;
    const until = max ? max.ms : NaN;
    if (!(from < until) || startMs >= until || endMs <= from) {
      return { overlaps, complete: false };
    }

    const returned = new Set(Array.isArray(payload.calendarIds) ? payload.calendarIds : []);
    const names = new Map(
      (Array.isArray(payload.calendars) ? payload.calendars : [])
        .filter(row => row && typeof row.id === "string" && row.id)
        .map(row => [row.id, row.name || row.id]),
    );
    const checked = new Set(requestedIds.filter(id => returned.has(id) && names.has(id)));
    const hasIncomplete = Object.hasOwn(payload, "incompleteCalendarIds")
      ? (!Array.isArray(payload.incompleteCalendarIds) || payload.incompleteCalendarIds.length > 0)
      : false;
    let complete = payload.api !== false && from <= startMs && endMs <= until &&
      checked.size === requestedIds.length && payload.truncated === false &&
      !hasIncomplete && Array.isArray(payload.events);
    const coveredStart = Math.max(startMs, from);
    const coveredEnd = Math.min(endMs, until);
    const canMatchEditing = Boolean(editingKey) && typeof eventKey === "function";

    for (const event of Array.isArray(payload.events) ? payload.events : []) {
      if (!event || typeof event !== "object" || typeof event.calendarId !== "string" || !event.calendarId) {
        complete = false;
        continue;
      }
      if (!checked.has(event.calendarId) || event.blocksAvailability === false ||
        (canMatchEditing && eventKey(event) === editingKey)) continue;
      const interval = eventInterval(event.start, event.end, event.allDay);
      if (!interval) {
        complete = false;
        continue;
      }
      if (interval.startMs >= coveredEnd || interval.endMs <= coveredStart) continue;
      const item = overlaps.get(event.calendarId);
      if (item) item.count += 1;
      else overlaps.set(event.calendarId, { name: names.get(event.calendarId), event, count: 1 });
    }
    return { overlaps, complete };
  }

  globalThis.morrowCalendarOverlaps = { inspect };
})();
