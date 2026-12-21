//! What is on the clipboard, how it is chosen from the offered types, and which
//! types a write offers.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::{CONCEALED_HINT, ClipboardError, KDE_HINT, MARKER, Offers, files};

#[derive(Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    /// A single http or https URL, without surrounding whitespace.
    Link(String),
    /// `text` is the plain text offered with the HTML, or the HTML without its tags.
    Html {
        html: String,
        text: String,
    },
    /// PNG or JPEG.
    Image {
        mime: String,
        bytes: Vec<u8>,
    },
    Files(Vec<PathBuf>),
}

impl Content {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Text(_) => "Text",
            Self::Link(_) => "Link",
            Self::Html { .. } => "Html",
            Self::Image { .. } => "Image",
            Self::Files(_) => "Files",
        }
    }

    /// Bytes of content.
    pub fn size(&self) -> usize {
        match self {
            Self::Text(text) | Self::Link(text) => text.len(),
            Self::Html { html, text } => html.len() + text.len(),
            Self::Image { bytes, .. } => bytes.len(),
            Self::Files(paths) => paths.iter().map(|path| path.as_os_str().len()).sum(),
        }
    }
}

/// Copied text is often secret, so only the kind and the size are shown.
impl fmt::Debug for Content {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(self.kind())
            .field("bytes", &self.size())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub content: Content,
    /// A password manager asked for this value to be kept out of histories.
    pub sensitive: bool,
    /// Every type the source offered, in its own order.
    pub types: Vec<String>,
}

/// The selection of a display, as far as reading needs it.
pub(crate) trait Selection {
    fn types(&self) -> Vec<String>;
    /// Reads one type. Gives `TooLarge` rather than returning more than `limit` bytes.
    fn fetch(&mut self, mime: &str, limit: usize) -> Result<Vec<u8>, ClipboardError>;
}

const TEXT: [&str; 4] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
];
/// A list of files that cannot be read counts against this, not against the limit.
const URI_LIST_BUDGET: usize = 1 << 20;
const IMAGES: [&str; 2] = ["image/png", "image/jpeg"];

/// Picks the richest usable type, in this order: files, image (PNG, then JPEG),
/// HTML, link, text. `limit` covers everything read for one snapshot.
pub(crate) fn snapshot(
    selection: &mut dyn Selection,
    limit: usize,
) -> Result<Option<Snapshot>, ClipboardError> {
    let types = selection.types();
    if types.is_empty() {
        return Ok(None);
    }
    let mut reader = Reader {
        selection,
        types: &types,
        limit,
        left: limit,
    };
    let sensitive = reader.sensitive();
    Ok(reader.content()?.map(|content| Snapshot {
        content,
        sensitive,
        types,
    }))
}

struct Reader<'a> {
    selection: &'a mut dyn Selection,
    types: &'a [String],
    limit: usize,
    left: usize,
}

