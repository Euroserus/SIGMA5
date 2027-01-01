//! Quick web search: the "Search Google for …" row. Pure parsing lives here so it can be tested.

use super::{Action, Icon, Item};

/// The row's key.
pub const KEY: &str = "web:search";

/// A parsed web search.
#[derive(Debug, PartialEq, Eq)]
pub struct WebSearch {
    /// The text to search for (trimmed, original case).
    pub text: String,
    /// The query began with "g ": the row goes first and is selected.
    pub explicit: bool,
}

/// Reads the raw query. `g <text>` (any case) searches just `<text>`; otherwise the whole query.
pub fn parse(raw: &str) -> Option<WebSearch> {
    let t = raw.trim();
    let mut chars = t.chars();
    if matches!(chars.next(), Some('g' | 'G')) && chars.next().is_some_and(char::is_whitespace) {
        let rest = chars.as_str().trim();
        if !rest.is_empty() {
            return Some(WebSearch { text: rest.to_string(), explicit: true });
        }
    }
    (!t.is_empty()).then(|| WebSearch { text: t.to_string(), explicit: false })
}

pub fn url(text: &str) -> String {
    format!("https://www.google.com/search?q={}", crate::util::url_encode(text))
}

pub fn item(text: &str) -> Item {
    Item {
        key: KEY.into(),
        title: format!("Search Google for “{text}”"),
        subtitle: String::new(),
        accessory: "Web".into(),
        icon: Icon::Glyph('\u{E774}'),
        action: Action::Web(url(text)),
        score: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<(String, bool)> {
        parse(s).map(|w| (w.text, w.explicit))
    }

    #[test]
    fn plain() {
        assert_eq!(p("beam deflection"), Some(("beam deflection".into(), false)));
        assert_eq!(p("  Hello  "), Some(("Hello".into(), false)));
        assert_eq!(p("gold price"), Some(("gold price".into(), false)));
        assert_eq!(p(""), None);
        assert_eq!(p("   "), None);
    }

    #[test]
    fn g_prefix() {
        assert_eq!(p("g beam deflection"), Some(("beam deflection".into(), true)));
        assert_eq!(p("G Beam Deflection"), Some(("Beam Deflection".into(), true)));
        assert_eq!(p("  g   spaced  out  "), Some(("spaced  out".into(), true)));
        assert_eq!(p("g\tTab"), Some(("Tab".into(), true)));
        assert_eq!(p("g 5 kg"), Some(("5 kg".into(), true)));
    }

    #[test]
    fn g_alone() {
        assert_eq!(p("g"), Some(("g".into(), false)));
        assert_eq!(p("g "), Some(("g".into(), false)));
        assert_eq!(p("G   "), Some(("G".into(), false)));
    }

    #[test]
    fn urls() {
        assert_eq!(url("a b"), "https://www.google.com/search?q=a%20b");
        assert_eq!(url("C++ & R#"), "https://www.google.com/search?q=C%2B%2B%20%26%20R%23");
        assert_eq!(url("100%"), "https://www.google.com/search?q=100%25");
        assert_eq!(url("café Ω"), "https://www.google.com/search?q=caf%C3%A9%20%CE%A9");
        assert_eq!(url("a-b_c.d~e"), "https://www.google.com/search?q=a-b_c.d~e");
    }

    #[test]
    fn item_uses_original_text() {
        let it = item("Über Beam");
        assert_eq!(it.title, "Search Google for “Über Beam”");
        assert!(matches!(&it.action, Action::Web(u) if u.ends_with("q=%C3%9Cber%20Beam")));
    }
}
