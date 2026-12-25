//! SVG pictures from people, made safe to keep (W2-06; TS `routes/assets.ts`
//! does it with DOMPurify). The picture is read into a tree and written anew
//! from what is known to be harmless, so nothing of the upload is copied as it
//! is.

use roxmltree::{Document, Node, ParsingOptions};

const SVG: &str = "http://www.w3.org/2000/svg";
const XLINK: &str = "http://www.w3.org/1999/xlink";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const MOST_NODES: u32 = 200_000;
const MOST_DEPTH: usize = 200;
/// The reader needs much more memory and time than the text is long: each
/// element that declares a namespace copies all that it is within, and each
/// attribute is compared with all the others of its element.
const MOST_BYTES: usize = 1024 * 1024;
const MOST_NAMESPACES: usize = 200;
const MOST_ATTRIBUTES: usize = 500;

/// What may stay, as in DOMPurify's `svg` and `svgFilters`. Not among it are
/// scripts, other documents, pictures from elsewhere, animations and `use`.
const ELEMENTS: [&str; 61] = [
    "a",
    "circle",
    "clipPath",
    "defs",
    "desc",
    "ellipse",
    "feBlend",
    "feColorMatrix",
    "feComponentTransfer",
    "feComposite",
    "feConvolveMatrix",
    "feDiffuseLighting",
    "feDisplacementMap",
    "feDistantLight",
    "feDropShadow",
    "feFlood",
    "feFuncA",
    "feFuncB",
    "feFuncG",
    "feFuncR",
    "feGaussianBlur",
    "feMerge",
    "feMergeNode",
    "feMorphology",
    "feOffset",
    "fePointLight",
    "feSpecularLighting",
    "feSpotLight",
    "feTile",
    "feTurbulence",
    "filter",
    "font",
    "g",
    "glyph",
    "glyphRef",
    "hkern",
    "line",
    "linearGradient",
    "marker",
    "mask",
    "mpath",
    "path",
    "pattern",
    "polygon",
    "polyline",
    "radialGradient",
    "rect",
    "stop",
    "style",
    "svg",
    "switch",
    "symbol",
    "text",
    "textPath",
    "title",
    "tref",
    "tspan",
    "view",
    "vkern",
    "altGlyph",
    "altGlyphItem",
];

