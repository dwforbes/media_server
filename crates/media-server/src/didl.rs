use media_db::{Billing, BrowseItem, MediaKind};

use crate::tree::{About, Entry};

pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Not characters in XML 1.0: one of these in a title would
            // make the whole DIDL/SOAP document unparseable for a strict
            // client, taking the container with it.
            '\u{0}'..='\u{8}' | '\u{B}' | '\u{C}' | '\u{E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}' => {}
            _ => out.push(c),
        }
    }
    out
}

/// DLNA duration format: H:MM:SS.
fn didl_duration(ms: i64) -> String {
    let total_secs = ms / 1000;
    format!(
        "{}:{:02}:{:02}",
        total_secs / 3600,
        (total_secs % 3600) / 60,
        total_secs % 60
    )
}

pub fn item_class(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movies => "object.item.videoItem.movie",
        MediaKind::Tv => "object.item.videoItem",
        MediaKind::Music => "object.item.audioItem.musicTrack",
    }
}

/// The IMDb id, in the element Kodi's UPnP library defined for it (and
/// reads back): DIDL-Lite has no property of its own for one.
fn render_imdb_id(out: &mut String, imdb_id: Option<&str>) {
    if let Some(id) = imdb_id.and_then(crate::http::imdb_title_id) {
        out.push_str(&format!("<xbmc:uniqueidentifier>{id}</xbmc:uniqueidentifier>"));
    }
}

/// A plot, a score and a tagline, where clients look for them. Most show
/// dc:description and nothing else, and no standard property holds a score
/// (upnp:rating is the age certificate) or a tagline, so those lead the
/// description. Kodi reads the plot from upnp:longDescription and the
/// score from its own xbmc:rating.
fn render_description(out: &mut String, plot: Option<&str>, rating: Option<f64>, tagline: Option<&str>) {
    let plot = plot.filter(|p| !p.is_empty());
    let rating = rating.filter(|r| *r > 0.0);
    let score = rating.map(|r| format!("IMDb {r:.1}/10"));
    let parts: Vec<&str> = [score.as_deref(), tagline, plot].into_iter().flatten().collect();
    if !parts.is_empty() {
        out.push_str(&format!("<dc:description>{}</dc:description>", xml_escape(&parts.join(" · "))));
    }
    if let Some(plot) = plot {
        out.push_str(&format!("<upnp:longDescription>{}</upnp:longDescription>", xml_escape(plot)));
    }
    if let Some(rating) = rating {
        out.push_str(&format!("<xbmc:rating>{rating:.1}</xbmc:rating>"));
    }
}