impl Reader<'_> {
    /// `None` when the source does not offer the type.
    fn get(&mut self, mime: &str) -> Result<Option<Vec<u8>>, ClipboardError> {
        let Some(offered) = self.types.iter().find(|t| t.eq_ignore_ascii_case(mime)) else {
            return Ok(None);
        };
        match self.selection.fetch(offered, self.left) {
            Ok(bytes) => {
                self.left -= bytes.len();
                Ok(Some(bytes))
            }
            Err(ClipboardError::TooLarge { .. }) => {
                Err(ClipboardError::TooLarge { limit: self.limit })
            }
            Err(error) => Err(error),
        }
    }

    /// Like `get`, but with a budget of its own that only a good answer draws on.
    /// `None` also when the type is too large to be what it claims.
    fn try_get(&mut self, mime: &str, budget: usize) -> Result<Option<Vec<u8>>, ClipboardError> {
        let Some(offered) = self.types.iter().find(|t| t.eq_ignore_ascii_case(mime)) else {
            return Ok(None);
        };
        match self.selection.fetch(offered, budget.min(self.left)) {
            Err(ClipboardError::TooLarge { .. }) => Ok(None),
            other => other.map(Some),
        }
    }

    fn sensitive(&mut self) -> bool {
        if self.types.iter().any(|t| t == CONCEALED_HINT) {
            return true;
        }
        if !self.types.iter().any(|t| t == KDE_HINT) {
            return false;
        }
        // The hint is small and does not count against the limit. When it cannot
        // be read, assume the worst.
        match self.selection.fetch(KDE_HINT, 64) {
            Ok(value) => value.trim_ascii() == b"secret",
            Err(_) => true,
        }
    }

    fn text(&mut self) -> Result<Option<String>, ClipboardError> {
        for mime in TEXT {
            let Some(bytes) = self.get(mime)? else {
                continue;
            };
            if mime == "STRING" {
                return Ok(Some(bytes.iter().map(|&byte| char::from(byte)).collect()));
            }
            if let Ok(text) = String::from_utf8(bytes) {
                return Ok(Some(text));
            }
        }
        Ok(None)
    }

    fn content(&mut self) -> Result<Option<Content>, ClipboardError> {
        if let Some(bytes) = self.try_get("text/uri-list", URI_LIST_BUDGET)?
            && let Some(paths) = files::parse(&bytes)
        {
            self.left -= bytes.len();
            return Ok(Some(Content::Files(paths)));
        }
        for mime in IMAGES {
            if let Some(bytes) = self.get(mime)? {
                return Ok(Some(Content::Image {
                    mime: mime.into(),
                    bytes,
                }));
            }
        }
        // Not UTF-8 (some programs send UTF-16): fall back to the plain text.
        if let Some(Ok(html)) = self.get("text/html")?.map(String::from_utf8) {
            let text = self.text()?.unwrap_or_else(|| strip_tags(&html));
            return Ok(Some(Content::Html { html, text }));
        }
        Ok(self.text()?.map(|text| {
            if is_link(text.trim()) {
                Content::Link(text.trim().into())
            } else {
                Content::Text(text)
            }
        }))
    }
}

/// A single http or https URL with a host and nothing else.
pub(crate) fn is_link(text: &str) -> bool {
    let rest = ["http://", "https://"].iter().find_map(|scheme| {
        text.get(..scheme.len())
            .filter(|head| head.eq_ignore_ascii_case(scheme))
            .map(|_| &text[scheme.len()..])
    });
    let Some(rest) = rest else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !text.chars().any(|c| c.is_whitespace() || c.is_control())
        && host.starts_with(|c: char| c.is_alphanumeric() || c == '[')
}

/// Tags that end a line of text.
const BLOCKS: [&str; 30] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "dd",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "tr",
];

/// shortcut: drops tags and decodes only the common entities, so script and style
/// bodies stay in the text; replace with a real HTML parser if the fallback matters.
fn strip_tags(html: &str) -> String {
    let mut out = String::new();
    let mut line_break = false;
    let mut rest = html;
    while let Some(c) = rest.chars().next() {
        // A `<` only starts a tag when a name, `!` or `?` follows and a `>` closes it.
        let tag = rest.strip_prefix('<').and_then(|inner| {
            let name = inner.strip_prefix('/').unwrap_or(inner);
            let starts =
                name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '!' || c == '?');
            let end = inner.find('>')?;
            starts.then_some((name, end))
        });
        if let Some((name, end)) = tag {
            let name: String = name
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect::<String>()
                .to_ascii_lowercase();
            line_break |= BLOCKS.contains(&name.as_str());
            rest = &rest[end + 2..];
            continue;
        }
        // Breaks are only made between text, never at the start or end.
        if line_break && c != '\n' && !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        line_break = false;
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    [
        ("&nbsp;", " "),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&amp;", "&"),
    ]
    .iter()
    .fold(out, |text, (entity, plain)| text.replace(entity, plain))
}

fn aliases(offers: &mut Offers, text: &str) {
    let data: Arc<[u8]> = text.as_bytes().into();
    // STRING promises Latin-1, so only plain ASCII may use it.
    let legacy: &[&str] = if text.is_ascii() { &["STRING"] } else { &[] };
    for mime in ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
        .iter()
        .chain(legacy)
    {
        offers.push(((*mime).into(), data.clone()));
    }
}

