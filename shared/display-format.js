// Display-only date and time formats. Stored timestamps stay ISO.
(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowDisplayFormat = api;
})(typeof window === "object" ? window : globalThis, function () {
  const TIME_FORMATS = ["system", "12h", "24h"];
  const DATE_FORMATS = ["system", "dd/mm/yyyy", "dd/mmmm/yyyy", "mm/dd/yyyy", "yyyy-mm-dd", "d mmm yyyy"];
  const DEFAULT_DATETIME_OPTIONS = {
    year: "numeric",
    month: "numeric",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
    second: "2-digit",
  };
  const FORMATTER_CACHE_LIMIT = 64;
  let cachedDtfCtor = null;
  const formatterCache = new Map();
  const validZoneCache = new Map();
  let cachedZoneKey = "";
  let cachedZoneValue = "";
  let cachedZoneAt = 0;

  function ambientZoneKey() {
    const envTz = typeof process === "object" && process && process.env && typeof process.env.TZ === "string"
      ? process.env.TZ
      : "";
    const jan = new Date(2026, 0, 1).getTimezoneOffset();
    const jul = new Date(2026, 6, 1).getTimezoneOffset();
    return envTz + "|" + jan + "|" + jul;
  }

  function ensureFormatterCache() {
    if (cachedDtfCtor !== Intl.DateTimeFormat) {
      cachedDtfCtor = Intl.DateTimeFormat;
      formatterCache.clear();
      validZoneCache.clear();
      cachedZoneKey = "";
      cachedZoneValue = "";
      cachedZoneAt = 0;
    }
  }

  function explicitTimeZone(options) {
    return options && typeof options.timeZone === "string" ? options.timeZone.trim() : "";
  }

  function resolveTimeZone(options) {
    const tz = explicitTimeZone(options);
    if (!tz) return "";
    ensureFormatterCache();
    if (validZoneCache.has(tz)) return validZoneCache.get(tz);
    let valid = "";
    try {
      new Intl.DateTimeFormat("en-US", { timeZone: tz });
      valid = tz;
    } catch {
      valid = "";
    }
    if (validZoneCache.size >= FORMATTER_CACHE_LIMIT) validZoneCache.clear();
    validZoneCache.set(tz, valid);
    return valid;
  }

  function getFormatter(locales, dtfOptions, options) {
    ensureFormatterCache();
    const tz = resolveTimeZone(options);
    const opts = tz ? Object.assign({}, dtfOptions || {}, { timeZone: tz }) : dtfOptions;
    const localeKey = Array.isArray(locales) ? locales.join(",") : String(locales || "");
    const zoneKey = tz ? "tz:" + tz : ambientZoneKey();
    const optKey = opts ? JSON.stringify(opts) : "";
    const key = localeKey + "\0" + zoneKey + "\0" + optKey;
    let fmt = formatterCache.get(key);
    if (!fmt) {
      fmt = opts ? new Intl.DateTimeFormat(locales, opts) : new Intl.DateTimeFormat(locales);
      if (formatterCache.size >= FORMATTER_CACHE_LIMIT) formatterCache.clear();
      formatterCache.set(key, fmt);
    }
    return fmt;
  }

  function localTimeZone() {
    ensureFormatterCache();
    const key = ambientZoneKey();
    const now = Date.now();
    if (key === cachedZoneKey && now - cachedZoneAt < 60000) return cachedZoneValue;
    let zone = "";
    try {
      zone = new Intl.DateTimeFormat().resolvedOptions().timeZone || "";
    } catch {
      zone = "";
    }
    cachedZoneKey = key;
    cachedZoneValue = zone;
    cachedZoneAt = now;
    return zone;
  }

  function token(value) {
    return typeof value === "string" ? value.trim() : "";
  }

  function castTimeFormat(value, loose) {
    const next = token(value);
    if (TIME_FORMATS.indexOf(next) !== -1) return next;
    return loose ? "system" : null;
  }

  function castDateFormat(value, loose) {
    const next = token(value);
    if (DATE_FORMATS.indexOf(next) !== -1) return next;
    return loose ? "system" : null;
  }

  function isDate(value) {
    return value instanceof Date && !Number.isNaN(value.getTime());
  }

  function localeList(options) {
    const locale = options && typeof options.locale === "string" ? options.locale.trim() : "";
    return locale ? [locale] : [];
  }

  function pad2(value) {
    return String(value).padStart(2, "0");
  }

  function monthName(date, style, options) {
    return getFormatter(localeList(options), { month: style }, options).format(date);
  }

  function civilDateParts(date, options) {
    const tz = resolveTimeZone(options);
    if (!tz) {
      return {
        year: date.getFullYear(),
        month: date.getMonth() + 1,
        day: date.getDate(),
      };
    }
    const fmt = getFormatter(
      "en-US",
      { calendar: "gregory", numberingSystem: "latn", year: "numeric", month: "2-digit", day: "2-digit" },
      { timeZone: tz },
    );
    const parts = fmt.formatToParts(date);
    let year = 0;
    let month = 0;
    let day = 0;
    for (let i = 0; i < parts.length; i += 1) {
      const part = parts[i];
      if (part.type === "year") year = Number(part.value);
      else if (part.type === "month") month = Number(part.value);
      else if (part.type === "day") day = Number(part.value);
    }
    return { year, month, day };
  }

  function presetDate(date, format, options) {
    const parts = civilDateParts(date, options);
    const day = parts.day;
    const month = parts.month;
    const year = parts.year;
    if (format === "dd/mm/yyyy") return pad2(day) + "/" + pad2(month) + "/" + year;
    if (format === "mm/dd/yyyy") return pad2(month) + "/" + pad2(day) + "/" + year;
    if (format === "yyyy-mm-dd") return year + "-" + pad2(month) + "-" + pad2(day);
    if (format === "dd/mmmm/yyyy") return pad2(day) + " " + monthName(date, "long", options) + " " + year;
    if (format === "d mmm yyyy") return String(day) + " " + monthName(date, "short", options) + " " + year;
    return "";
  }

  function formatTime(date, prefs, options) {
    if (!isDate(date)) return "";
    const timeFormat = castTimeFormat(prefs && prefs.timeFormat, true);
    const opts = { hour: "numeric", minute: "2-digit" };
    if (timeFormat === "12h") opts.hour12 = true;
    else if (timeFormat === "24h") opts.hour12 = false;
    return getFormatter(localeList(options), opts, options).format(date);
  }

  function formatDate(date, prefs, options) {
    if (!isDate(date)) return "";
    const dateFormat = castDateFormat(prefs && prefs.dateFormat, true);
    if (dateFormat !== "system") return presetDate(date, dateFormat, options);
    const locales = localeList(options);
    if (options && options.omitYear) {
      return getFormatter(locales, { month: "short", day: "numeric" }, options).format(date);
    }
    if (options && options.weekday) {
      return getFormatter(locales, {
        weekday: "short",
        month: "short",
        day: "numeric",
        year: "numeric",
      }, options).format(date);
    }
    return getFormatter(locales, undefined, options).format(date);
  }

  function formatDateTime(date, prefs, options) {
    if (!isDate(date)) return "";
    const timeFormat = castTimeFormat(prefs && prefs.timeFormat, true);
    const dateFormat = castDateFormat(prefs && prefs.dateFormat, true);
    const locales = localeList(options);
    if (dateFormat === "system" && timeFormat === "system") {
      if (options && options.compact) {
        return getFormatter(locales, {
          month: "short",
          day: "numeric",
          hour: "numeric",
          minute: "2-digit",
        }, options).format(date);
      }
      if (options && options.medium) {
        try {
          return getFormatter(locales, { dateStyle: "medium", timeStyle: "short" }, options).format(date);
        } catch {
          return getFormatter(locales, DEFAULT_DATETIME_OPTIONS, options).format(date);
        }
      }
      return getFormatter(locales, DEFAULT_DATETIME_OPTIONS, options).format(date);
    }
    const dateText = formatDate(date, prefs, options);
    const timeText = formatTime(date, prefs, options);
    if (dateText && timeText) return dateText + ", " + timeText;
    return dateText || timeText;
  }

  function formatListWhen(date, now, prefs, options) {
    if (!isDate(date)) return "";
    const clock = isDate(now) ? now : new Date();
    const dateParts = civilDateParts(date, options);
    const clockParts = civilDateParts(clock, options);
    if (dateParts.year === clockParts.year && dateParts.month === clockParts.month && dateParts.day === clockParts.day) {
      return formatTime(date, prefs, options);
    }
    const dateFormat = castDateFormat(prefs && prefs.dateFormat, true);
    if (dateFormat === "system") {
      const sameYear = dateParts.year === clockParts.year;
      return formatDate(date, prefs, Object.assign({}, options, { omitYear: sameYear, weekday: false }));
    }
    return formatDate(date, prefs, options);
  }

  function formatMonthLabel(date, prefs, options) {
    if (!isDate(date)) return "";
    const dateFormat = castDateFormat(prefs && prefs.dateFormat, true);
    const locales = localeList(options);
    if (dateFormat === "system" || dateFormat === "dd/mmmm/yyyy") {
      return getFormatter(locales, { month: "long", year: "numeric" }, options).format(date);
    }
    if (dateFormat === "d mmm yyyy") {
      return getFormatter(locales, { month: "short", year: "numeric" }, options).format(date);
    }
    const parts = civilDateParts(date, options);
    const month = pad2(parts.month);
    const year = String(parts.year);
    if (dateFormat === "yyyy-mm-dd") return year + "-" + month;
    return month + "/" + year;
  }

  function weekdayLabels(options) {
    const style = options && options.narrow ? "narrow" : "short";
    const fmt = getFormatter(localeList(options), { weekday: style }, { timeZone: "UTC" });
    const labels = [];
    for (let i = 0; i < 7; i += 1) labels.push(fmt.format(new Date(Date.UTC(2023, 0, 1 + i, 12, 0, 0))));
    return labels;
  }

  return {
    TIME_FORMATS,
    DATE_FORMATS,
    castTimeFormat,
    castDateFormat,
    formatTime,
    formatDate,
    formatDateTime,
    formatListWhen,
    formatMonthLabel,
    weekdayLabels,
    localTimeZone,
  };
});