/// The rest of the billing, each where UPnP has a property for it.
fn render_billing(out: &mut String, billing: &Billing) {
    if let Some(certificate) = &billing.certificate {
        out.push_str(&format!("<upnp:rating>{}</upnp:rating>", xml_escape(certificate)));
    }
    for studio in &billing.studios {
        out.push_str(&format!("<dc:publisher>{}</dc:publisher>", xml_escape(studio)));
    }
    for member in &billing.cast {
        let role = member.role.as_ref().map(|r| format!(r#" role="{}""#, xml_escape(r))).unwrap_or_default();
        out.push_str(&format!("<upnp:actor{role}>{}</upnp:actor>", xml_escape(&member.name)));
    }
}

fn render_genre(out: &mut String, genre: Option<&str>) {
    if let Some(genre) = genre {
        out.push_str(&format!("<upnp:genre>{}</upnp:genre>", xml_escape(genre)));
    }
}

/// dc:date wants a whole date; a year alone becomes its first day.
fn render_date(out: &mut String, date: &str) {
    let rest = if date.contains('-') { "" } else { "-01-01" };
    out.push_str(&format!("<dc:date>{}{rest}</dc:date>", xml_escape(date)));
}

fn render_artist(out: &mut String, artist: &str) {
    let artist = xml_escape(artist);
    out.push_str(&format!("<upnp:artist>{artist}</upnp:artist><dc:creator>{artist}</dc:creator>"));
}

/// Where an episode, a season or a series belongs.
fn render_series(out: &mut String, series: Option<&str>, season: Option<i64>) {
    if let Some(series) = series {
        out.push_str(&format!("<upnp:seriesTitle>{}</upnp:seriesTitle>", xml_escape(series)));
    }
    if let Some(season) = season {
        out.push_str(&format!("<upnp:episodeSeason>{season}</upnp:episodeSeason>"));
    }
}

/// protocolInfo fourth field: seek-by-byte-range supported, no conversion.
pub const DLNA_FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

fn render_item(out: &mut String, id: &str, parent: &str, item: &BrowseItem, base_url: &str) {
    out.push_str(&format!(
        r#"<item id="{}" parentID="{}" restricted="1">"#,
        xml_escape(id),
        xml_escape(parent)
    ));
    out.push_str(&format!("<dc:title>{}</dc:title>", xml_escape(&item.title)));
    out.push_str(&format!(
        "<upnp:class>{}</upnp:class>",
        item_class(item.kind)
    ));
    if let Some(date) = item.aired.clone().or(item.year.map(|y| y.to_string())) {
        render_date(out, &date);
    }
    render_description(out, item.plot.as_deref(), item.rating, item.billing.tagline.as_deref());
    render_genre(out, item.genre.as_deref());
    if let Some(director) = &item.director {
        out.push_str(&format!(
            "<upnp:director>{}</upnp:director>",
            xml_escape(director)
        ));
    }
    render_billing(out, &item.billing);
    if let Some(artist) = &item.artist {
        render_artist(out, artist);
    }
    if let Some(artist) = &item.album_artist {
        out.push_str(&format!(r#"<upnp:artist role="AlbumArtist">{}</upnp:artist>"#, xml_escape(artist)));
    }
    if let Some(album) = &item.album {
        out.push_str(&format!("<upnp:album>{}</upnp:album>", xml_escape(album)));
    }
    if let Some(track_no) = item.track_no {
        out.push_str(&format!(
            "<upnp:originalTrackNumber>{track_no}</upnp:originalTrackNumber>"
        ));
    }
    // Kodi takes a video with a series but no programme for a whole show.
    if let Some(title) = &item.episode_title {
        out.push_str(&format!("<upnp:programTitle>{}</upnp:programTitle>", xml_escape(title)));
    }
    render_series(out, item.series.as_deref(), item.season);
    if let Some(episode) = item.episode {
        out.push_str(&format!(
            "<upnp:episodeNumber>{episode}</upnp:episodeNumber>"
        ));
    }
    for language in item.streams.audio_languages.iter().flat_map(|l| l.split(',')) {
        out.push_str(&format!("<dc:language>{}</dc:language>", xml_escape(language)));
    }
    render_imdb_id(out, item.imdb_id.as_deref());
    if item.has_art {
        out.push_str(&format!(
            r#"<upnp:albumArtURI dlna:profileID="JPEG_TN">{base_url}/art/{}</upnp:albumArtURI>"#,
            item.art_file_id.unwrap_or(item.file_id)
        ));
    }

    // Primary rendition first; naive clients that only read the first
    // <res> get the best quality.
    render_res(out, &item.primary_rendition(), base_url);
    for rendition in &item.renditions {
        render_res(out, rendition, base_url);
    }
    out.push_str("</item>");
}

fn render_res(out: &mut String, r: &media_db::Rendition, base_url: &str) {
    let mut attrs = format!(
        r#"protocolInfo="http-get:*:{}:{}" size="{}""#,
        xml_escape(&r.mime),
        DLNA_FEATURES,
        r.size
    );
    if let Some(ms) = r.duration_ms {
        attrs.push_str(&format!(r#" duration="{}""#, didl_duration(ms)));
    }
    if let (Some(w), Some(h)) = (r.width, r.height) {
        attrs.push_str(&format!(r#" resolution="{w}x{h}""#));
    }
    // The audio figures have standard attributes; codecs and the picture's
    // depth and range have none, so those are in this server's namespace
    // (documented in the README). On <res> because they differ between
    // renditions of one item. Unknown ones are left out.
    let s = &r.streams;
    for (name, value) in [
        ("sampleFrequency", s.audio_sample_rate),
        ("bitsPerSample", s.audio_bit_depth),
        ("nrAudioChannels", s.audio_channels),
        ("rms:videoBitDepth", s.video_bit_depth),
    ] {
        if let Some(value) = value {
            attrs.push_str(&format!(r#" {name}="{value}""#));
        }
    }
    for (name, value) in [
        ("rms:videoCodec", &s.video_codec),
        ("rms:audioCodec", &s.audio_codec),
        ("rms:dynamicRange", &s.dynamic_range),
        ("rms:audioLanguages", &s.audio_languages),
    ] {
        if let Some(value) = value {
            attrs.push_str(&format!(r#" {name}="{}""#, xml_escape(value)));
        }
    }
    out.push_str(&format!("<res {attrs}>{}/media/{}</res>", xml_escape(base_url), r.file_id));
}

#[allow(clippy::too_many_arguments)]
fn render_container(
    out: &mut String,
    id: &str,
    parent: &str,
    title: &str,
    class: &str,
    picture: Option<String>,
    about: &About,
    base_url: &str,
) {
    out.push_str(&format!(
        r#"<container id="{}" parentID="{}" restricted="1" searchable="1">"#,
        xml_escape(id),
        xml_escape(parent)
    ));
    out.push_str(&format!("<dc:title>{}</dc:title>", xml_escape(title)));
    out.push_str(&format!("<upnp:class>{class}</upnp:class>"));
    if let Some(date) = &about.date {
        render_date(out, date);
    }
    render_description(out, about.plot.as_deref(), about.rating, about.billing.tagline.as_deref());
    render_genre(out, about.genre.as_deref());
    render_billing(out, &about.billing);
    if let Some(artist) = &about.artist {
        render_artist(out, artist);
    }
    render_series(out, about.series.as_deref(), about.season);
    render_imdb_id(out, about.imdb_id.as_deref());
    if let Some(path) = picture {
        out.push_str(&format!(
            r#"<upnp:albumArtURI dlna:profileID="JPEG_TN">{base_url}{}</upnp:albumArtURI>"#,
            xml_escape(&path)
        ));
    }
    out.push_str("</container>");
}

/// Render entries as a DIDL-Lite document.
pub fn render(entries: &[Entry], base_url: &str) -> String {
    let mut out = String::from(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/" xmlns:xbmc="urn:schemas-xbmc-org:metadata-1-0/" xmlns:rms="urn:schemas-rust-mediaserver:metadata-1-0/">"#,
    );
    for entry in entries {
        match entry {
            Entry::Container { id, parent, title, class, about, .. } => {
                render_container(&mut out, id, parent, title, class, entry.picture(), about, base_url)
            }
            Entry::Item { id, parent, item } => {
                render_item(&mut out, id, parent, item, base_url)
            }
        }
    }
    out.push_str("</DIDL-Lite>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use media_db::StreamInfo;

    fn movie() -> BrowseItem {
        let mut item = BrowseItem::new(7, MediaKind::Movies, "Heat".into(), "video/mp4".into(), 9);
        item.imdb_id = Some("tt0113277".into());
        item.streams = StreamInfo {
            video_codec: Some("hevc".into()),
            audio_codec: Some("eac3".into()),
            audio_channels: Some(6),
            audio_sample_rate: Some(48000),
            audio_bit_depth: None,
            video_bit_depth: Some(10),
            dynamic_range: Some("dolby-vision,hdr10".into()),
            audio_languages: Some("en,fr".into()),
        };
        item
    }

    fn didl(item: BrowseItem) -> String {
        render(&[Entry::Item { id: "it:7".into(), parent: "mv:all".into(), item }], "http://h:1")
    }

    /// Element and attribute names a namespace-aware parser would reject
    /// for want of a declaration.
    fn undeclared(xml: &str) -> Vec<String> {
        use quick_xml::{events::Event, name::ResolveResult, NsReader};
        let mut reader = NsReader::from_str(xml);
        let mut out = Vec::new();
        loop {
            match reader.read_event().unwrap() {
                Event::Eof => return out,
                Event::Start(e) => {
                    if let ResolveResult::Unknown(p) = reader.resolver().resolve_element(e.name()).0 {
                        out.push(String::from_utf8(p).unwrap());
                    }
                    for a in e.attributes() {
                        if let ResolveResult::Unknown(p) = reader.resolver().resolve_attribute(a.unwrap().key).0 {
                            out.push(String::from_utf8(p).unwrap());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn an_item_says_what_its_streams_are() {
        let xml = didl(movie());
        assert!(xml.contains("<dc:language>en</dc:language><dc:language>fr</dc:language>"), "{xml}");
        assert!(xml.contains("<xbmc:uniqueidentifier>tt0113277</xbmc:uniqueidentifier>"), "{xml}");
        for attr in [
            r#"sampleFrequency="48000""#,
            r#"nrAudioChannels="6""#,
            r#"rms:videoBitDepth="10""#,
            r#"rms:videoCodec="hevc""#,
            r#"rms:audioCodec="eac3""#,
            r#"rms:dynamicRange="dolby-vision,hdr10""#,
            r#"rms:audioLanguages="en,fr""#,
        ] {
            assert!(xml.contains(attr), "{attr} in {xml}");
        }
        assert!(!xml.contains("bitsPerSample"), "an unknown figure is left out");
        assert_eq!(undeclared(&xml), Vec::<String>::new());
    }

    #[test]
    fn an_episode_says_which_season_it_is_in() {
        let mut item = BrowseItem::new(7, MediaKind::Tv, "Pilot".into(), "video/mp4".into(), 9);
        item.series = Some("Show".into());
        (item.season, item.episode) = (Some(0), Some(3)); // season 0 is Specials, not unknown
        let xml = didl(item);
        assert!(xml.contains("<upnp:episodeSeason>0</upnp:episodeSeason><upnp:episodeNumber>3</upnp:episodeNumber>"), "{xml}");
        assert!(!didl(movie()).contains("episodeSeason"));
    }

    #[test]
    fn a_description_is_made_of_what_is_known() {
        let about = |plot: Option<&str>, rating| {
            let mut out = String::new();
            render_description(&mut out, plot, rating, None);
            out
        };
        assert_eq!(
            about(Some("Cops & robbers"), Some(8.0)),
            "<dc:description>IMDb 8.0/10 · Cops &amp; robbers</dc:description>\
             <upnp:longDescription>Cops &amp; robbers</upnp:longDescription><xbmc:rating>8.0</xbmc:rating>"
        );
        assert_eq!(about(None, Some(8.25)), "<dc:description>IMDb 8.2/10</dc:description><xbmc:rating>8.2</xbmc:rating>");
        assert_eq!(about(Some("P"), None), "<dc:description>P</dc:description><upnp:longDescription>P</upnp:longDescription>");
        // A sidecar's 0 means nobody has rated it.
        assert_eq!(about(Some(""), Some(0.0)), "");
    }

    #[test]
    fn an_air_date_beats_a_year_and_a_year_becomes_a_date() {
        let mut item = movie();
        item.year = Some(1995);
        assert!(didl(item.clone()).contains("<dc:date>1995-01-01</dc:date>"));
        item.aired = Some("2001".into());
        assert!(didl(item.clone()).contains("<dc:date>2001-01-01</dc:date>"));
        item.aired = Some("2001-03-04".into());
        assert!(didl(item).contains("<dc:date>2001-03-04</dc:date>"));
    }

    #[test]
    fn each_rendition_describes_its_own_file() {
        let mut item = movie();
        let mut hd = item.primary_rendition();
        hd.file_id = 8;
        hd.streams.video_codec = Some("h264".into());
        hd.streams.dynamic_range = Some("sdr".into());
        item.renditions.push(hd);
        let xml = didl(item);
        let res: Vec<&str> = xml.split("<res ").skip(1).collect();
        assert_eq!(res.len(), 2);
        assert!(res[0].contains(r#"rms:videoCodec="hevc""#) && res[0].contains("/media/7<"));
        assert!(res[1].contains(r#"rms:videoCodec="h264""#) && res[1].contains("/media/8<"));
        assert!(res[1].contains(r#"rms:dynamicRange="sdr""#));
    }

    #[test]
    fn nothing_known_adds_nothing_and_a_bad_id_is_not_relayed() {
        let mut item = movie();
        item.streams = StreamInfo::default();
        item.imdb_id = Some("tt<script>".into());
        let xml = didl(item);
        for absent in ["dc:language>", "uniqueidentifier", " rms:", "nrAudioChannels"] {
            assert!(!xml.contains(absent), "{absent} in {xml}");
        }
    }
}
