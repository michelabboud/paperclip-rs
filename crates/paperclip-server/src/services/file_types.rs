//! Which files people and agents may upload, and which of them a browser may
//! show (TS `attachment-types.ts`).

pub(crate) const SVG: &str = "image/svg+xml";

/// Unless `PAPERCLIP_ALLOWED_ATTACHMENT_TYPES` says otherwise.
const ALLOWED: [&str; 34] = [
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/webp",
    "image/gif",
    "image/heic",
    "image/heif",
    "image/heic-sequence",
    "image/heif-sequence",
    "audio/mpeg",
    "audio/mp4",
    "audio/ogg",
    "audio/wav",
    "audio/webm",
    "application/pdf",
    "application/zip",
    "text/markdown",
    "text/plain",
    "application/json",
    "text/csv",
    "text/html",
    "application/msword",
    "application/vnd.ms-excel",
    "application/vnd.ms-powerpoint",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.oasis.opendocument.text",
    "application/vnd.oasis.opendocument.spreadsheet",
    "application/vnd.oasis.opendocument.presentation",
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "video/x-m4v",
];

/// Those that run nothing when a browser shows them.
const SHOWN: [&str; 9] = [
    "application/pdf",
    "text/plain",
    "text/markdown",
    "application/json",
    "text/csv",
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "video/x-m4v",
];

