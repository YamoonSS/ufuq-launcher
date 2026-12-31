use super::*;

fn section(tag: &str, title: &str, date: &str, pre: bool) -> String {
    let label = if pre {
        r#"<span class="Label Label--warning">Pre-release</span>"#
    } else {
        r#"<span class="Label Label--success">Latest</span>"#
    };
    format!(
        r#"<section id="release-{tag}" aria-labelledby="hd-1"><h2 class="sr-only" id="hd-1">{title}</h2><div><span><a href="/horizon-rust/horizon/releases/tag/{tag}" class="Link--primary Link">{title}</a></span><span>{label}</span></div><relative-time datetime="{date}"></relative-time></section>"#
    )
}

fn page(sections: &[String]) -> String {
    format!(
        "<html><body>{}<footer><relative-time datetime=\"2000-01-01T00:00:00Z\"></relative-time><span>Pre-release</span></footer></body></html>",
        sections.concat()
    )
}

#[test]
fn the_releases_page_lists_game_releases_with_dates_and_pre_releases() {
    let html = page(&[
        section(
            "launcher@0.2.79",
            "Horizon launcher 0.2.79",
            "2026-11-18T23:51:15Z",
            false,
        ),
        section(
            "v0.2.97",
            "Horizon 0.2.97: Prepare, signs and 16 more fixes",
            "2026-10-28T20:57:32Z",
            false,
        ),
        section(
            "v0.2.1",
            "Horizon 0.2.1: Alpha &#39;test&#39; &amp; more",
            "2026-09-01T10:00:00Z",
            true,
        ),
    ]);
    let asset = "horizon-windows-x64.zip";
    let (list, sections) = parse_releases_html(&html, Some(asset), is_game_tag);
    assert_eq!(sections, 3);
    let tags: Vec<&str> = list.iter().map(|r| r.tag.as_str()).collect();
    assert_eq!(tags, ["v0.2.97", "v0.2.1"]);
    let newest = &list[0];
    assert_eq!(newest.name, "Horizon 0.2.97: Prepare, signs and 16 more fixes");
    assert_eq!(newest.date, "2026-10-28");
    assert!(!newest.prerelease);
    assert_eq!(
        newest.asset,
        Some((
            format!("https://github.com/horizon-rust/horizon/releases/download/v0.2.97/{asset}"),
            0
        ))
    );
    let alpha = &list[1];
    assert_eq!(alpha.name, "Horizon 0.2.1: Alpha 'test' & more");
    assert_eq!(alpha.date, "2026-09-01");
    assert!(alpha.prerelease);
    assert!(alpha.body.is_empty());
    let (list, _) = parse_releases_html(&html, None, is_game_tag);
    assert!(list.iter().all(|r| r.asset.is_none()));
}

#[test]
fn a_page_without_release_sections_lists_nothing() {
    let (list, sections) = parse_releases_html("<html><body>No results</body></html>", ASSET, is_game_tag);
    assert!(list.is_empty());
    assert_eq!(sections, 0);
}

#[test]
fn html_unescape_reads_named_and_numbered_entities() {
    assert_eq!(
        html_unescape("a &#39;b&#39; &amp; &lt;c&gt; &quot;d&quot; &#x41;"),
        "a 'b' & <c> \"d\" A"
    );
    assert_eq!(html_unescape("R&amp;D and &unknown; stay"), "R&D and &unknown; stay");
    assert_eq!(html_unescape("plain"), "plain");
}

#[test]
fn the_saved_release_list_is_reused_until_it_is_old() {
    let dir = std::env::temp_dir().join(format!(
        "horizon-releases-cache-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    assert!(read_releases_cache(&dir, None).is_none());
    let list = vec![Release {
        tag: "v0.2.97".into(),
        name: "Horizon 0.2.97".into(),
        body: String::new(),
        date: "2026-10-28".into(),
        asset: Some(("https://example.test/horizon.zip".into(), 0)),
        prerelease: false,
    }];
    write_releases_cache(&dir, &list);
    let fresh = read_releases_cache(&dir, Some(RELEASES_CACHE_TTL)).expect("fresh cache");
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].tag, "v0.2.97");
    assert_eq!(fresh[0].asset, list[0].asset);
    let path = dir.join(RELEASES_CACHE);
    let mut cache: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    cache["fetched"] = serde_json::json!(now_secs() - 3600);
    fs::write(&path, cache.to_string()).unwrap();
    assert!(read_releases_cache(&dir, Some(RELEASES_CACHE_TTL)).is_none());
    assert_eq!(read_releases_cache(&dir, None).map(|l| l.len()), Some(1));
    write_releases_cache(&dir, &[]);
    assert!(read_releases_cache(&dir, None).is_none());
    fs::write(&path, "{not json").unwrap();
    assert!(read_releases_cache(&dir, None).is_none());
    let _ = fs::remove_dir_all(&dir);
}
