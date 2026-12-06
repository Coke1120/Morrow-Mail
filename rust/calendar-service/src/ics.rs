use crate::{Error, Provider, Rsvp};
use serde::{Deserialize, Serialize};

const MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Property {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<(String, String)>,
    pub value: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Event {
    pub properties: Vec<Property>,
}

impl Event {
    pub fn property(&self, name: &str) -> Option<&Property> {
        self.properties
            .iter()
            .find(|property| property.name.eq_ignore_ascii_case(name))
    }

    pub fn cancelled(&self) -> bool {
        self.property("STATUS")
            .is_some_and(|property| property.value.eq_ignore_ascii_case("CANCELLED"))
    }
}

impl Property {
    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim_matches('"'))
    }

    pub fn all_day(&self) -> bool {
        self.parameter("VALUE")
            .is_some_and(|value| value.eq_ignore_ascii_case("DATE"))
    }

    pub fn rsvp(&self) -> Option<Rsvp> {
        Rsvp::parse(Provider::CalDav, self.parameter("PARTSTAT")?)
    }
}

fn malformed() -> Error {
    Error::invalid("Invalid iCalendar data.")
}

fn name_valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn text_property(name: &str) -> bool {
    [
        "UID",
        "SUMMARY",
        "DESCRIPTION",
        "LOCATION",
        "COMMENT",
        "CONTACT",
    ]
    .iter()
    .any(|text| name.eq_ignore_ascii_case(text))
}

fn unescape(value: &str) -> String {
    let mut chars = value.chars();
    let mut text = String::new();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            text.push(ch);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => text.push('\n'),
            Some(ch @ ('\\' | ';' | ',')) => text.push(ch),
            Some(ch) => {
                text.push('\\');
                text.push(ch);
            }
            None => text.push('\\'),
        }
    }
    text
}

