//! Omnibox input resolution (URL vs web search) and autocomplete suggestion ranking.

use std::collections::HashSet;
use std::net::Ipv4Addr;

use crate::settings::Settings;
use crate::storage::{BookmarksStore, HistoryStore};

/// Percent-encodes UTF-8 `input` for safe inclusion in a URL query parameter.
pub fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for &byte in input.as_bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Resolves raw address-bar text into a navigable URL or a search URL via `settings`.
///
/// Returns `None` only when `input` is empty or whitespace.
pub fn resolve_input(input: &str, settings: &Settings) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if has_explicit_scheme(trimmed) {
        return Some(trimmed.to_owned());
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Some(settings.format_search_url(&percent_encode_query(trimmed)));
    }
    if let Some(scheme) = inferred_scheme(trimmed) {
        return Some(format!("{scheme}://{trimmed}"));
    }
    Some(settings.format_search_url(&percent_encode_query(trimmed)))
}

/// Returns whether `trimmed` already starts with a recognized URL scheme.
fn has_explicit_scheme(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "http://",
        "https://",
        "ftp://",
        "file:",
        "about:",
        "data:",
        "view-source:",
        "chrome://",
        "devtools://",
    ];
    PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
}

/// Returns `"http"` or `"https"` when `trimmed` looks like a host/URL without a scheme, else `None`.
fn inferred_scheme(trimmed: &str) -> Option<&'static str> {
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    // Strip optional userinfo@
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return None;
    }
    // Bracketed IPv6 literal, e.g. [::1] or [::1]:8080
    if let Some(rest) = host_port.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        let valid_port = tail.is_empty()
            || tail
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.parse::<u16>().is_ok());
        return (addr.contains(':') && valid_port).then_some("http");
    }
    let (host, has_port) = match host_port.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.parse::<u16>().is_ok() => (h, true),
        Some(_) => return None,
        None => (host_port, false),
    };
    if host.eq_ignore_ascii_case("localhost") {
        return Some("http");
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return Some("http");
    }
    if !host.contains('.') || host.starts_with('.') || host.ends_with('.') {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().any(|label| {
        label.is_empty()
            || label.starts_with('-')
            || label.ends_with('-')
            || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) {
        return None;
    }
    let tld = labels.last().copied().unwrap_or("");
    let local_tld = tld.eq_ignore_ascii_case("local") || tld.eq_ignore_ascii_case("localhost");
    if local_tld {
        return Some("http");
    }
    if (tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())) || has_port {
        return Some("https");
    }
    None
}

/// Kind of autocomplete suggestion displayed under the address bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    OpenTab,
    Bookmark,
    History,
    Url,
    Search,
}

impl SuggestionKind {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::OpenTab => "Open tab",
            Self::Bookmark => "Bookmark",
            Self::History => "History",
            Self::Url => "Open",
            Self::Search => "Search",
        }
    }
}

/// One row in the omnibox autocomplete dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub kind: SuggestionKind,
    pub title: String,
    pub url: String,
}

/// Builds ranked autocomplete suggestions from bookmarks, history, and the typed query.
pub fn suggest(
    input: &str,
    bookmarks: &BookmarksStore,
    history: &HistoryStore,
    settings: &Settings,
    limit: usize,
) -> Vec<Suggestion> {
    if limit == 0 {
        return Vec::new();
    }
    let trimmed = input.trim();
    let needle = trimmed.to_ascii_lowercase();
    let mut seen = HashSet::new();
    let mut scored: Vec<(u64, Suggestion)> = Vec::new();

    for bookmark in bookmarks.items() {
        let Some(score) = match_score(&needle, &bookmark.url, &bookmark.title, 100) else {
            continue;
        };
        if seen.insert(bookmark.url.clone()) {
            scored.push((
                score,
                Suggestion {
                    kind: SuggestionKind::Bookmark,
                    title: bookmark.title.clone(),
                    url: bookmark.url.clone(),
                },
            ));
        }
    }

    for (rank, entry) in history.items().iter().enumerate() {
        let recency_bonus = 60u64.saturating_sub(rank as u64);
        let visit_bonus = entry.visit_count.min(40);
        let Some(score) = match_score(&needle, &entry.url, &entry.title, recency_bonus + visit_bonus) else {
            continue;
        };
        if seen.insert(entry.url.clone()) {
            let title = if entry.title.is_empty() {
                entry.url.clone()
            } else {
                entry.title.clone()
            };
            scored.push((
                score,
                Suggestion {
                    kind: SuggestionKind::History,
                    title,
                    url: entry.url.clone(),
                },
            ));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0));

    let mut out = Vec::with_capacity(limit);
    if !trimmed.is_empty()
        && let Some(resolved) = resolve_input(trimmed, settings)
    {
        let looks_like_url = has_explicit_scheme(trimmed)
            || (!trimmed.chars().any(char::is_whitespace) && inferred_scheme(trimmed).is_some());
        let primary = if looks_like_url {
            Suggestion {
                kind: SuggestionKind::Url,
                title: trimmed.to_owned(),
                url: resolved,
            }
        } else {
            Suggestion {
                kind: SuggestionKind::Search,
                title: format!("Search {} for \"{trimmed}\"", settings.search_engine.label()),
                url: resolved,
            }
        };
        seen.insert(primary.url.clone());
        out.push(primary);
    }

    for (_, suggestion) in scored {
        if out.len() >= limit {
            break;
        }
        out.push(suggestion);
    }
    out
}