/// What programs say when they do not know a type.
const UNKNOWN: [&str; 3] = [
    "application/octet-stream",
    "binary/octet-stream",
    "application/x-binary",
];
const OFFICE: [(&str, &str); 9] = [
    (
        ".docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        ".xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        ".pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    (".doc", "application/msword"),
    (".xls", "application/vnd.ms-excel"),
    (".ppt", "application/vnd.ms-powerpoint"),
    (".odt", "application/vnd.oasis.opendocument.text"),
    (".ods", "application/vnd.oasis.opendocument.spreadsheet"),
    (".odp", "application/vnd.oasis.opendocument.presentation"),
];
const VIDEOS: [(&str, &str); 6] = [
    (".mp4", "video/mp4"),
    (".m4v", "video/mp4"),
    (".webm", "video/webm"),
    (".mov", "video/quicktime"),
    (".qt", "video/quicktime"),
    (".quicktime", "video/quicktime"),
];
const MARKDOWN: [&str; 4] = [
    "text/markdown",
    "text/x-markdown",
    "application/markdown",
    "application/x-markdown",
];

fn by_ending(name: &str, known: &[(&str, &'static str)]) -> Option<&'static str> {
    let name = name.trim().to_lowercase();
    let found = known.iter().find(|(ending, _)| name.ends_with(ending));
    found.map(|(_, kind)| *kind)
}

/// The type to keep of an uploaded file. An office document says its own when
/// the browser does not know it.
pub(crate) fn of_upload(kind: &str, name: Option<&str>) -> String {
    let kind = if kind.is_empty() { UNKNOWN[0] } else { kind };
    let office = UNKNOWN.contains(&kind).then_some(name).flatten();
    let office = office.and_then(|name| by_ending(name, &OFFICE));
    office.unwrap_or(kind).to_owned()
}

/// The type to give a browser for a file that was kept with this one.
pub(crate) fn to_show(kind: &str, name: &str) -> String {
    let kind = essence(kind);
    let is_unknown = kind.is_empty() || UNKNOWN.contains(&kind.as_str());
    let lower = name.to_lowercase();
    let is_named_so = lower.ends_with(".md") || lower.ends_with(".markdown");
    let video = by_ending(name, &VIDEOS).filter(|_| is_unknown);
    let shown = video.map_or(kind.clone(), str::to_owned);
    if MARKDOWN.contains(&kind.as_str()) || (is_named_so && (is_unknown || kind == "text/plain")) {
        // Or letters outside of ASCII come out wrong.
        return format!("{shown}; charset=utf-8");
    }
    shown
}

/// The patterns of a setting: types, and beginnings as `image/*`.
pub(crate) fn allowed_types(said: Option<&str>) -> Vec<String> {
    let said = said.unwrap_or_default().split(',');
    let said = said.map(|one| one.trim().to_lowercase());
    let said: Vec<_> = said.filter(|one| !one.is_empty()).collect();
    if said.is_empty() {
        return ALLOWED.map(str::to_owned).to_vec();
    }
    said
}

pub(crate) fn is_among(kind: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| match pattern.strip_suffix('*') {
            Some("") => true,
            Some(begin) if begin.ends_with(['/', '.']) => kind.starts_with(begin),
            _ => kind == pattern,
        })
}

/// Whether this is one type, as `image/png`. A browser reads a list of types as
/// the last of them.
fn is_one(kind: &str) -> bool {
    let is_part = |part: &str| {
        let is_sign = |sign: u8| sign.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&sign);
        !part.is_empty() && part.bytes().all(is_sign)
    };
    kind.split_once('/')
        .is_some_and(|(first, second)| is_part(first) && is_part(second))
}

/// A type without what else is said about it. Empty when it is none.
pub(crate) fn essence(kind: &str) -> String {
    let kind = kind.split(';').next().unwrap_or_default().trim();
    match is_one(kind) {
        true => kind.to_lowercase(),
        false => String::new(),
    }
}

pub(crate) fn is_shown(kind: &str) -> bool {
    is_one(kind) && kind != SVG && (kind.starts_with("image/") || SHOWN.contains(&kind))
}

/// `10 MB`, as people read it.
pub(crate) fn size(bytes: u64) -> String {
    let (mut value, mut unit) = (bytes as f64 / 1024.0, "KB");
    if bytes < 1024 {
        return format!("{bytes} byte{}", if bytes == 1 { "" } else { "s" });
    }
    for larger in ["MB", "GB"] {
        if value >= 1024.0 {
            (value, unit) = (value / 1024.0, larger);
        }
    }
    let value = format!("{value:.1}");
    format!("{} {unit}", value.strip_suffix(".0").unwrap_or(&value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_are_allowed_by_pattern() {
        let usual = allowed_types(Some(" , "));
        assert!(is_among("image/png", &usual) && !is_among(SVG, &usual));
        let own = allowed_types(Some("Image/*, application/vnd.x.*,a/b"));
        for (kind, is_allowed) in [
            ("image/tiff", true),
            ("application/vnd.x.y", true),
            ("application/vnd.xy", false),
            ("a/b", true),
            ("a/bc", false),
        ] {
            assert_eq!(is_among(kind, &own), is_allowed, "{kind}");
        }
        assert!(is_among("x/y", &allowed_types(Some("*"))));
        assert_eq!(essence("Text/Plain; charset=utf-8"), "text/plain");
        for wrong in [
            "",
            "image",
            "image/",
            "image/x,text/html",
            "image/x text/html",
            "a/b/c",
        ] {
            assert!(essence(wrong).is_empty() && !is_shown(wrong), "{wrong}");
        }
        assert!(is_shown("image/png") && !is_shown(SVG) && !is_shown("text/html"));
    }

    #[test]
    fn a_name_tells_what_a_browser_does_not() {
        let unknown = "application/octet-stream";
        assert_eq!(of_upload("", Some("a")), unknown);
        assert_eq!(of_upload(unknown, Some("A.DOC")), "application/msword");
        assert_eq!(of_upload("text/plain", Some("a.doc")), "text/plain");
        assert_eq!(of_upload(unknown, None), unknown);
        for (kind, name, shown) in [
            (unknown, "a.MOV", "video/quicktime"),
            ("image/png", "a.mov", "image/png"),
            ("text/plain", "a.md", "text/plain; charset=utf-8"),
            ("Text/Markdown", "a", "text/markdown; charset=utf-8"),
            ("text/html", "a.md", "text/html"),
        ] {
            assert_eq!(to_show(kind, name), shown);
        }
    }

    #[test]
    fn sizes_are_readable() {
        for (bytes, shown) in [
            (1, "1 byte"),
            (900, "900 bytes"),
            (1536, "1.5 KB"),
            (10 << 20, "10 MB"),
            (3 << 30, "3 GB"),
            (5 << 40, "5120 GB"),
        ] {
            assert_eq!(size(bytes), shown);
        }
    }
}
