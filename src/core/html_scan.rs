//! Finds the tags and attributes of an HTML document along with their positions, so that a single
//! value can be replaced without touching anything else.

use std::ops::Range;

pub struct Tag {
    /// In lower case.
    pub name: String,
    pub attributes: Vec<Attribute>,
    /// The whole start tag.
    pub span: Range<usize>,
    /// What `<script>`, `<style>` and other elements without markup inside contain.
    pub text: Range<usize>,
}

pub struct Attribute {
    /// In lower case.
    pub name: String,
    /// The value without its quotes.
    pub value: Range<usize>,
}

impl Tag {
    /// Returns the value of an attribute, or an empty string if it is missing.
    pub fn get<'a>(&self, html: &'a str, name: &str) -> &'a str {
        self.attributes
            .iter()
            .find(|a| a.name == name)
            .map_or("", |a| html[a.value.clone()].trim())
    }
}

const ELEMENTS_WITHOUT_MARKUP: [&str; 4] = ["script", "style", "textarea", "title"];

/// Returns all start tags in document order.
pub fn scan(html: &str) -> Vec<Tag> {
    let bytes = html.as_bytes();
    let mut tags = Vec::new();
    let mut at = 0;
    while let Some(open) = find(bytes, at, b"<") {
        let rest = &bytes[open + 1..];
        if rest.starts_with(b"!--") {
            at = find(bytes, open + 4, b"-->").map_or(bytes.len(), |end| end + 3);
        } else if matches!(rest.first(), Some(b'!' | b'?' | b'/')) {
            at = find(bytes, open + 1, b">").map_or(bytes.len(), |end| end + 1);
        } else if rest.first().is_some_and(u8::is_ascii_alphabetic) {
            let mut tag = scan_tag(html, open);
            at = tag.span.end;
            if ELEMENTS_WITHOUT_MARKUP.contains(&tag.name.as_str()) {
                at = find_end_tag(bytes, at, &tag.name);
                tag.text = tag.span.end..at;
            }
            tags.push(tag);
        } else {
            at = open + 1;
        }
    }
    tags
}

fn scan_tag(html: &str, open: usize) -> Tag {
    let bytes = html.as_bytes();
    let until = |from: usize, stop: &dyn Fn(u8) -> bool| {
        bytes[from..]
            .iter()
            .position(|&b| stop(b))
            .map_or(bytes.len(), |i| from + i)
    };
    let ends_name = |b: u8| b.is_ascii_whitespace() || matches!(b, b'/' | b'>');

    let mut at = until(open + 1, &ends_name);
    let name = html[open + 1..at].to_ascii_lowercase();
    let mut attributes = Vec::new();
    loop {
        at = until(at, &|b| !b.is_ascii_whitespace() && b != b'/');
        if at >= bytes.len() || bytes[at] == b'>' {
            break;
        }
        // A stray `=` in front counts as part of the name.
        let end = until(at + 1, &|b| ends_name(b) || b == b'=');
        let name = html.get(at..end).unwrap_or("").to_ascii_lowercase();
        at = until(end, &|b| !b.is_ascii_whitespace());
        let mut value = end..end;
        if bytes.get(at) == Some(&b'=') {
            at = until(at + 1, &|b| !b.is_ascii_whitespace());
            match bytes.get(at) {
                Some(&quote @ (b'"' | b'\'')) => {
                    value = at + 1..until(at + 1, &|b| b == quote);
                    at = (value.end + 1).min(bytes.len());
                }
                _ => {
                    value = at..until(at, &|b| b.is_ascii_whitespace() || b == b'>');
                    at = value.end;
                }
            }
        }
        attributes.push(Attribute { name, value });
    }
    let end = (at + 1).min(bytes.len());
    Tag {
        name,
        attributes,
        span: open..end,
        text: end..end,
    }
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|i| from + i)
}

fn find_end_tag(bytes: &[u8], from: usize, name: &str) -> usize {
    let mut at = from;
    while let Some(open) = find(bytes, at, b"</") {
        let after = open + 2 + name.len();
        let is_end = bytes
            .get(open + 2..after)
            .is_some_and(|found| found.eq_ignore_ascii_case(name.as_bytes()))
            && !bytes.get(after).is_some_and(u8::is_ascii_alphanumeric);
        if is_end {
            return open;
        }
        at = open + 2;
    }
    bytes.len()
}

/// Returns the positions of the URLs in a `srcset`.
pub fn srcset_urls(srcset: &str) -> Vec<Range<usize>> {
    let bytes = srcset.as_bytes();
    let mut urls = Vec::new();
    let mut at = 0;
    loop {
        while bytes
            .get(at)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b',')
        {
            at += 1;
        }
        if at >= bytes.len() {
            return urls;
        }
        let start = at;
        while bytes.get(at).is_some_and(|b| !b.is_ascii_whitespace()) {
            at += 1;
        }
        let url = srcset[start..at].trim_end_matches(',');
        urls.push(start..start + url.len());
        if url.len() == at - start {
            // A descriptor such as `2x` may follow.
            while bytes.get(at).is_some_and(|b| *b != b',') {
                at += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(html: &str) -> Vec<String> {
        scan(html)
            .iter()
            .map(|tag| {
                let attributes: Vec<String> = tag
                    .attributes
                    .iter()
                    .map(|a| format!("{}={}", a.name, &html[a.value.clone()]))
                    .collect();
                let text = &html[tag.text.clone()];
                format!("{}[{}]{text}", tag.name, attributes.join("|"))
            })
            .collect()
    }

    #[test]
    fn finds_tags_and_attributes_in_any_notation() {
        assert_eq!(
            describe(
                "<!doctype html><!-- <img src=no> --><IMG SRC = 'a b.png' alt><a href=x.html>1 < 2</a>\
                 <br/><input value=\"a > b\" disabled><p title=\"<b x='1'>\">é</p>"
            ),
            [
                "img[src=a b.png|alt=]",
                "a[href=x.html]",
                "br[]",
                "input[value=a > b|disabled=]",
                "p[title=<b x='1'>]",
            ]
        );
    }

    #[test]
    fn scripts_and_styles_are_text() {
        assert_eq!(
            describe(
                "<script type=module>if (a<b) s = '<img src=\"x\">';</SCRIPT >\
                 <style>a{}</style><title><b></title><i>"
            ),
            [
                "script[type=module]if (a<b) s = '<img src=\"x\">';",
                "style[]a{}",
                "title[]<b>",
                "i[]",
            ]
        );
    }

    #[test]
    fn broken_markup_ends_at_the_end() {
        for html in [
            "<",
            "<a",
            "<a href",
            "<a href=",
            "<a href=\"x",
            "<!--",
            "<script>x",
            "</",
            "<é>",
        ] {
            for tag in scan(html) {
                assert!(tag.span.end <= html.len() && tag.text.end <= html.len());
            }
        }
    }

    #[test]
    fn finds_the_urls_of_a_srcset() {
        let urls = |srcset: &str| -> Vec<String> {
            srcset_urls(srcset)
                .into_iter()
                .map(|url| srcset[url].to_string())
                .collect()
        };
        assert_eq!(
            urls("a.png, b,c.png 2x,/d.png 300w"),
            ["a.png", "b,c.png", "/d.png"]
        );
        assert_eq!(
            urls(" data:image/png;base64,AA== 1x , e.png"),
            ["data:image/png;base64,AA==", "e.png"]
        );
        assert!(urls(" , ").is_empty());
    }
}
