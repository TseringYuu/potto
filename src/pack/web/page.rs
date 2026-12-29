//! Points what pages, scripts and stylesheets refer to at the files of a static site. Compiled
//! scripts have another extension there, and as the site can be hosted below any path, paths from
//! the root become relative.

use crate::core::html_scan::{self, Tag};
use crate::core::import_scan::{barrel::css_url_spans, extract_all_js_specifiers};
use anyhow::{bail, Result};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;

/// What cannot be in the path of a URL as it is, or would end a string or `url()` around it.
const RESERVED_IN_PATH: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'\\')
    .add(b'`');

/// What the desktop host tries for a script without extension, in this order.
const SCRIPT_EXTENSIONS: [&str; 6] = ["tsx", "ts", "jsx", "js", "mts", "mjs"];

/// Knows which path the files of the app have in the site.
#[derive(Default)]
pub struct Site {
    targets: BTreeMap<String, String>,
    sources: BTreeMap<String, String>,
}

impl Site {
    pub fn add(&mut self, source: &str, target: &str) -> Result<()> {
        if let Some(other) = self.sources.insert(target.into(), source.into()) {
            bail!("{other} and {source} would both become {target} in the web export; rename one of them");
        }
        self.targets.insert(source.into(), target.into());
        Ok(())
    }

    pub fn contains(&self, target: &str) -> bool {
        self.sources.contains_key(target)
    }

    pub fn paths(&self) -> impl ExactSizeIterator<Item = &str> {
        self.sources.keys().map(String::as_str)
    }

    pub fn renamed(&self) -> usize {
        self.targets.iter().filter(|(from, to)| from != to).count()
    }

    fn locate(&self, source: &str, is_script: bool) -> Option<&str> {
        let get = |path: &str| self.targets.get(path).map(String::as_str);
        let with_extension = |stem: &str| {
            SCRIPT_EXTENSIONS
                .iter()
                .find_map(|ext| get(&format!("{stem}.{ext}")))
        };
        get(source).or_else(|| {
            if !is_script {
                return None;
            }
            with_extension(source).or_else(|| {
                let index = format!("{source}/index");
                with_extension(index.trim_start_matches('/'))
            })
        })
    }

    /// Returns what a URL has to become, or `None` if it can stay the way it is. Relative URLs
    /// start from `directory`.
    fn relocate(&self, url: &str, directory: &str, is_script: bool) -> Option<String> {
        let (path, rest) = split_local_url(url)?;
        let resolved = Resolved::new(directory, &decode(path));
        let target = match self.locate(&resolved.path, is_script) {
            Some(target) if target != resolved.path => target.to_string(),
            _ if !path.starts_with('/') && !resolved.left_the_app => return None,
            _ if resolved.is_directory && !resolved.path.is_empty() => resolved.path + "/",
            _ => resolved.path,
        };
        Some(relative_url(directory, &target) + rest)
    }

    /// Like `relocate` for a URL in a script that starts from the page running it. That can be any
    /// page, so only the name of the file changes.
    fn rename(&self, url: &str) -> Option<String> {
        let (path, rest) = split_local_url(url)?;
        let from_root = Resolved::new("", &decode(path)).path;
        let target = match self.locate(&from_root, false) {
            Some(target) => target.to_string(),
            None => super::rewrite_script_ext(&from_root),
        };
        if target == from_root {
            return None;
        }
        let name = target.rsplit('/').next().unwrap_or_default();
        let url = relative_url("", name);
        Some(format!("{}/{}{rest}", directory_of(path), &url[2..]))
    }
}

