//! Nightly (docs/release-flow.md "Nightly channel"): an opt-in build of main plus pull requests
//! picked by trusted reviewers, some not reviewed yet, published as the `nightly` pre-release each
//! night and when a reviewer asks. Off by default (`Settings::nightly`).
//!
//! It never touches the release: it installs as its own version, `nightly-<date>-<commit>`, and plays
//! in its own instance, "Nightly" (`instances/nightly/` in the game's home), so the player's worlds
//! stay where they are and choosing the Horizon instance plays the release again. Its checksums
//! must be signed for the nightly channel (`signed::nightly_digest`); the release channel refuses
//! them.
use crate::backend::{self, Release, ASSET};
use crate::instances::{self, Instance};
use horizon_release_sign::NIGHTLY;

/// The Nightly instance's id (its folder in `instances/`) and name.
pub const INSTANCE: &str = "nightly";
const NAME: &str = "Nightly";

/// The version a nightly installs as: `nightly-2026-10-28-0c02067`, from its title
/// ("Nightly 2026-10-28 · 0c02067"), else its publication date.
pub fn version_of(release: &Release) -> String {
    let mut words = release
        .name
        .strip_prefix("Nightly ")
        .unwrap_or_default()
        .split(" · ");
    let date = words.next().filter(|d| is_date(d)).unwrap_or(&release.date);
    let commit = words
        .next()
        .filter(|c| !c.is_empty() && c.chars().all(|c| c.is_ascii_hexdigit()));
    match commit {
        Some(commit) => format!("{NIGHTLY}-{date}-{commit}"),
        None => format!("{NIGHTLY}-{date}"),
    }
}

fn is_date(text: &str) -> bool {
    text.len() == 10
        && text.chars().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                c == '-'
            } else {
                c.is_ascii_digit()
            }
        })
}

/// The current nightly build, or None while there is none. The API's tag endpoint first; when it
/// refuses (its anonymous limit is 60 requests an hour), the releases Atom feed lists the same
/// ten newest releases without it.
pub fn latest() -> Result<Option<Release>, String> {
    let url = format!(
        "https://api.github.com/repos/{}/releases/tags/{NIGHTLY}",
        backend::REPO
    );
    let release: serde_json::Value = match backend::get(&url) {
        Ok(response) => response.into_json().map_err(|e| e.to_string())?,
        Err(e) if e.ends_with("answered 404") => return Ok(None),
        Err(e) => {
            return match atom_release() {
                Ok(found) => Ok(found),
                Err(_) => Err(e),
            }
        }
    };
    Ok(parse(&release))
}

const ATOM: &str = "https://github.com/horizon-rust/horizon/releases.atom";

fn atom_release() -> Result<Option<Release>, String> {
    let feed = backend::get(ATOM)?
        .into_string()
        .map_err(|e| e.to_string())?;
    Ok(parse_atom(&feed))
}

/// The nightly in the releases Atom feed (the newest ten releases; each entry has a link to its
/// release page, a title and an updated time). None when the feed has no nightly entry.
pub(crate) fn parse_atom(feed: &str) -> Option<Release> {
    let link = format!("/releases/tag/{NIGHTLY}\"");
    let at = feed.find(&link)?;
    let start = feed[..at].rfind("<entry>")?;
    let end = at + feed[at..].find("</entry>")?;
    let entry = &feed[start..end];
    let name = xml_unescape(&element(entry, "title")?);
    let date: String = element(entry, "updated")?.chars().take(10).collect();
    Some(Release {
        tag: NIGHTLY.into(),
        name,
        body: String::new(),
        date,
        asset: ASSET.map(|a| {
            (
                format!(
                    "https://github.com/{}/releases/download/{NIGHTLY}/{a}",
                    backend::REPO
                ),
                0,
            )
        }),
        prerelease: true,
    })
}

/// The trimmed text of the first element called name in xml (&lt;name&gt;...&lt;/name&gt;).
fn element(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let start = xml.find(&open)?;
    let text = &xml[start + open.len()..];
    let text = &text[text.find('>')? + 1..];
    let end = text.find(&close)?;
    Some(text[..end].trim().to_string())
}