fn sections(line: &str) -> Option<(Vec<&str>, &str)> {
    let mut quoted = false;
    let mut params = Vec::new();
    let mut start = 0;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            ';' if !quoted => {
                params.push(&line[start..index]);
                start = index + 1;
            }
            ':' if !quoted => {
                params.push(&line[start..index]);
                return Some((params, &line[index + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn parameter_valid(value: &str) -> bool {
    // Use the same content-line lexer so quoted delimiters round-trip.
    let probe = format!("X;P={value}:end");
    sections(&probe).is_some_and(|(fields, tail)| fields.len() == 2 && tail == "end")
        && !value.chars().any(forbidden_control)
}

fn forbidden_control(ch: char) -> bool {
    ch.is_ascii_control() && ch != '\t'
}

fn property(line: &str) -> Option<Property> {
    if line.chars().any(forbidden_control) {
        return None;
    }
    let (fields, value) = sections(line)?;
    let (name, assignments) = fields.split_first()?;
    if !name_valid(name) {
        return None;
    }
    let name = name.to_ascii_uppercase();
    let parameters = assignments
        .iter()
        .map(|assignment| {
            let (key, value) = assignment.split_once('=')?;
            (name_valid(key) && parameter_valid(value))
                .then(|| (key.to_ascii_uppercase(), value.to_owned()))
        })
        .collect::<Option<Vec<_>>>()?;
    let value = if text_property(&name) {
        unescape(value)
    } else {
        value.to_owned()
    };
    Some(Property {
        name,
        parameters,
        value,
    })
}

/// Read VEVENTs from a bounded VCALENDAR. Retain recurrence properties and TZID
/// values verbatim so the caller can distinguish local, UTC and all-day data.
pub fn parse_ics(input: &str) -> Result<Vec<Event>, Error> {
    if input.len() > MAX_BYTES {
        return Err(malformed());
    }
    let mut unfolded: Vec<String> = Vec::new();
    for line in input.strip_prefix('\u{feff}').unwrap_or(input).lines() {
        if let Some(continued) = line.strip_prefix([' ', '\t']) {
            unfolded
                .last_mut()
                .ok_or_else(malformed)?
                .push_str(continued);
        } else {
            unfolded.push(line.to_owned());
        }
    }
    let mut events = Vec::new();
    let mut parents = Vec::new();
    let mut current = None;
    let mut finished = false;
    for line in unfolded.iter().filter(|line| !line.is_empty()) {
        let field = property(line).ok_or_else(malformed)?;
        let component = field.value.to_ascii_uppercase();
        match field.name.as_str() {
            "BEGIN" => {
                if !field.parameters.is_empty()
                    || !name_valid(&component)
                    || (parents.is_empty() && (finished || component != "VCALENDAR"))
                    || (!parents.is_empty() && component == "VCALENDAR")
                    || (component == "VEVENT" && parents.as_slice() != ["VCALENDAR"])
                {
                    return Err(malformed());
                }
                if component == "VEVENT" {
                    current = Some(Event {
                        properties: Vec::new(),
                    });
                }
                parents.push(component);
            }
            "END" => {
                if !field.parameters.is_empty() || parents.pop().as_ref() != Some(&component) {
                    return Err(malformed());
                }
                if component == "VEVENT" {
                    events.push(current.take().ok_or_else(malformed)?);
                }
                finished = parents.is_empty();
            }
            _ if parents.is_empty() => return Err(malformed()),
            _ => {
                if parents.last().is_some_and(|parent| parent == "VEVENT") {
                    current
                        .as_mut()
                        .ok_or_else(malformed)?
                        .properties
                        .push(field);
                }
            }
        }
    }
    if !finished {
        return Err(malformed());
    }
    Ok(events)
}

fn fold(out: &mut String, line: &str) {
    let mut bytes = 0;
    for ch in line.chars() {
        if bytes + ch.len_utf8() > 75 {
            out.push_str("\r\n ");
            bytes = 1;
        }
        out.push(ch);
        bytes += ch.len_utf8();
    }
    out.push_str("\r\n");
}

/// Render synthetic or caller-supplied VEVENTs into VCALENDAR with CRLF and
/// UTF-8-safe 75-octet folds. The caller supplies UID, DTSTAMP and DTSTART.
pub fn build_ics(events: &[Event]) -> Result<String, Error> {
    let mut out =
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Morrow Mail//Calendar//EN\r\n".to_owned();
    for event in events {
        for required in ["UID", "DTSTAMP", "DTSTART"] {
            let mut fields = event
                .properties
                .iter()
                .filter(|prop| prop.name.eq_ignore_ascii_case(required));
            if fields.next().is_none_or(|prop| prop.value.is_empty()) || fields.next().is_some() {
                return Err(malformed());
            }
        }
        out.push_str("BEGIN:VEVENT\r\n");
        for prop in &event.properties {
            let name = prop.name.to_ascii_uppercase();
            let text = text_property(&name);
            if !name_valid(&name)
                || matches!(name.as_str(), "BEGIN" | "END")
                || prop.value.len() > MAX_BYTES
                || prop
                    .value
                    .chars()
                    .any(|ch| forbidden_control(ch) && !(text && matches!(ch, '\r' | '\n')))
            {
                return Err(malformed());
            }
            let mut line = name;
            for (key, value) in &prop.parameters {
                if !name_valid(key) || value.len() > MAX_BYTES || !parameter_valid(value) {
                    return Err(malformed());
                }
                line.push(';');
                line.push_str(&key.to_ascii_uppercase());
                line.push('=');
                line.push_str(value);
                if line.len() > MAX_BYTES {
                    return Err(malformed());
                }
            }
            line.push(':');
            let value = if text {
                prop.value
                    .replace('\\', "\\\\")
                    .replace("\r\n", "\n")
                    .replace(['\r', '\n'], "\\n")
                    .replace(',', "\\,")
                    .replace(';', "\\;")
            } else {
                prop.value.clone()
            };
            line.push_str(&value);
            fold(&mut out, &line);
            if out.len() > MAX_BYTES {
                return Err(malformed());
            }
        }
        out.push_str("END:VEVENT\r\n");
        if out.len() > MAX_BYTES {
            return Err(malformed());
        }
    }
    out.push_str("END:VCALENDAR\r\n");
    if out.len() > MAX_BYTES {
        return Err(malformed());
    }
    Ok(out)
}

/// Fields from one decoded CalDAV multistatus response. href and etag remain
/// opaque provider identifiers. The transport owns URL resolution.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalDavResource<'a> {
    pub href: &'a str,
    pub etag: Option<&'a str>,
    pub status: u16,
    #[serde(borrow)]
    pub calendar_data: Option<std::borrow::Cow<'a, str>>,
}

#[derive(Debug, Serialize)]
pub struct CalDavEvent<'a> {
    pub href: &'a str,
    pub etag: Option<&'a str>,
    pub deleted: bool,
    pub events: Vec<Event>,
}

/// Map one decoded resource, preserving deletion markers for incremental sync.
pub fn caldav_event<'a>(
    resource: &'a CalDavResource<'a>,
) -> Result<Option<CalDavEvent<'a>>, Error> {
    if resource.href.is_empty()
        || resource.href.chars().any(char::is_control)
        || resource
            .etag
            .is_some_and(|etag| etag.chars().any(char::is_control))
    {
        return Err(malformed());
    }
    let deleted = matches!(resource.status, 404 | 410);
    let events = if deleted {
        Vec::new()
    } else if matches!(resource.status, 200..=299) {
        let Some(data) = resource.calendar_data.as_deref() else {
            return Ok(None);
        };
        parse_ics(data)?
    } else {
        return Err(crate::provider_error(
            Provider::CalDav,
            resource.status,
            "GET",
            &serde_json::Value::Null,
            "",
            0,
        ));
    };
    Ok(Some(CalDavEvent {
        href: resource.href,
        etag: resource.etag,
        deleted,
        events,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_event_dates_and_ignores_alarm_properties() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:fixture@example.invalid\r\nDTSTAMP:20261201T010203Z\r\nDTSTART;VALUE=DATE:20261205\r\nDTEND;VALUE=DATE:20261206\r\nRECURRENCE-ID;TZID=Asia/Hong_Kong:20261205T090000\r\nATTENDEE;CN=\"Lee: Chan\";PARTSTAT=TENTATIVE:mailto:fixture@example.invalid\r\nSTATUS:CANCELLED\r\nBEGIN:VALARM\r\nDESCRIPTION:alarm\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = parse_ics(ics).unwrap();
        let event = &events[0];
        assert!(event.property("DTSTART").unwrap().all_day());
        assert_eq!(
            event.property("RECURRENCE-ID").unwrap().parameter("TZID"),
            Some("Asia/Hong_Kong")
        );
        assert_eq!(
            event.property("ATTENDEE").unwrap().rsvp(),
            Some(Rsvp::Tentative)
        );
        assert!(event.cancelled());
        assert!(event.property("DESCRIPTION").is_none());
        assert_eq!(parse_ics(&build_ics(&events).unwrap()).unwrap(), events);
    }

    #[test]
    fn rejects_unbalanced_components_and_unescaped_line_injection() {
        assert!(parse_ics("BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VCALENDAR").is_err());
        let mut events = parse_ics("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:fixture\nDTSTAMP:20261201T010203Z\nDTSTART:20261202T010203Z\nEND:VEVENT\nEND:VCALENDAR").unwrap();
        events[0].properties.push(Property {
            name: "ATTENDEE".into(),
            parameters: vec![("PARTSTAT".into(), "ACCEPTED\r\nBEGIN:VEVENT".into())],
            value: "mailto:fixture@example.invalid".into(),
        });
        assert!(build_ics(&events).is_err());
    }
}