/// Splits the query and fragment off a URL. Returns `None` if the URL leads out of the app, to the
/// same page, or is yet to be filled in.
fn split_local_url(url: &str) -> Option<(&str, &str)> {
    let url = url.trim();
    let has_scheme = url.split_once(':').is_some_and(|(scheme, _)| {
        !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let is_template = url.contains("{{") || url.contains("${");
    let (path, rest) = url.split_at(url.find(['?', '#']).unwrap_or(url.len()));
    if path.is_empty() || path.starts_with("//") || has_scheme || is_template {
        None
    } else {
        Some((path, rest))
    }
}

fn decode(path: &str) -> Cow<'_, str> {
    percent_decode_str(path).decode_utf8_lossy()
}

struct Resolved {
    /// From the root of the app, without a slash at either end.
    path: String,
    is_directory: bool,
    /// Browsers stop at the root of the server, but the app may be further down.
    left_the_app: bool,
}

impl Resolved {
    fn new(directory: &str, path: &str) -> Self {
        let mut segments: Vec<&str> = Vec::new();
        if !path.starts_with('/') {
            segments.extend(directory.split('/').filter(|s| !s.is_empty()));
        }
        let mut is_directory = false;
        let mut left_the_app = false;
        for segment in path.split('/') {
            is_directory = matches!(segment, "" | "." | "..");
            match segment {
                "" | "." => {}
                ".." => left_the_app |= segments.pop().is_none(),
                name => segments.push(name),
            }
        }
        Self {
            path: segments.join("/"),
            is_directory,
            left_the_app,
        }
    }
}

pub fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// Returns the URL of a path in the site for something that is in `directory`.
pub fn relative_url(directory: &str, path: &str) -> String {
    let from: Vec<&str> = directory.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = path.split('/').collect();
    let shared = from
        .iter()
        .zip(&to[..to.len() - 1])
        .take_while(|(a, b)| a == b)
        .count();
    let up = match from.len() - shared {
        0 => "./".to_string(),
        levels => "../".repeat(levels),
    };
    let down = to[shared..].join("/");
    up + &utf8_percent_encode(&down, RESERVED_IN_PATH).to_string()
}

type Edits = Vec<(Range<usize>, String)>;

fn apply(text: &str, mut edits: Edits) -> String {
    edits.sort_by_key(|(span, _)| span.start);
    let mut out = String::with_capacity(text.len() + 64);
    let mut at = 0;
    for (span, replacement) in edits {
        if span.start >= at {
            out.push_str(&text[at..span.start]);
            out.push_str(&replacement);
            at = span.end;
        }
    }
    out.push_str(&text[at..]);
    out
}

/// Whether this is a page of its own, rather than a piece that a page loads and inserts.
pub fn is_document(html: &str) -> bool {
    let start = html.trim_start().get(..9).unwrap_or("");
    start.eq_ignore_ascii_case("<!doctype")
        || html_scan::scan(html)
            .iter()
            .any(|tag| matches!(tag.name.as_str(), "html" | "head" | "body"))
}

/// Goes through the tags of a page, along with the directory that their relative URLs start from.
/// Stops at a `<base>` that leads elsewhere, as everything behind it does too.
fn for_each_tag(html: &str, page: &str, mut visit: impl FnMut(&Tag, &str)) {
    let mut directory = directory_of(page).to_string();
    let mut has_base = false;
    for tag in html_scan::scan(html) {
        let mut base = "";
        if tag.name == "base" && !has_base {
            base = tag.get(html, "href");
            if !base.is_empty() && split_local_url(base).is_none() {
                return;
            }
        }
        visit(&tag, &directory);
        if let Some((path, _)) = split_local_url(base) {
            has_base = true;
            let resolved = Resolved::new(&directory, &decode(path));
            directory = if resolved.is_directory {
                resolved.path
            } else {
                directory_of(&resolved.path).to_string()
            };
        }
    }
}

pub fn relocate_page(html: &str, page: &str, site: &Site) -> String {
    let mut edits = Edits::new();
    for_each_tag(html, page, |tag, directory| {
        for attribute in &tag.attributes {
            let start = attribute.value.start;
            let value = &html[attribute.value.clone()];
            for url in urls_in_attribute(tag, &attribute.name, value) {
                let is_script = tag.name == "script";
                if let Some(new) = site.relocate(&value[url.clone()], directory, is_script) {
                    edits.push((start + url.start..start + url.end, new));
                }
            }
        }
        let text = &html[tag.text.clone()];
        let new = match Text::of(tag, html) {
            Text::Script => relocate_script(text, directory, site),
            Text::ImportMap => relocate_import_map(text, directory, site),
            Text::Style => relocate_css(text, directory, site, &BTreeMap::new()),
            Text::Other => return,
        };
        if new != text {
            edits.push((tag.text.clone(), new));
        }
    });
    apply(html, edits)
}

fn urls_in_attribute(tag: &Tag, attribute: &str, value: &str) -> Vec<Range<usize>> {
    match (tag.name.as_str(), attribute) {
        (_, "src" | "href" | "xlink:href" | "poster") | ("object", "data") => {
            std::iter::once(0..value.len()).collect()
        }
        (_, "srcset" | "imagesrcset") => html_scan::srcset_urls(value),
        // Quotes may be written as `&quot;` here.
        (_, "style") if !value.contains('&') => css_url_spans(value)
            .into_iter()
            .map(|(start, end, _)| start..end)
            .collect(),
        _ => Vec::new(),
    }
}

enum Text {
    Script,
    ImportMap,
    Style,
    Other,
}

impl Text {
    fn of(tag: &Tag, html: &str) -> Self {
        match tag.name.as_str() {
            "style" => Self::Style,
            "script" => match tag.get(html, "type").to_ascii_lowercase().as_str() {
                "importmap" => Self::ImportMap,
                "" | "module" | "text/javascript" | "application/javascript" => Self::Script,
                _ => Self::Other,
            },
            _ => Self::Other,
        }
    }
}

/// Whether a module specifier is a URL without a host, and not the name of a package.
fn is_path(specifier: &str) -> bool {
    ["/", "./", "../"].iter().any(|p| specifier.starts_with(p))
}

fn relocate_import_map(json: &str, directory: &str, site: &Site) -> String {
    let relocate = |url: &str, is_script| {
        is_path(url)
            .then(|| site.relocate(url, directory, is_script))
            .flatten()
            .unwrap_or_else(|| url.to_string())
    };
    let relocate_all = |imports: &Map<String, Value>| -> Map<String, Value> {
        imports
            .iter()
            .map(|(specifier, address)| {
                let address = match address.as_str() {
                    Some(url) => Value::String(relocate(url, true)),
                    None => address.clone(),
                };
                (relocate(specifier, false), address)
            })
            .collect()
    };
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(json) else {
        return json.to_string();
    };
    if let Some(Value::Object(imports)) = map.get_mut("imports") {
        *imports = relocate_all(imports);
    }
    if let Some(Value::Object(scopes)) = map.get_mut("scopes") {
        *scopes = scopes
            .iter()
            .map(|(scope, imports)| {
                let imports = match imports.as_object() {
                    Some(imports) => Value::Object(relocate_all(imports)),
                    None => imports.clone(),
                };
                (relocate(scope, false), imports)
            })
            .collect();
    }
    serde_json::to_string(&map).unwrap_or_else(|_| json.to_string())
}

/// Points the imports and workers of a script at their files. Leaves requests to the CSS loader to
/// `materialize_css_imports`.
pub fn relocate_script(js: &str, directory: &str, site: &Site) -> String {
    let mut edits = Edits::new();
    let mut replace = |start: usize, end: usize, old: &str, new: Option<String>| {
        let inside_quotes = start + 1..end.saturating_sub(1);
        // They differ if the literal contains escape sequences.
        if js.get(inside_quotes.clone()) == Some(old) {
            edits.extend(new.map(|new| (inside_quotes, new)));
        }
    };
    for (start, end, specifier) in extract_all_js_specifiers(js) {
        if is_path(&specifier) && !specifier.starts_with("/__potto__/css?") {
            let new = site.relocate(&specifier, directory, true);
            replace(start, end, &specifier, new);
        }
    }
    for url in script_urls(js) {
        let new = if url.is_relative_to_script {
            site.relocate(&url.value, directory, url.is_worker)
        } else {
            site.rename(&url.value)
        };
        replace(url.start, url.end, &url.value, new);
    }
    apply(js, edits)
}

struct ScriptUrl {
    start: usize,
    end: usize,
    value: String,
    is_relative_to_script: bool,
    is_worker: bool,
}

/// Finds `new URL("./logo.png", import.meta.url)`, `new Worker("./worker.ts")` and both combined.
fn script_urls(js: &str) -> Vec<ScriptUrl> {
    use oxc_allocator::Allocator;
    use oxc_ast::ast::{Argument, Expression, NewExpression};
    use oxc_ast_visit::Visit;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn class_of<'a>(expr: &NewExpression<'a>) -> &'a str {
        match &expr.callee {
            Expression::Identifier(id) => id.name.as_str(),
            _ => "",
        }
    }

    struct Finder(Vec<ScriptUrl>);
    impl Finder {
        fn add(&mut self, expr: &NewExpression, is_worker: bool) {
            let class = class_of(expr);
            let Some(Argument::StringLiteral(url)) = expr.arguments.first() else {
                return;
            };
            if !matches!(class, "URL" | "Worker" | "SharedWorker") || !is_path(&url.value) {
                return;
            }
            let is_import_meta_url = |argument: &Argument| {
                matches!(argument, Argument::StaticMemberExpression(member)
                    if member.property.name == "url"
                        && matches!(member.object, Expression::MetaProperty(_)))
            };
            self.0.push(ScriptUrl {
                start: url.span.start as usize,
                end: url.span.end as usize,
                value: url.value.to_string(),
                is_relative_to_script: class == "URL"
                    && expr.arguments.get(1).is_some_and(is_import_meta_url),
                is_worker,
            });
        }
    }
    impl<'a> Visit<'a> for Finder {
        fn visit_new_expression(&mut self, expr: &NewExpression<'a>) {
            if let ("Worker" | "SharedWorker", Some(Argument::NewExpression(url))) =
                (class_of(expr), expr.arguments.first())
            {
                // Goes before what is found on the way down, and so has priority.
                self.add(url, true);
            }
            self.add(expr, false);
            oxc_ast_visit::walk::walk_new_expression(self, expr);
        }
    }

    if !js.contains("URL(") && !js.contains("Worker(") {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, js, SourceType::mjs()).parse();
    let mut finder = Finder(Vec::new());
    finder.visit_program(&parsed.program);
    finder.0
}