/// The named or numbered XML entities an Atom title or text may hold.
fn xml_unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let entity = rest
            .find(';')
            .filter(|&end| end <= 12)
            .map(|end| &rest[1..end]);
        let decoded = entity.and_then(|e| match e {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            numbered if numbered.starts_with('#') => {
                let code = match numbered.strip_prefix("#x").or_else(|| numbered.strip_prefix("#X")) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => numbered[1..].parse().ok(),
                };
                code.and_then(char::from_u32)
            }
            _ => None,
        });
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[entity.map_or(0, |e| e.len() + 2)..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn parse(release: &serde_json::Value) -> Option<Release> {
    let list = serde_json::Value::Array(vec![release.clone()]);
    backend::parse_releases(&list, ASSET, |tag| tag == NIGHTLY)
        .into_iter()
        .next()
        .filter(|r| r.prerelease)
}

/// The nightly to install: `latest` when it isn't installed yet.
pub fn update(latest: Option<Release>, installed: &[String]) -> Option<Release> {
    latest.filter(|r| r.asset.is_some() && !installed.contains(&version_of(r)))
}

/// Installs `release` (the current nightly) as its own version, points the Nightly instance at
/// it (making the instance the first time) and removes older nightly versions. Returns the
/// instance.
pub fn install(release: &Release, progress: impl Fn(f32)) -> Result<Instance, String> {
    let sha256 = crate::signed::nightly_digest(
        ASSET.unwrap_or_default(),
        &horizon_release_sign::trusted_keys(),
        backend::fetch_small,
    )?;
    let version = version_of(release);
    backend::install_as(release, &version, &sha256, progress)?;
    let instance = instance_on(&version)?;
    for old in backend::installed() {
        if horizon_release_sign::is_nightly(&old) && old != version {
            let _ = backend::remove(&old);
        }
    }
    Ok(instance)
}

/// The Nightly instance, made empty the first time (with the player's options and offline name),
/// and pointed at `version`. Versions' Use calls it for a nightly that is already installed.
pub fn instance_on(version: &str) -> Result<Instance, String> {
    if instances::find(INSTANCE).is_err() {
        instances::create(NAME, None)?;
    }
    instances::edit(INSTANCE, |meta| meta.version = Some(version.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(name: &str, date: &str, asset: bool) -> Release {
        Release {
            tag: NIGHTLY.into(),
            name: name.into(),
            body: String::new(),
            date: date.into(),
            asset: asset.then(|| ("https://example/horizon.zip".into(), 1)),
            prerelease: true,
        }
    }

    #[test]
    fn a_nightly_installs_under_its_date_and_commit() {
        let r = release("Nightly 2026-10-28 · 0c02067", "2026-10-28", true);
        assert_eq!(version_of(&r), "nightly-2026-10-28-0c02067");
        let untitled = release("Something else", "2026-10-29", true);
        assert_eq!(version_of(&untitled), "nightly-2026-10-29");
        // Never a release version: the release channel's checks and lists leave it out.
        assert!(!backend::is_game_tag(&version_of(&r)));
        assert!(horizon_release_sign::is_nightly(&version_of(&r)));
    }

    #[test]
    fn only_a_new_nightly_with_a_build_here_is_an_update() {
        let r = release("Nightly 2026-10-28 · 0c02067", "2026-10-28", true);
        let name = |r: Option<Release>| r.map(|r| r.name);
        assert_eq!(
            name(update(Some(r.clone()), &["v0.2.80".into()])),
            Some(r.name.clone())
        );
        let installed = ["nightly-2026-10-28-0c02067".to_string(), "v0.2.80".into()];
        assert!(update(Some(r), &installed).is_none());
        let no_build = release("Nightly 2026-10-29 · 1a2b3c4", "2026-10-29", false);
        assert!(update(Some(no_build), &installed).is_none());
        assert!(update(None, &installed).is_none());
    }

    #[test]
    fn only_the_nightly_pre_release_is_read() {
        let json = |tag: &str, pre: bool| {
            serde_json::json!({"tag_name": tag, "name": "Nightly 2026-10-28 · 0c02067",
                "prerelease": pre, "published_at": "2026-10-28T20:40:00Z",
                "assets": [{"name": ASSET.unwrap_or("none"), "browser_download_url": "u", "size": 1}]})
        };
        assert!(parse(&json("nightly", true)).is_some());
        assert!(parse(&json("nightly", false)).is_none());
        assert!(parse(&json("v0.2.81", true)).is_none());
    }

    #[test]
    fn the_atom_feed_gives_the_nightly_when_the_api_refuses() {
        let feed = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>tag:github.com,2008:Repository/1403446451/launcher@0.2.164</id>
    <updated>2026-12-30T09:00:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/horizon-rust/horizon/releases/tag/launcher%400.2.164"/>
    <title>Horizon launcher 0.2.164</title>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1403446451/nightly</id>
    <updated>2026-12-29T13:30:12Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/horizon-rust/horizon/releases/tag/nightly"/>
    <title>Nightly 2026-12-29 · fbf1ec3</title>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1403446451/nightly-source</id>
    <updated>2026-12-29T13:00:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/horizon-rust/horizon/releases/tag/nightly-source%2F2026-12-29-fbf1ec3"/>
    <title>Nightly source 2026-12-29</title>
  </entry>
</feed>"#;
        let r = parse_atom(feed).expect("nightly entry");
        assert_eq!(version_of(&r), "nightly-2026-12-29-fbf1ec3");
        assert_eq!(r.tag, "nightly");
        assert_eq!(r.name, "Nightly 2026-12-29 · fbf1ec3");
        assert_eq!(r.date, "2026-12-29");
        assert!(r.prerelease);
        assert!(r.body.is_empty());
        match ASSET {
            Some(asset) => assert_eq!(
                r.asset,
                Some((
                    format!("https://github.com/horizon-rust/horizon/releases/download/nightly/{asset}"),
                    0
                ))
            ),
            None => assert!(r.asset.is_none()),
        }
        assert!(parse_atom("<feed><entry><title>No nightly</title></entry></feed>").is_none());
        assert!(parse_atom("").is_none());
    }

    #[test]
    fn xml_unescape_reads_entities_and_leaves_unknown_ones() {
        assert_eq!(
            xml_unescape("a &amp; b &lt;c&gt; &#39;d&#39; &#x41; &quot;e&quot;"),
            "a & b <c> 'd' A \"e\""
        );
        assert_eq!(xml_unescape("x &unknown; y"), "x &unknown; y");
        assert_eq!(xml_unescape("plain"), "plain");
    }
}
