use crate::{
    manifest::{stable_parts, RELEASE_ROOT},
    Error, Result,
};
use url::Url;

pub const REQUEST_HEADERS: [(&str, &str); 2] = [
    ("User-Agent", "Morrow-Mail-signed-updater"),
    ("Accept-Encoding", "identity"),
];

const INVALID_URL: Error = Error::coded("Invalid URL", "ERR_INVALID_URL");

pub fn allowed_url(input: &str, redirect: bool) -> Result<Url> {
    let url = Url::parse(input).map_err(|_| INVALID_URL)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some_and(|p| !p.is_empty())
        || url.port().is_some()
        || url.fragment().is_some_and(|f| !f.is_empty())
    {
        return Err(Error::new("Unsafe update download URL."));
    }
    if redirect
        && url.host_str() == Some("release-assets.githubusercontent.com")
        && url.path().starts_with("/github-production-release-asset/")
    {
        return Ok(url);
    }
    if !input.strip_prefix(RELEASE_ROOT).is_some_and(release_path) {
        return Err(Error::new("Update download origin or path rejected."));
    }
    Ok(url)
}

/// Follow Node's redirect policy given the current URL and redirects already followed.
pub fn redirect_url(current: &Url, location: Option<&str>, followed: u8) -> Result<Url> {
    if let Some(location) = location.filter(|value| !value.is_empty() && followed < 4) {
        let next = current.join(location).map_err(|_| INVALID_URL)?;
        return allowed_url(next.as_str(), true);
    }
    Err(Error::new("Too many update redirects."))
}

fn release_path(path: &str) -> bool {
    let Some((directory, name)) = path.rsplit_once('/') else {
        return false;
    };
    (directory == "latest/download"
        || directory
            .strip_prefix("download/v")
            .and_then(stable_parts)
            .is_some())
        && matches!(
            name,
            "update-manifest-macos-arm64.json"
                | "update-manifest-macos-arm64.json.sig"
                | "update-manifest-macos-x64.json"
                | "update-manifest-macos-x64.json.sig"
                | "update-manifest-windows-x64.json"
                | "update-manifest-windows-x64.json.sig"
                | "Morrow-Mail-arm64-mac.zip"
                | "Morrow-Mail-x64-mac.zip"
                | "latest.yml"
                | "Morrow-Mail-Setup.exe"
        )
}