/// Every type to offer for a write, richest first, then the marker and the hint.
pub(crate) fn offers(
    content: &Content,
    sensitive: bool,
    token: &str,
) -> Result<Offers, ClipboardError> {
    let mut offers = Offers::new();
    match content {
        Content::Text(text) => aliases(&mut offers, text),
        Content::Link(link) => {
            if !is_link(link) {
                return Err(ClipboardError::Unsupported(
                    "a link must be one http or https URL".into(),
                ));
            }
            aliases(&mut offers, link);
        }
        Content::Html { html, text } => {
            offers.push(("text/html".into(), html.as_bytes().into()));
            aliases(&mut offers, text);
        }
        Content::Image { mime, bytes } => {
            if !IMAGES.contains(&mime.as_str()) {
                return Err(ClipboardError::Unsupported(format!(
                    "{mime} cannot be copied, only PNG and JPEG"
                )));
            }
            offers.push((mime.clone(), bytes.as_slice().into()));
        }
        Content::Files(paths) => {
            let urls = files::uri_list(paths)?;
            offers.push(("text/uri-list".into(), urls.join("\r\n").as_bytes().into()));
            // What GNOME-family file managers paste from.
            offers.push((
                "x-special/gnome-copied-files".into(),
                format!("copy\n{}", urls.join("\n")).as_bytes().into(),
            ));
            let names: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
            aliases(&mut offers, &names.join("\n"));
        }
    }
    offers.push((MARKER.into(), token.as_bytes().into()));
    if sensitive {
        offers.push((KDE_HINT.into(), b"secret".as_slice().into()));
    }
    Ok(offers)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A selection made of a few types.
    pub(crate) struct Fixed(pub Vec<(&'static str, Vec<u8>)>);

    impl Selection for Fixed {
        fn types(&self) -> Vec<String> {
            self.0.iter().map(|(mime, _)| (*mime).into()).collect()
        }

        fn fetch(&mut self, mime: &str, limit: usize) -> Result<Vec<u8>, ClipboardError> {
            let (_, data) = self.0.iter().find(|(m, _)| *m == mime).unwrap();
            if data.len() > limit {
                return Err(ClipboardError::TooLarge { limit });
            }
            Ok(data.clone())
        }
    }

    fn read(types: Vec<(&'static str, &[u8])>, limit: usize) -> Option<Snapshot> {
        let mut selection = Fixed(types.into_iter().map(|(m, d)| (m, d.to_vec())).collect());
        snapshot(&mut selection, limit).unwrap()
    }

    fn content(types: Vec<(&'static str, &[u8])>) -> Content {
        read(types, 1 << 20).unwrap().content
    }

    #[test]
    fn debug_never_prints_content() {
        let secret = "hunter2-correct-horse";
        let all = [
            Content::Text(secret.into()),
            Content::Link(format!("https://{secret}.example")),
            Content::Html {
                html: format!("<b>{secret}</b>"),
                text: secret.into(),
            },
            Content::Image {
                mime: "image/png".into(),
                bytes: secret.into(),
            },
            Content::Files(vec![format!("/home/{secret}").into()]),
        ];
        for content in all {
            let snapshot = Snapshot {
                content: content.clone(),
                sensitive: true,
                types: vec!["text/plain".into()],
            };
            for shown in [
                format!("{content:?}"),
                format!("{snapshot:?}"),
                format!("{snapshot:#?}"),
            ] {
                assert!(!shown.contains(secret), "{shown}");
                assert!(!shown.contains("hunter"), "{shown}");
            }
        }
        assert_eq!(
            format!("{:?}", Content::Text("abc".into())),
            "Text { bytes: 3 }"
        );
    }

    #[test]
    fn text_survives_exactly() {
        for text in [
            "",
            "héllo wörld",
            "😀 emoji 👨‍👩‍👧",
            "a\nb\r\nc\n\n",
            "  padded  ",
            "no newline",
        ] {
            let found = content(vec![("text/plain;charset=utf-8", text.as_bytes())]);
            assert_eq!(found, Content::Text(text.into()), "{text:?}");
        }
    }

    #[test]
    fn text_aliases_are_tried_in_order_and_bad_utf8_is_skipped() {
        let found = content(vec![
            ("text/plain", b"\xff\xfe"),
            ("UTF8_STRING", "ok".as_bytes()),
        ]);
        assert_eq!(found, Content::Text("ok".into()));
        let found = content(vec![("STRING", b"caf\xe9")]);
        assert_eq!(found, Content::Text("café".into()));
        let found = content(vec![("TEXT/PLAIN;CHARSET=UTF-8", b"loud")]);
        assert_eq!(found, Content::Text("loud".into()));
    }

    #[test]
    fn richest_type_wins() {
        let all = vec![
            ("text/plain;charset=utf-8", b"fallback".as_slice()),
            ("text/html", b"<p>rich</p>"),
            ("image/jpeg", b"jpeg"),
            ("image/png", b"png"),
            ("text/uri-list", b"file:///tmp/a\r\n"),
        ];
        assert_eq!(content(all.clone()), Content::Files(vec!["/tmp/a".into()]));
        let no_files = all[..4].to_vec();
        assert_eq!(
            content(no_files.clone()),
            Content::Image {
                mime: "image/png".into(),
                bytes: b"png".to_vec()
            }
        );
        let no_png = vec![no_files[0], no_files[1], no_files[2]];
        assert_eq!(
            content(no_png.clone()),
            Content::Image {
                mime: "image/jpeg".into(),
                bytes: b"jpeg".to_vec()
            }
        );
        assert_eq!(
            content(no_png[..2].to_vec()),
            Content::Html {
                html: "<p>rich</p>".into(),
                text: "fallback".into()
            }
        );
        assert_eq!(
            content(no_png[..1].to_vec()),
            Content::Text("fallback".into())
        );
    }

    #[test]
    fn html_without_text_gets_a_plain_fallback() {
        let found = content(vec![("text/html", b"<p>a &amp; b<br>&lt;c&gt;</p>")]);
        assert_eq!(
            found,
            Content::Html {
                html: "<p>a &amp; b<br>&lt;c&gt;</p>".into(),
                text: "a & b\n<c>".into()
            }
        );
    }

    #[test]
    fn block_tags_and_br_break_lines_and_a_stray_less_than_stays() {
        let text = |html: &str| strip_tags(html);
        assert_eq!(text("<p>one</p><p>two</p>"), "one\ntwo");
        assert_eq!(text("a<br>b<br/>c<BR />d"), "a\nb\nc\nd");
        assert_eq!(text("<div>x</div>\n<div>y</div>"), "x\ny");
        assert_eq!(text("<ul><li>a</li><li>b</li></ul>"), "a\nb");
        assert_eq!(text("<b>bold</b> and <i>it</i>"), "bold and it");
        assert_eq!(text("1 < 2 and 3 > 2"), "1 < 2 and 3 > 2");
        assert_eq!(text("x<3 and y<z"), "x<3 and y<z");
        assert_eq!(text("a <b without end"), "a <b without end");
        assert_eq!(text("<p>é 😀</p>"), "é 😀");
        assert_eq!(text("&lt;b&gt; &amp; <!-- c -->x"), "<b> & x");
    }

    #[test]
    fn a_list_of_files_that_cannot_be_used_does_not_use_up_the_limit() {
        // 9 bytes of junk with the type claiming files, and 9 bytes of text, within 10.
        let junk = read(
            vec![
                ("text/uri-list", b"not files"),
                ("text/plain", b"the text!"),
            ],
            10,
        );
        assert_eq!(junk.unwrap().content, Content::Text("the text!".into()));
        // Larger than its own budget, it is not a list of files at all.
        let big = vec![b'x'; URI_LIST_BUDGET + 1];
        let mut selection = Fixed(vec![
            ("text/uri-list", big),
            ("text/plain", b"fine".to_vec()),
        ]);
        let found = snapshot(&mut selection, 10 << 20).unwrap().unwrap();
        assert_eq!(found.content, Content::Text("fine".into()));
    }

    #[test]
    fn a_hostile_uri_list_falls_back_to_the_text() {
        let found = content(vec![
            ("text/uri-list", b"file://evil/x"),
            ("text/plain", b"/tmp/x"),
        ]);
        assert_eq!(found, Content::Text("/tmp/x".into()));
        assert!(read(vec![("text/uri-list", b"file://evil/x")], 100).is_none());
    }

    #[test]
    fn links_are_single_http_urls() {
        for ok in [
            "http://a.example",
            "https://example.com/p?q=1#f",
            "HTTPS://EXAMPLE.COM",
            "http://[::1]:8080/",
        ] {
            assert!(is_link(ok), "{ok}");
        }
        for bad in [
            "",
            "example.com",
            "ftp://a.example",
            "https://",
            "https:///path",
            "http://a b",
            "https://a.example\nhttps://b.example",
            "javascript:alert(1)",
            "see https://a.example",
            "https://a.example/\u{7}",
        ] {
            assert!(!is_link(bad), "{bad:?}");
        }
        assert_eq!(
            content(vec![("text/plain", b"  https://a.example/x\n")]),
            Content::Link("https://a.example/x".into())
        );
        assert_eq!(
            content(vec![("text/plain", b"https://a.example/x and more")]),
            Content::Text("https://a.example/x and more".into())
        );
    }

    #[test]
    fn sensitivity_follows_the_hints() {
        let with = |hint: &'static str, value: &'static [u8]| {
            read(vec![("text/plain", b"pw"), (hint, value)], 100)
                .unwrap()
                .sensitive
        };
        assert!(with(KDE_HINT, b"secret"));
        assert!(with(KDE_HINT, b"secret\n"));
        assert!(!with(KDE_HINT, b"public"));
        assert!(!with(KDE_HINT, b""));
        assert!(with(CONCEALED_HINT, b""));
        assert!(!read(vec![("text/plain", b"pw")], 100).unwrap().sensitive);
    }

    #[test]
    fn an_unreadable_hint_counts_as_secret() {
        struct Broken;
        impl Selection for Broken {
            fn types(&self) -> Vec<String> {
                vec!["text/plain".into(), KDE_HINT.into()]
            }
            fn fetch(&mut self, mime: &str, _: usize) -> Result<Vec<u8>, ClipboardError> {
                if mime == KDE_HINT {
                    Err(ClipboardError::Timeout)
                } else {
                    Ok(b"pw".to_vec())
                }
            }
        }
        assert!(snapshot(&mut Broken, 100).unwrap().unwrap().sensitive);
    }

    #[test]
    fn the_limit_covers_everything_read_for_one_snapshot() {
        let types = vec![
            ("text/html", b"12345".as_slice()),
            ("text/plain", b"123456"),
        ];
        assert!(matches!(
            snapshot(
                &mut Fixed(types.iter().map(|(m, d)| (*m, d.to_vec())).collect()),
                10
            ),
            Err(ClipboardError::TooLarge { limit: 10 })
        ));
        assert!(read(types.clone(), 11).is_some());
        assert!(matches!(
            snapshot(&mut Fixed(vec![("image/png", vec![0; 11])]), 10),
            Err(ClipboardError::TooLarge { limit: 10 })
        ));
        assert!(read(vec![("image/png", &[0; 10])], 10).is_some());
        assert!(read(vec![("text/plain", b"")], 0).is_some());
    }

    #[test]
    fn nothing_usable_is_none() {
        assert!(read(vec![], 10).is_none());
        assert!(read(vec![(MARKER, b"x"), ("application/x-other", b"y")], 10).is_none());
    }

    #[test]
    fn writes_offer_every_fitting_type_and_the_marker() {
        let mimes = |content: &Content, sensitive| -> Vec<String> {
            offers(content, sensitive, "tok")
                .unwrap()
                .into_iter()
                .map(|(m, _)| m)
                .collect()
        };
        let text = mimes(&Content::Text("é".into()), false);
        assert_eq!(
            text,
            [
                "text/plain;charset=utf-8",
                "text/plain",
                "UTF8_STRING",
                MARKER
            ]
        );
        let ascii = mimes(&Content::Text("a".into()), true);
        assert!(ascii.contains(&"STRING".to_owned()) && ascii.contains(&KDE_HINT.to_owned()));
        let html = mimes(
            &Content::Html {
                html: "<b>x</b>".into(),
                text: "x".into(),
            },
            false,
        );
        assert_eq!(html[0], "text/html");
        assert!(html.contains(&"UTF8_STRING".to_owned()));
        let image = Content::Image {
            mime: "image/png".into(),
            bytes: vec![1],
        };
        assert_eq!(mimes(&image, false), ["image/png", MARKER]);
        let files = mimes(&Content::Files(vec!["/a".into()]), false);
        assert_eq!(files[0], "text/uri-list");
        let found = offers(&Content::Text("x".into()), false, "tok").unwrap();
        assert_eq!(&*found.last().unwrap().1, b"tok");
    }

    #[test]
    fn writes_refuse_what_cannot_be_offered() {
        let gif = Content::Image {
            mime: "image/gif".into(),
            bytes: vec![],
        };
        assert!(offers(&gif, false, "t").is_err());
        assert!(offers(&Content::Link("not a link".into()), false, "t").is_err());
        assert!(offers(&Content::Files(vec!["rel".into()]), false, "t").is_err());
        assert!(matches!(
            offers(&Content::Files(vec![]), false, "t"),
            Err(ClipboardError::Unsupported(_))
        ));
    }
}
