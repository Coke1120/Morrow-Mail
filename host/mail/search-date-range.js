"use strict";

function calendarDay(value) {
  if (typeof value !== "string" || !/^[0-9]{4}-[0-9]{2}-[0-9]{2}$/.test(value)) {
    throw new Error("Enter a valid search date.");
  }
  const day = new Date(value + "T00:00:00");
  const [year, month, date] = value.split("-").map(Number);
  if (day.getFullYear() !== year || day.getMonth() + 1 !== month || day.getDate() !== date) {
    throw new Error("Enter a valid search date.");
  }
  return day;
}

function dateBounds({ dateFrom, dateThrough }) {
  const from = dateFrom == null || dateFrom === "" ? null : calendarDay(dateFrom);
  const through = dateThrough == null || dateThrough === "" ? null : calendarDay(dateThrough);
  if (from && through && from > through) throw new Error("Start date must be on or before end date.");
  let before;
  if (through) {
    // Advance the calendar date independently of the local clock. A midnight
    // DST jump can shift the selected day's start to 01:00.
    const nextDay = new Date(dateThrough + "T00:00:00Z");
    nextDay.setUTCDate(nextDay.getUTCDate() + 1);
    before = new Date(nextDay.toISOString().slice(0, -1)).toISOString();
  }
  return { from: from?.toISOString(), before };
}

function dateConditions(bounds, date, source) {
  const clauses = [], params = [];
  if (!bounds.from && !bounds.before) return { clauses, params };
  clauses.push(`${source} IS NOT 'unknown'`);
  if (bounds.from) {
    clauses.push(`julianday(${date}) >= julianday(?)`);
    params.push(bounds.from);
  }
  if (bounds.before) {
    clauses.push(`julianday(${date}) < julianday(?)`);
    params.push(bounds.before);
  }
  return { clauses, params };
}

module.exports = { dateBounds, dateConditions };
