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

/// A type without what else is said about it.
pub(crate) fn essence(kind: &str) -> String {
    let kind = kind.split(';').next().unwrap_or_default();
    kind.trim().to_lowercase()
}

pub(crate) fn is_shown(kind: &str) -> bool {
    kind != SVG && (kind.starts_with("image/") || SHOWN.contains(&kind))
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
        assert!(is_shown("image/png") && !is_shown(SVG) && !is_shown("text/html"));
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