/// The picture without what could run, load or lead somewhere. None if it is
/// no SVG, or too much of one.
pub(crate) fn clean(raw: &[u8]) -> Option<String> {
    if raw.len() > MOST_BYTES {
        return None;
    }
    let raw = std::str::from_utf8(raw).ok()?;
    let raw = raw.trim_start_matches('\u{feff}').trim();
    // An own entity can stand for much text, many times over.
    if raw.contains("<!ENTITY") {
        return None;
    }
    // No `<` can be within an element, so that each of these has one at most.
    let is_crowded = |part: &str| part.matches('=').count() > MOST_ATTRIBUTES;
    if raw.matches("xmlns").count() > MOST_NAMESPACES || raw.split('<').any(is_crowded) {
        return None;
    }
    let options = ParsingOptions {
        // Many drawing programs name the DTD of SVG. It is not fetched.
        allow_dtd: true,
        nodes_limit: MOST_NODES,
        ..ParsingOptions::default()
    };
    let document = Document::parse_with_options(raw, options).ok()?;
    let root = document.root_element();
    let space = root.tag_name().namespace();
    if root.tag_name().name() != "svg" || space.is_some_and(|space| space != SVG) {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    write(root, space, 0, &mut out)?;
    Some(out)
}

/// None if it goes too deep.
fn write(node: Node<'_, '_>, space: Option<&str>, depth: usize, out: &mut String) -> Option<()> {
    if depth > MOST_DEPTH {
        return None;
    }
    let name = node.tag_name().name();
    if node.tag_name().namespace() != space || !ELEMENTS.contains(&name) {
        return Some(());
    }
    if name == "style" {
        // What is between two texts goes, which makes one of them.
        let is_text = node.children().all(|child| child.is_text());
        let style: String = node.children().filter_map(|child| child.text()).collect();
        if !is_text || !is_safe_style(&style) {
            return Some(());
        }
    }
    out.push('<');
    out.push_str(name);
    if depth == 0 {
        attribute("xmlns", SVG, out);
    }
    // `has_attribute` would find the one of XLink too.
    let is_own = |given: roxmltree::Attribute<'_, '_>| given.namespace().is_none();
    let has_own_link = (node.attributes()).any(|given| given.name() == "href" && is_own(given));
    for given in node.attributes() {
        let (name, value) = (given.name(), given.value());
        match given.namespace() {
            None if name == "href" => local_link(value, out),
            None if is_safe_attribute(name) && is_safe_style(value) => {
                attribute(name, value, out);
            }
            Some(XLINK) if name == "href" && !has_own_link => {
                local_link(value, out);
            }
            Some(XML) if name == "space" => attribute("xml:space", value, out),
            _ => {}
        }
    }
    out.push('>');
    for child in node.children() {
        if child.is_element() {
            write(child, space, depth + 1, out)?;
        } else if child.is_text() {
            escape(child.text().unwrap_or_default(), out);
        }
    }
    out.push_str("</");
    out.push_str(name);
    out.push('>');
    Some(())
}

/// Only to a part of the picture itself.
fn local_link(value: &str, out: &mut String) {
    let value = value.trim();
    if value.starts_with('#') {
        attribute("href", value, out);
    }
}

fn is_safe_attribute(name: &str) -> bool {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
    let is_event = name
        .get(..2)
        .is_some_and(|begin| begin.eq_ignore_ascii_case("on"));
    !is_event && name.chars().all(is_plain)
}

/// Whether a style loads nothing: `url(#part)` may stay. With an escape or a
/// comment one could hide.
fn is_safe_style(style: &str) -> bool {
    let style = style.to_ascii_lowercase();
    let hides = [
        "\\",
        "@import",
        "image(",
        "image-set(",
        "src(",
        "expression(",
    ];
    let hides = hides.iter().any(|word| style.contains(word));
    let mut links = style.split("url(").skip(1);
    !hides
        && links.all(|link| {
            let link = link.trim_start().trim_start_matches(['"', '\'']);
            link.starts_with('#')
        })
}

fn attribute(name: &str, value: &str, out: &mut String) {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    escape(value, out);
    out.push('"');
}

pub(crate) fn escape(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // Whoever reads XML would refuse all of it for one of these.
            '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cleaned(inner: &str) -> String {
        let head = "xmlns=\"http://www.w3.org/2000/svg\" \
                    xmlns:x=\"http://www.w3.org/1999/xlink\"";
        let whole = clean(format!("<svg {head}>{inner}</svg>").as_bytes()).unwrap();
        let begin = "<svg xmlns=\"http://www.w3.org/2000/svg\">";
        let inner = whole.strip_prefix(begin).unwrap();
        inner.strip_suffix("</svg>").unwrap().to_owned()
    }

    #[test]
    fn what_could_run_or_load_is_left_out() {
        for (given, left) in [
            ("<script>alert(1)</script>", ""),
            ("<g><script>1</script></g>", "<g></g>"),
            (
                "<g OnLoad=\"x()\" onclick=\"y()\" id=\"a\"/>",
                "<g id=\"a\"></g>",
            ),
            ("<foreignObject><p>x</p></foreignObject>", ""),
            ("<image href=\"https://x.test/a.png\"/>", ""),
            ("<use href=\"#a\"/>", ""),
            ("<animate attributeName=\"href\" to=\"javascript:1\"/>", ""),
            (
                "<a href=\"javascript:1\"><path d=\"M0 0\"/></a>",
                "<a><path d=\"M0 0\"></path></a>",
            ),
            ("<a x:href=\"https://x.test\"/>", "<a></a>"),
            (
                "<linearGradient x:href=\"#a\"/>",
                "<linearGradient href=\"#a\"></linearGradient>",
            ),
            (
                "<linearGradient x:href=\"#a\" href=\"#b\"/>",
                "<linearGradient href=\"#b\"></linearGradient>",
            ),
            ("<rect fill=\"url(#a)\"/>", "<rect fill=\"url(#a)\"></rect>"),
            ("<rect fill=\"url( 'https://x.test' )\"/>", "<rect></rect>"),
            ("<rect style=\"fill:URL(//x.test)\"/>", "<rect></rect>"),
            ("<rect style=\"fill:u\\72l(//x.test)\"/>", "<rect></rect>"),
            ("<style>@import '//x.test';</style>", ""),
            ("<style>.a{fill:red}</style>", "<style>.a{fill:red}</style>"),
            ("<style>@im<!--z-->port '//x.test';</style>", ""),
            ("<style>.a{fill:u<!--z-->rl(//x.test)}</style>", ""),
            ("<style>@im<g>z</g>port '//x.test';</style>", ""),
            ("<style>@im<?z?>port '//x.test';</style>", ""),
            ("<p xmlns=\"http://www.w3.org/1999/xhtml\">x</p>", ""),
            (
                "<text>a &lt;b&gt; &amp; c</text>",
                "<text>a &lt;b&gt; &amp; c</text>",
            ),
            (
                "<title a=\"&quot;&lt;\"><![CDATA[<script>]]></title>",
                "<title a=\"&quot;&lt;\">&lt;script&gt;</title>",
            ),
            ("<!-- x --><?x y?>", ""),
        ] {
            assert_eq!(cleaned(given), left, "{given}");
        }
    }

    #[test]
    fn what_is_no_picture_is_refused() {
        let named = "<?xml version=\"1.0\"?><!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \
                     \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\"><svg/>";
        let empty = "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
        assert_eq!(clean(named.as_bytes()).as_deref(), Some(empty));
        let deep = format!(
            "<svg>{}{}</svg>",
            "<g>".repeat(MOST_DEPTH + 1),
            "</g>".repeat(MOST_DEPTH + 1)
        );
        let spaces = |many: usize| {
            let spaces = (0..many).map(|n| format!(" xmlns:a{n}=\"u\""));
            format!("<svg{}/>", spaces.collect::<String>())
        };
        let attributes = |many: usize| {
            let names = (0..many).map(|n| format!(" a{n}=\"\""));
            format!("<svg><g{}/></svg>", names.collect::<String>())
        };
        let long = |many: usize| format!("<svg>{}</svg>", " ".repeat(many - 11));
        for whole in [
            spaces(MOST_NAMESPACES),
            attributes(MOST_ATTRIBUTES),
            long(MOST_BYTES),
        ] {
            assert!(clean(whole.as_bytes()).is_some());
        }
        for raw in [
            "",
            "not a picture",
            "<html/>",
            "<svg",
            "<svg xmlns=\"http://www.w3.org/1999/xhtml\"/>",
            "<!DOCTYPE svg [<!ENTITY a \"b\">]><svg>&a;</svg>",
            &deep,
            &spaces(MOST_NAMESPACES + 1),
            &attributes(MOST_ATTRIBUTES + 1),
            &long(MOST_BYTES + 1),
        ] {
            assert_eq!(clean(raw.as_bytes()), None, "{raw:.99}");
        }
        assert_eq!(clean(&[0xff, 0xfe]), None);
    }
}
