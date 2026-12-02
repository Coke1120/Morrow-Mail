(function () {
  "use strict";

  function eventTime(value, allDay) {
    if (typeof value !== "string") return NaN;
    if (allDay) {
      const day = value.slice(0, 10);
      const time = Date.parse(day + "T00:00:00Z");
      if (!Number.isFinite(time) || new Date(time).toISOString().slice(0, 10) !== day) return NaN;
      return Date.parse(day + "T00:00:00");
    }
    if (!/T.*(?:Z|[+-]\d{2}:?\d{2})$/i.test(value)) return NaN;
    return Date.parse(value);
  }

  function inspect(proposed, checkedIds, payload, editingKey, eventKey) {
    const start = eventTime(proposed.start, proposed.allDay);
    const end = eventTime(proposed.end, proposed.allDay);
    if (!(start < end)) return null;

    const from = Date.parse(payload?.timeMin);
    const until = Date.parse(payload?.timeMax);
    const overlaps = new Map();
    if (!(from < until) || start >= until || end <= from || !checkedIds.length) {
      return { overlaps, complete: false };
    }

    const returned = new Set(payload.calendarIds);
    const names = new Map((payload.calendars || []).map(row => [row.id, row.name || row.id]));
    const checked = new Set(checkedIds.filter(id => returned.has(id) && names.has(id)));
    let complete = from <= start && end <= until && checked.size === checkedIds.length &&
      payload.truncated === false && !payload.incompleteCalendarIds?.length && Array.isArray(payload.events);
    const coveredStart = Math.max(start, from);
    const coveredEnd = Math.min(end, until);
    for (const event of payload.events || []) {
      if (!event?.calendarId) complete = false;
      if (!checked.has(event?.calendarId) || event.blocksAvailability === false || (editingKey && eventKey(event) === editingKey)) continue;
      const eventStart = eventTime(event.start, event.allDay);
      const eventEnd = eventTime(event.end, event.allDay);
      if (!(eventStart < eventEnd)) {
        complete = false;
        continue;
      }
      if (eventStart >= coveredEnd || eventEnd <= coveredStart) continue;
      const item = overlaps.get(event.calendarId);
      if (item) item.count += 1;
      else overlaps.set(event.calendarId, { name: names.get(event.calendarId), event, count: 1 });
    }
    return { overlaps, complete };
  }

  globalThis.morrowCalendarOverlaps = { inspect };
})();