/// Merges server-provided `NOW_BROWSER_OMNIBOX_RESULT_MSG` suggestions (such as matching open tabs or server history)
/// into client-ranked suggestions without duplicating URLs.
pub fn merge_server_suggestions(
    mut local: Vec<Suggestion>,
    server: &[now_browser_pdu::NowBrowserOmniboxSuggestion],
    limit: usize,
) -> Vec<Suggestion> {
    use now_browser_pdu::NowBrowserOmniboxKind;

    let mut seen: HashSet<String> = local.iter().map(|s| s.url.clone()).collect();
    let mut open_tabs = Vec::new();
    let mut extras = Vec::new();
    for entry in server {
        if entry.navigate_text.is_empty() || !seen.insert(entry.navigate_text.clone()) {
            continue;
        }
        let kind = match entry.kind {
            NowBrowserOmniboxKind::OPEN_TAB => SuggestionKind::OpenTab,
            NowBrowserOmniboxKind::BOOKMARK => SuggestionKind::Bookmark,
            NowBrowserOmniboxKind::HISTORY => SuggestionKind::History,
            NowBrowserOmniboxKind::SEARCH => SuggestionKind::Search,
            _ => SuggestionKind::Url,
        };
        let title = if entry.description.is_empty() {
            entry.contents.clone()
        } else {
            entry.description.clone()
        };
        let suggestion = Suggestion {
            kind,
            title,
            url: entry.navigate_text.clone(),
        };
        if kind == SuggestionKind::OpenTab {
            open_tabs.push(suggestion);
        } else {
            extras.push(suggestion);
        }
    }
    // Insert open-tab matches directly after the primary typed URL/search entry (index 1) so switching tabs is easy.
    let insert_at = usize::from(!local.is_empty());
    for (offset, tab_suggestion) in open_tabs.into_iter().enumerate() {
        local.insert(insert_at + offset, tab_suggestion);
    }
    local.extend(extras);
    local.truncate(limit);
    local
}

fn match_score(needle: &str, url: &str, title: &str, bonus: u64) -> Option<u64> {
    if needle.is_empty() {
        return Some(10 + bonus);
    }
    let url_lower = url.to_ascii_lowercase();
    let host_stripped = url_lower
        .strip_prefix("https://")
        .or_else(|| url_lower.strip_prefix("http://"))
        .unwrap_or(&url_lower);
    let host_no_www = host_stripped.strip_prefix("www.").unwrap_or(host_stripped);
    let title_lower = title.to_ascii_lowercase();

    let base = if host_no_www.starts_with(needle) || host_stripped.starts_with(needle) {
        1000
    } else if title_lower.starts_with(needle) {
        800
    } else if host_stripped.contains(needle) {
        500
    } else if title_lower.contains(needle) {
        350
    } else {
        return None;
    };
    Some(base + bonus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SearchEngine;

    #[test]
    fn resolves_urls_localhost_ips_and_search_queries() {
        let settings = Settings {
            search_engine: SearchEngine::DuckDuckGo,
            ..Settings::default()
        };

        assert_eq!(resolve_input("   ", &settings), None);
        assert_eq!(
            resolve_input("https://example.com/a", &settings).as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(resolve_input("about:blank", &settings).as_deref(), Some("about:blank"));
        assert_eq!(
            resolve_input("example.com/docs", &settings).as_deref(),
            Some("https://example.com/docs")
        );
        assert_eq!(
            resolve_input("localhost:3000/api", &settings).as_deref(),
            Some("http://localhost:3000/api")
        );
        assert_eq!(
            resolve_input("127.0.0.1:8080", &settings).as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            resolve_input("[::1]:8000", &settings).as_deref(),
            Some("http://[::1]:8000")
        );
        assert_eq!(
            resolve_input("rust tokio async", &settings).as_deref(),
            Some("https://duckduckgo.com/?q=rust%20tokio%20async")
        );
        assert_eq!(
            resolve_input("weather", &settings).as_deref(),
            Some("https://duckduckgo.com/?q=weather")
        );
        assert_eq!(
            resolve_input("examlhttps://example.com", &settings).as_deref(),
            Some("https://duckduckgo.com/?q=examlhttps%3A%2F%2Fexample.com"),
            "typo before scheme should search rather than pass an unknown scheme"
        );
        assert_eq!(
            resolve_input("foo://bar", &settings).as_deref(),
            Some("https://duckduckgo.com/?q=foo%3A%2F%2Fbar")
        );
    }

    #[test]
    fn suggests_bookmarks_and_history_with_dedup() {
        let settings = Settings::default();
        let mut bookmarks = BookmarksStore::default();
        bookmarks.upsert("https://docs.rs/", "Docs.rs", "");
        let mut history = HistoryStore::default();
        history.record("https://docs.rs/", "Docs.rs");
        history.record("https://doc.rust-lang.org/", "The Rust Book");

        let results = suggest("doc", &bookmarks, &history, &settings, 6);
        assert_eq!(results[0].kind, SuggestionKind::Search);
        assert!(
            results
                .iter()
                .any(|s| s.kind == SuggestionKind::Bookmark && s.url == "https://docs.rs/")
        );
        assert!(
            results
                .iter()
                .any(|s| s.kind == SuggestionKind::History && s.url == "https://doc.rust-lang.org/")
        );
        assert_eq!(
            results.iter().filter(|s| s.url == "https://docs.rs/").count(),
            1,
            "duplicate bookmark+history URL should appear once"
        );
    }
}
