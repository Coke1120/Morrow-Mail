use regex::Regex;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::sync::LazyLock;

#[derive(Debug, PartialEq, Serialize)]
pub struct Endpoint {
    pub host: String,
    pub port: f64,
    pub tls: bool,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Found {
    Known(&'static str),
    Mx(&'static str),
    Autoconfig(Servers),
    Srv(Servers),
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Servers {
    pub imap: Option<Endpoint>,
    pub smtp: Option<Endpoint>,
}

/// DNS and HTTP belong to the caller, which must enforce the supplied deadlines.
/// Return the final HTTPS URL with the XML after following redirects.
pub trait Lookup {
    fn mx(&mut self, domain: &str, timeout_ms: u64) -> Vec<Mx>;
    fn xml(&mut self, url: &str, timeout_ms: u64) -> Option<(String, String)>;
    fn srv(&mut self, name: &str, timeout_ms: u64) -> Vec<Srv>;
}

#[derive(Deserialize)]
pub struct Mx {
    pub exchange: String,
    pub priority: u16,
}

#[derive(Deserialize)]
pub struct Srv {
    pub name: String,
    pub port: u16,
    pub priority: u16,
    pub weight: u16,
}

static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?)+$")
        .unwrap()
});
static IPV4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{1,3}(?:\.[0-9]{1,3}){3}$").unwrap());

// ECMAScript WhiteSpace and LineTerminator include BOM but exclude NEL.
fn trim_js(value: &str) -> &str {
    value.trim_matches(|ch| {
        matches!(
            ch,
            '\t'..='\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
                | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
        )
    })
}

fn domain(email: &str) -> Option<String> {
    let (local, domain) = trim_js(email).split_once('@')?;
    let domain = domain.to_ascii_lowercase();
    (!local.is_empty() && DOMAIN.is_match(&domain)).then_some(domain)
}

pub(crate) fn public_host(host: &str) -> Option<String> {
    let host = trim_js(host);
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    (DOMAIN.is_match(&host)
        && !host.ends_with(".localhost")
        && !host.ends_with(".local")
        && !IPV4.is_match(&host))
    .then_some(host)
}

pub fn profile_for_email(email: &str) -> Option<&'static str> {
    known(&domain(email)?)
}

fn known(domain: &str) -> Option<&'static str> {
    Some(match domain {
        "gmail.com" | "googlemail.com" => "gmail",
        "outlook.com" | "hotmail.com" | "live.com" | "msn.com" => "outlook",
        "icloud.com" | "me.com" | "mac.com" => "icloud",
        "yahoo.com" | "ymail.com" | "rocketmail.com" | "myyahoo.com" | "yahoo.ca" | "yahoo.de"
        | "yahoo.it" | "yahoo.fr" | "yahoo.es" | "yahoo.se" | "yahoo.co.in" | "yahoo.co.uk"
        | "yahoo.co.nz" | "yahoo.com.au" | "yahoo.com.ar" | "yahoo.com.br" | "yahoo.com.mx"
        | "yahoo.com.hk" | "cox.net" => "yahoo",
        "yahoo.co.jp" => "yahoo_jp",
        "fastmail.com" | "fastmail.fm" => "fastmail",
        "qq.com" => "qq",
        "naver.com" => "naver",
        "daum.net" => "daum",
        "hanmail.net" => "hanmail",
        "kakao.com" => "kakao",
        "aol.com" | "aim.com" => "aol",
        "zoho.com" | "zohomail.com" => "zoho",
        _ => return None,
    })
}