/// `packages` leads from the names of mirrored stylesheets to their paths.
pub fn relocate_css(
    css: &str,
    directory: &str,
    site: &Site,
    packages: &BTreeMap<String, String>,
) -> String {
    let edits = css_url_spans(css)
        .into_iter()
        .filter_map(|(start, end, url)| {
            let url = packages.get(&url).unwrap_or(&url);
            Some((start..end, site.relocate(url, directory, false)?))
        })
        .collect();
    apply(css, edits)
}

/// Lists what a finished page loads although the site does not have it.
pub fn missing_files(html: &str, page: &str, site_dir: &Path) -> Vec<String> {
    let mut missing = Vec::new();
    for_each_tag(html, page, |tag, directory| {
        let loads_href = match tag.name.as_str() {
            "a" | "area" | "base" => false,
            "link" => tag
                .get(html, "rel")
                .to_ascii_lowercase()
                .split_whitespace()
                .any(|rel| {
                    matches!(rel, "stylesheet" | "modulepreload" | "preload" | "manifest")
                        || rel.contains("icon")
                }),
            _ => true,
        };
        let mut urls: Vec<String> = Vec::new();
        for attribute in &tag.attributes {
            let value = &html[attribute.value.clone()];
            if attribute.name != "href" || loads_href {
                let spans = urls_in_attribute(tag, &attribute.name, value);
                urls.extend(spans.into_iter().map(|url| value[url].to_string()));
            }
        }
        if let Text::Script = Text::of(tag, html) {
            let specifiers = extract_all_js_specifiers(&html[tag.text.clone()]);
            urls.extend(
                specifiers
                    .into_iter()
                    .map(|(_, _, specifier)| specifier)
                    .filter(|specifier| is_path(specifier)),
            );
        }
        for url in urls {
            // An entity such as `&amp;` would have to be decoded first.
            let path = split_local_url(&url).filter(|(path, _)| !path.contains('&'));
            let Some((path, _)) = path else { continue };
            let file = Resolved::new(directory, &decode(path)).path;
            if !site_dir.join(file).exists() && !missing.contains(&url) {
                missing.push(url);
            }
        }
    });
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(files: &[(&str, &str)]) -> Site {
        let mut site = Site::default();
        for (source, target) in files {
            site.add(source, target).unwrap();
        }
        site
    }

    #[test]
    fn urls_lead_to_the_file_under_its_new_name() {
        let site = site(&[
            ("src/index.tsx", "src/index.js"),
            ("src/components/index.ts", "src/components/index.js"),
            ("img/a b.png", "img/a b.png"),
            ("about.html", "about.html"),
        ]);
        for (url, from_root, from_deep) in [
            ("/src/index.tsx", "./src/index.js", "../../src/index.js"),
            ("/src/index", "./src/index.js", "../../src/index.js"),
            (
                "/src/components",
                "./src/components/index.js",
                "../../src/components/index.js",
            ),
            (
                "/src/index.tsx?v=1#x",
                "./src/index.js?v=1#x",
                "../../src/index.js?v=1#x",
            ),
            ("/img/a b.png", "./img/a%20b.png", "../../img/a%20b.png"),
            ("/img/a%20b.png", "./img/a%20b.png", "../../img/a%20b.png"),
            ("/", "./", "../../"),
            ("/docs/", "./docs/", "../../docs/"),
            ("/about", "./about", "../../about"),
            ("/__pkg__/x.mjs", "./__pkg__/x.mjs", "../../__pkg__/x.mjs"),
        ] {
            assert_eq!(site.relocate(url, "", true).as_deref(), Some(from_root));
            let relocated = site.relocate(url, "sub/deep", true);
            assert_eq!(relocated.as_deref(), Some(from_deep));
        }
        assert_eq!(
            site.relocate("./index.tsx", "src", true).as_deref(),
            Some("./index.js")
        );
        for url in [
            "about.html",
            "./img/a%20b.png",
            "img/missing.png",
            "https://example.com/src/index.tsx",
            "//cdn.example.com/x.js",
            "data:text/plain,/x",
            "mailto:a@b.c",
            "#top",
            "?q",
            "",
            "/{{ image }}",
        ] {
            assert_eq!(site.relocate(url, "", true), None, "{url}");
        }
        // A link may name a route for which there happens to be a script.
        assert_eq!(site.relocate("src/components", "", false), None);
        // Browsers stop at the root of the server, and the app may be further down.
        assert_eq!(
            site.relocate("../../../about.html", "sub/deep", false)
                .as_deref(),
            Some("../../about.html")
        );
    }

    #[test]
    fn two_files_cannot_become_one() {
        let mut site = site(&[("a.ts", "a.js")]);
        let error = site.add("a.js", "a.js").unwrap_err().to_string();
        assert!(error.contains("a.ts and a.js"), "{error}");
    }

    #[test]
    fn a_page_refers_to_the_files_of_the_site() {
        let site = site(&[
            ("sub/index.tsx", "sub/index.js"),
            ("src/lib/x.ts", "src/lib/x.js"),
        ]);
        let html = r##"<link href=/app.css rel=stylesheet><img srcset="a.png 1x, /b.png 2x" style="background:url(/c.png)">
<script type="module" src="./index.tsx"></script><a href="#top">./index.tsx</a>
<style>@import "./d.css"; b { background: url('/e.png') }</style>
<script type="module">import "./index"; const s = "./index.tsx";</script>
<script type="importmap">{"imports":{"x":"/src/lib/x.ts","/lib/":"/lib/"}}</script>
<script type="application/json">{"src":"./index.tsx"}</script>"##;
        assert_eq!(
            relocate_page(html, "sub/page.html", &site),
            r##"<link href=../app.css rel=stylesheet><img srcset="a.png 1x, ../b.png 2x" style="background:url(../c.png)">
<script type="module" src="./index.js"></script><a href="#top">./index.tsx</a>
<style>@import "./d.css"; b { background: url('../e.png') }</style>
<script type="module">import "./index.js"; const s = "./index.tsx";</script>
<script type="importmap">{"imports":{"x":"../src/lib/x.js","../lib/":"../lib/"}}</script>
<script type="application/json">{"src":"./index.tsx"}</script>"##
        );
    }

    #[test]
    fn a_base_applies_to_what_follows() {
        let site = site(&[("app/main.ts", "app/main.js")]);
        for base in ["/app/", "/app/index.html"] {
            let html = format!(
                r#"<img src="/a.png"><base href="{base}"><script src="main.ts"></script><img src="/a.png">"#
            );
            assert_eq!(
                relocate_page(&html, "sub/index.html", &site),
                format!(
                    r#"<img src="../a.png"><base href="..{base}"><script src="./main.js"></script><img src="../a.png">"#
                )
            );
        }
        let elsewhere = r#"<base href="https://example.com/"><img src="/a.png">"#;
        assert_eq!(relocate_page(elsewhere, "index.html", &site), elsewhere);
        let without_url = r#"<base target="_blank"><script src="app/main.ts"></script>"#;
        assert_eq!(
            relocate_page(without_url, "index.html", &site),
            r#"<base target="_blank"><script src="./app/main.js"></script>"#
        );
    }

    #[test]
    fn scripts_find_their_modules_and_workers() {
        let site = site(&[
            ("src/util.ts", "src/util.js"),
            ("src/workers/calc.ts", "src/workers/calc.js"),
            ("twin.js", "twin.js"),
            ("twin.ts", "twin.ts.js"),
        ]);
        assert_eq!(
            relocate_script(
                r#"import { opt } from "/__pkg__/aaa-svgo.mjs"; import '/src/util.ts'; import("./util.ts?raw");
import "/__potto__/css?href=/src/a.css"; import React from "react"; import "./ut\x69l.ts";
new Worker(new URL("./workers/calc.ts", import.meta.url)); new Worker(new URL("./workers/calc", import.meta.url));
new URL("/logo.png", import.meta.url); new URL("./workers/calc", import.meta.url);
new Worker("/src/workers/calc.ts"); new Worker("./twin.ts?a"); new Worker("../other.ts"); new URL("/x", location.href);"#,
                "src",
                &site
            ),
            r#"import { opt } from "../__pkg__/aaa-svgo.mjs"; import './util.js'; import("./util.js?raw");
import "/__potto__/css?href=/src/a.css"; import React from "react"; import "./ut\x69l.ts";
new Worker(new URL("./workers/calc.js", import.meta.url)); new Worker(new URL("./workers/calc.js", import.meta.url));
new URL("../logo.png", import.meta.url); new URL("./workers/calc", import.meta.url);
new Worker("/src/workers/calc.js"); new Worker("./twin.ts.js?a"); new Worker("../other.js"); new URL("/x", location.href);"#
        );
    }

    #[test]
    fn stylesheets_find_packages_and_files() {
        let packages = BTreeMap::from([("theme/a.css".to_string(), "/__pkg__/a.css".to_string())]);
        assert_eq!(
            relocate_css(
                "@import \"theme/a.css\"; /* url(/no.png) */ a { background: url(/img/x%281%29.png), url(y.png), url(data:,z), url(#f) }",
                "css",
                &Site::default(),
                &packages
            ),
            "@import \"../__pkg__/a.css\"; /* url(/no.png) */ a { background: url(../img/x%281%29.png), url(y.png), url(data:,z), url(#f) }"
        );
    }

    #[test]
    fn only_whole_pages_are_documents() {
        assert!(is_document("\n<!DOCTYPE html><p>"));
        assert!(is_document("<html lang=de>"));
        assert!(!is_document("<tr><td>row</td></tr>"));
        assert!(!is_document("<header>Not a head</header>"));
        assert!(!is_document(""));
    }

    #[test]
    fn reports_what_a_page_loads_in_vain() {
        let dir = std::env::temp_dir().join(format!("potto-missing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("img")).unwrap();
        std::fs::write(dir.join("img/a b.png"), "").unwrap();
        std::fs::write(dir.join("main.js"), "").unwrap();
        let html = r##"<link rel="canonical" href="./nope"><link rel="shortcut icon" href="../icon.png">
<script src="../main.js?v=2"></script><img src="../img/a%20b.png" srcset="../img/c.png 2x"><img src="../icon.png">
<a href="./route">x</a><img src="https://example.com/x.png"><script type="module">import "./gone.js";</script>"##;
        assert_eq!(
            missing_files(html, "sub/page.html", &dir),
            ["../icon.png", "../img/c.png", "./gone.js"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
