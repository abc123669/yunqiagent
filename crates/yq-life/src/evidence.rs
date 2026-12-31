//! Bounded, unverified observations from fetched material, not memory facts.

use std::collections::HashSet;

use crate::{explore::FetchedPage, types::Finding};

const MAX_EXCERPT_CHARS: usize = 180;

pub(crate) fn from_pages(pages: &[FetchedPage], query: &str) -> Vec<Finding> {
    let words: HashSet<_> = yq_memory::search::bigrams(query).into_iter().collect();
    let mut seen = HashSet::new();
    pages
        .iter()
        .filter_map(|page| {
            let mut url = url::Url::parse(&page.final_url).ok()?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return None;
            }
            // Never replay URL query parameters or fragments from a recorded observation.
            url.set_query(None);
            url.set_fragment(None);
            let source_url = url.to_string();
            let excerpt = best_excerpt(&page.body, &words)?;
            if !seen.insert((source_url.clone(), excerpt.clone())) {
                return None;
            }
            Some(Finding {
                finding: excerpt,
                source_url,
                confidence: 0.0,
                at: page.fetched_at,
                observed_from_fetch: true,
            })
        })
        .take(3)
        .collect()
}

fn best_excerpt(body: &str, words: &HashSet<String>) -> Option<String> {
    let mut best = None;
    let mut best_matches = 0;
    let mut consider = |text: &str| {
        let excerpt = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let excerpt: String = excerpt.chars().take(MAX_EXCERPT_CHARS).collect();
        if excerpt.chars().count() < 24 {
            return;
        }
        let matches = yq_memory::search::bigrams(&excerpt)
            .into_iter()
            .filter(|word| words.contains(word))
            .collect::<HashSet<_>>()
            .len();
        if best.is_none() || matches > best_matches {
            best = Some(excerpt);
            best_matches = matches;
        }
    };
    if !body.trim_start().starts_with('<') {
        body.lines().take(64).for_each(&mut consider);
        return best;
    }

    // Conservative HTML extraction. Keep only actual paragraph/list text;
    // exclude head, scripts, styles, templates and comments.
    let mut rest = body;
    let mut hidden: Option<&str> = None;
    let mut paragraph = String::new();
    let mut collecting = false;
    let mut count = 0;
    while let Some((text, tags)) = rest.split_once('<') {
        if collecting && hidden.is_none() {
            paragraph.push_str(text);
        }
        if let Some(comment) = tags.strip_prefix("!--") {
            let Some((_, tail)) = comment.split_once("-->") else {
                break;
            };
            rest = tail;
            continue;
        }
        let Some((tag, tail)) = tags.split_once('>') else {
            break;
        };
        rest = tail;
        let tag = tag.trim();
        let end = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_ascii_whitespace() || c == '/')
            .next()
            .unwrap_or_default();
        if let Some(skip) = hidden {
            if end && name.eq_ignore_ascii_case(skip) {
                hidden = None;
            }
            continue;
        }
        if !end
            && let Some(skip) = ["head", "script", "style", "template", "noscript", "iframe"]
                .into_iter()
                .find(|skip| name.eq_ignore_ascii_case(skip))
        {
            hidden = Some(skip);
            continue;
        }
        if name.eq_ignore_ascii_case("p") || name.eq_ignore_ascii_case("li") {
            if collecting && !paragraph.is_empty() {
                consider(&paragraph);
                count += 1;
                if count == 64 {
                    break;
                }
            }
            paragraph.clear();
            collecting = !end;
        } else if collecting && name.eq_ignore_ascii_case("br") {
            paragraph.push(' ');
        }
    }
    // An unfinished tag/body is not a complete paragraph.
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn same_title_distinct_body_becomes_distinct_observation() {
        let page = |value| FetchedPage {
            url: "https://example.com/conditions?private=hidden".into(),
            final_url: "https://example.com/conditions?private=hidden".into(),
            status: 200,
            title: "Conditions".into(),
            wrapped_body: String::new(),
            body: format!(
                "<head><title>Conditions</title></head><body>                 <script>let hidden='<p>Dew point fixture hidden script.</p>';</script>                 <p>Unrelated text that should not win.</p>                 <p>Fixture dew point is {value} degrees.</p></body>"
            ),
            fetched_at: Utc::now(),
            raw_bytes: 0,
        };
        let a = from_pages(&[page("17")], "dew point");
        let b = from_pages(&[page("29")], "dew point");
        assert_eq!(a[0].finding, "Fixture dew point is 17 degrees.");
        assert_eq!(b[0].finding, "Fixture dew point is 29 degrees.");
        assert_eq!(a[0].source_url, "https://example.com/conditions");
        assert_eq!(a[0].confidence, 0.0);
    }
}
