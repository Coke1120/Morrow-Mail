(function () {
  "use strict";

  const localZone = () => Intl.DateTimeFormat().resolvedOptions().timeZone;
  const controls = () => ({
    row: document.getElementById("schedule-zone-row"),
    zone: document.getElementById("schedule-zone"),
    offsets: document.getElementById("schedule-offset"),
    offsetRow: document.getElementById("schedule-offset-row"),
  });
  const hour = 3_600_000;
  let initialized = false;
  let lastWall = "";

  function formatter(timeZone) {
    return new Intl.DateTimeFormat("en-GB", {
      timeZone, calendar: "iso8601", numberingSystem: "latn", hourCycle: "h23", era: "short",
      year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit",
    });
  }

  function wallTime(format, instant) {
    if (!Number.isFinite(instant) || Math.abs(instant) > 8_640_000_000_000_000) return NaN;
    const fields = Object.fromEntries(format.formatToParts(instant).map(({ type, value }) => [type, value]));
    if (fields.era === "BC" || fields.era === "BCE") return NaN;
    const year = Number(fields.year);
    if (!Number.isInteger(year) || year < 1 || year > 9999) return NaN;
    return Date.parse(String(year).padStart(4, "0") + "-" + fields.month + "-" + fields.day + "T" + fields.hour + ":" + fields.minute + ":" + fields.second + "Z");
  }

  function resolve(value, zone) {
    if (!/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(value)) return [];
    const wall = Date.parse(value + ":00Z");
    if (!Number.isFinite(wall) || new Date(wall).toISOString().slice(0, 16) !== value) return [];
    const format = formatter(zone);
    const offsets = new Set();
    // Sample both sides of an offset change, then round-trip each possible instant.
    for (let hours = -36; hours <= 36; hours += 6) {
      const sample = wall + hours * hour;
      const wallSample = wallTime(format, sample);
      if (Number.isFinite(wallSample)) offsets.add(wallSample - sample);
    }
    return [...offsets]
      .filter(Number.isFinite)
      .map(offset => wall - offset)
      .filter(instant => Number.isFinite(instant) && wallTime(format, instant) === wall)
      .sort((a, b) => a - b);
  }

  function describe(when, zone) {
    const clock = new Intl.DateTimeFormat(undefined, {
      timeZone: zone, dateStyle: "medium", timeStyle: "short",
    }).format(when);
    const offset = new Intl.DateTimeFormat("en", { timeZone: zone, timeZoneName: "longOffset" })
      .formatToParts(when).find(part => part.type === "timeZoneName")?.value;
    return clock + " (" + zone + ", " + offset + ")";
  }

  function sync(custom, value, now) {
    const { row, zone, offsets, offsetRow } = controls();
    if (!row) return null;
    row.hidden = !custom;
    if (!custom) { offsetRow.hidden = true; return null; }
    if (!initialized) {
      const suggestions = document.getElementById("schedule-zone-options");
      for (const name of Intl.supportedValuesOf("timeZone")) suggestions.append(new Option(name, name));
      initialized = true;
    }
    const chosen = zone.value.trim() || localZone();
    let selectedZone;
    try {
      if (!/^[a-z][a-z0-9_+\/-]*$/i.test(chosen)) throw new RangeError();
      selectedZone = formatter(chosen).resolvedOptions().timeZone;
    } catch {
      offsetRow.hidden = true;
      return { error: "Choose a valid named time zone, such as Europe/London.", focus: zone };
    }
    const dates = resolve(value, selectedZone);
    const wall = selectedZone + "\0" + value;
    const previous = wall === lastWall ? offsets.value : "";
    lastWall = wall;
    offsets.replaceChildren(new Option("Choose an offset", ""), ...dates.map(instant =>
      new Option(describe(new Date(instant), selectedZone), String(instant))));
    offsets.value = previous;
    offsetRow.hidden = dates.length < 2;
    if (!dates.length) return {
      error: value ? "This clock time does not exist in the chosen time zone. Choose another time." : "Choose a future date and time.",
      focus: document.getElementById("schedule-at"),
    };
    const instant = dates.length === 1 ? dates[0] : Number(offsets.value);
    if (dates.length > 1 && !offsets.value) return { error: "This clock time occurs twice. Choose an offset.", focus: offsets };
    if (instant <= now.getTime() + 1000) return { error: "Pick a time in the future.", focus: document.getElementById("schedule-at") };
    const when = new Date(instant);
    return { when, description: "Chosen time: " + describe(when, selectedZone) + ". Computer time: " + describe(when, localZone()) + "." };
  }

  function reset() {
    const { zone, offsets } = controls();
    if (!zone) return;
    lastWall = "";
    zone.value = "";
    offsets.replaceChildren();
  }

  window.morrowComposeScheduleZone = { sync, reset };
})();