fn mx_profile(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix('.').unwrap_or(&name);
    [
        ("yahoodns.net", "yahoo"),
        ("messagingengine.com", "fastmail"),
        ("mail.icloud.com", "icloud"),
        ("icloud.com", "icloud"),
        ("zoho.com", "zoho"),
        ("aol.com", "aol"),
    ]
    .into_iter()
    .find_map(|(suffix, profile)| {
        (name == suffix
            || name
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.')))
        .then_some(profile)
    })
}

pub fn discover(email: &str, lookup: &mut impl Lookup) -> Option<Found> {
    let domain = domain(email)?;
    if let Some(profile) = known(&domain) {
        return Some(Found::Known(profile));
    }
    if let Some(profile) = lookup
        .mx(&domain, 2_000)
        .iter()
        .min_by_key(|row| row.priority)
        .and_then(|row| mx_profile(&row.exchange))
    {
        return Some(Found::Mx(profile));
    }

    let mut address = String::new();
    for byte in trim_js(email).bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            address.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(address, "%{byte:02X}").unwrap();
        }
    }
    for url in [
        format!("https://autoconfig.{domain}/mail/config-v1.1.xml?emailaddress={address}"),
        format!(
            "https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml?emailaddress={address}"
        ),
        format!("https://autoconfig.thunderbird.net/v1.1/{domain}"),
    ] {
        if let Some((final_url, xml)) = lookup.xml(&url, 3_000) {
            if final_url.starts_with("https://")
                && xml.encode_utf16().count() <= 80_000
                && xml.contains("<clientConfig")
            {
                if let Some(servers) = from_xml(&xml) {
                    return Some(Found::Autoconfig(servers));
                }
            }
        }
    }

    let mut srv = |service| {
        let rows = lookup.srv(&format!("_{service}._tcp.{domain}"), 2_000);
        let row = rows
            .iter()
            .min_by_key(|row| (row.priority, Reverse(row.weight)))?;
        Some(Endpoint {
            host: public_host(&row.name)?,
            port: f64::from(row.port),
            tls: true,
        })
        .filter(|endpoint| endpoint.port != 0.0)
    };
    let imap = srv("imaps").or_else(|| srv("imap"));
    let smtp = srv("submissions").or_else(|| srv("submission"));
    (imap.is_some() || smtp.is_some()).then_some(Found::Srv(Servers { imap, smtp }))
}

pub fn from_xml(xml: &str) -> Option<Servers> {
    static INCOMING: LazyLock<Regex> = LazyLock::new(|| server_pattern("incomingServer"));
    static OUTGOING: LazyLock<Regex> = LazyLock::new(|| server_pattern("outgoingServer"));
    static TYPE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)type\s*=\s*"([^"]+)""#).unwrap());
    static HOST: LazyLock<Regex> = LazyLock::new(|| tag_pattern("hostname"));
    static PORT: LazyLock<Regex> = LazyLock::new(|| tag_pattern("port"));
    static SOCKET: LazyLock<Regex> = LazyLock::new(|| tag_pattern("socketType"));
    static AUTH: LazyLock<Regex> = LazyLock::new(|| tag_pattern("authentication"));

    let first = |pattern: &Regex, kind: &str| {
        pattern.captures_iter(xml).find_map(|server| {
            let actual = TYPE.captures(&server[1])?;
            if !actual[1].eq_ignore_ascii_case(kind) {
                return None;
            }
            let body = &server[2];
            let mut auth = AUTH.captures_iter(body).peekable();
            if auth.peek().is_some()
                && !auth.any(|item| {
                    matches!(
                        decode(&item[1]).to_ascii_lowercase().as_str(),
                        "password-cleartext" | "password-encrypted" | "plain"
                    )
                })
            {
                return None;
            }
            let tag = |pattern: &Regex| {
                pattern
                    .captures(body)
                    .map(|value| decode(&value[1]))
                    .unwrap_or_default()
            };
            let host = public_host(&tag(&HOST))?;
            let socket = tag(&SOCKET).to_ascii_uppercase();
            let ssl = matches!(socket.as_str(), "SSL" | "SSL/TLS");
            let port = number(&tag(&PORT));
            let port = if port == 0.0 || port.is_nan() {
                match (kind, ssl) {
                    ("smtp", true) => 465.0,
                    ("smtp", false) => 587.0,
                    (_, true) => 993.0,
                    (_, false) => 143.0,
                }
            } else {
                port
            };
            (1.0..=65_535.0).contains(&port).then_some(Endpoint {
                host,
                port,
                tls: ssl || socket == "STARTTLS",
            })
        })
    };
    let imap = first(&INCOMING, "imap");
    let smtp = first(&OUTGOING, "smtp");
    (imap.is_some() || smtp.is_some()).then_some(Servers { imap, smtp })
}

fn server_pattern(name: &str) -> Regex {
    Regex::new(&format!(r"(?is)<{name}\b([^>]*)>(.*?)</{name}>")).unwrap()
}

fn tag_pattern(name: &str) -> Regex {
    Regex::new(&format!(r"(?i)<{name}\b[^>]*>([^<]*)</{name}>")).unwrap()
}

fn decode(text: &str) -> String {
    let decoded = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    trim_js(&decoded).to_owned()
}

fn number(text: &str) -> f64 {
    let unsigned = text.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = unsigned.strip_prefix(prefix) {
            return u64::from_str_radix(digits, radix).map_or(f64::NAN, |value| value as f64);
        }
    }
    if text.to_ascii_lowercase().contains("inf")
        && !matches!(text, "Infinity" | "+Infinity" | "-Infinity")
    {
        return f64::NAN;
    }
    text.parse().unwrap_or(f64::NAN)
}
