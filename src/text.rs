//! Text templates: any UTF-8 file, with secrets inserted at placeholders such
//! as `{{pass://Vault/item/field}}`. Everything else is copied byte for byte.
//!
//! secretmap doesn't know the file's syntax, so placeholders in comments are
//! replaced too, and values are only inserted in forms that are safe anywhere.

use std::collections::BTreeMap;
use std::fmt::Write;

use anyhow::{anyhow, bail, Context, Result};
use zeroize::Zeroizing;

use crate::map::RESERVED_SCHEMES;
use crate::store::{is_scheme_name, Reference, Schemes};

/// The strings that open and close a placeholder.
#[derive(Debug)]
pub struct Delimiters {
    open: String,
    close: String,
}

impl Default for Delimiters {
    fn default() -> Delimiters {
        Delimiters {
            open: "{{".into(),
            close: "}}".into(),
        }
    }
}

impl Delimiters {
    /// Validate the map's `delimiters`. Characters that references, filters
    /// and quoting rely on are refused, as are single characters common in
    /// store paths, which would cut a reference short.
    pub fn new(strings: Vec<String>) -> Result<Delimiters> {
        let [open, close] = <[String; 2]>::try_from(strings)
            .map_err(|_| anyhow!("delimiters must be exactly two strings"))?;
        for delimiter in [&open, &close] {
            if delimiter.is_empty() {
                bail!("delimiters must not be empty");
            }
            if delimiter.chars().any(|c| {
                c.is_whitespace() || c.is_control() || c.is_alphanumeric() || "\"'|:/".contains(c)
            }) {
                bail!(
                    "delimiter {delimiter:?} must not contain whitespace, control characters, \
                     letters, digits, quotes, '|', ':' or '/'"
                );
            }
            if ["-", "_", "."].contains(&delimiter.as_str()) {
                bail!("delimiter {delimiter:?} is too common in references; use a longer one");
            }
        }
        if open == close {
            bail!("the opening and closing delimiters must differ");
        }
        Ok(Delimiters { open, close })
    }
}

/// How a value is inserted.
#[derive(Clone, Copy)]
enum Filter {
    /// As is, if it's safe in any format.
    Plain,
    /// `| json`: as a complete double-quoted string.
    Json,
}

/// A piece of a parsed template.
enum Part {
    /// Copied unchanged.
    Literal(String),
    /// A placeholder, replaced by the fetched value.
    Secret {
        reference: Reference,
        filter: Filter,
        line: usize,
    },
}

/// A parsed text template.
pub struct TextTemplate {
    parts: Vec<Part>,
    warnings: Vec<String>,
}

impl TextTemplate {
    /// Parse `text`. Delimited text is a placeholder only if it starts with a
    /// declared store's scheme. One naming an undeclared store is an error.
    ///
    /// Messages give line numbers and schemes but never template text: after
    /// a missing delimiter, that could be anything on the line.
    pub fn parse(text: &str, delimiters: &Delimiters, schemes: &Schemes) -> Result<TextTemplate> {
        let Delimiters { open, close } = delimiters;
        let mut parts = Vec::new();
        // (line, message), sorted at the end.
        let mut warnings = Vec::new();
        // Start of the text not yet in `parts`, and where to look next.
        let mut copied = 0;
        let mut from = 0;
        while let Some(found) = text[from..].find(open.as_str()) {
            let start = from + found;
            let inner = start + open.len();
            // If this isn't a placeholder, one may still start a character
            // later, as in `{{{pass://...`.
            from = start + open.chars().next().map_or(1, char::len_utf8);

            let rest = text[inner..].split('\n').next().unwrap_or_default();
            let Some((scheme, path)) = rest.split_once("://") else {
                continue;
            };
            let scheme = scheme.trim_start_matches(BLANK);
            if !is_scheme_name(scheme) {
                continue;
            }
            let line = line_number(text, start);
            if schemes.undeclared.contains(scheme) {
                bail!(
                    "line {line}: a placeholder uses store {scheme}, which the map doesn't \
                     declare: add it to the map's stores"
                );
            }
            let path_start = inner + (rest.len() - path.len());
            let end = path.find(close.as_str());
            if !schemes.declared.contains(scheme) {
                if end.is_some() && !RESERVED_SCHEMES.contains(&scheme) {
                    warnings.push((
                        line,
                        format!(
                            "a {scheme}:// placeholder is copied as written, because \
                             {scheme}:// isn't a store this map declares"
                        ),
                    ));
                }
                continue;
            }

            let path = end.map(|end| &path[..end]);
            let Some(path) = path.filter(|path| !path.contains(open.as_str())) else {
                bail!(
                    "line {line}: a {scheme}:// placeholder isn't closed with {close} on its line"
                );
            };
            let (path_only, filter) = match path.split_once('|') {
                None => (path, Filter::Plain),
                Some((path, filter)) if filter.trim_matches(BLANK) == "json" => {
                    (path, Filter::Json)
                }
                Some(_) => bail!(
                    "line {line}: a {scheme}:// placeholder has an unknown filter: only \
                     `| json` is supported, and a path can't contain '|' here"
                ),
            };
            // Not legal here, though stores may allow them: they mean a missing
            // closing delimiter let the placeholder run on into the template.
            if path_only.contains(['"', '{', '}']) {
                bail!(
                    "line {line}: malformed {scheme}:// placeholder: it isn't closed properly, \
                     or its path contains a double quote or a brace"
                );
            }
            let value = format!("{scheme}://{}", path_only.trim_matches(BLANK));
            let reference = Reference::parse(&value, &schemes.declared)
                .ok()
                .flatten()
                .with_context(|| {
                    format!(
                        "line {line}: malformed {scheme}:// placeholder: expected \
                         {scheme}://segment/segment, with no empty, '.' or '..' segment and \
                         none starting with '-'"
                    )
                })?;

            push_literal(text, copied..start, schemes, &mut parts, &mut warnings);
            parts.push(Part::Secret {
                reference,
                filter,
                line,
            });
            copied = path_start + path.len() + close.len();
            from = copied;
        }
        push_literal(text, copied..text.len(), schemes, &mut parts, &mut warnings);
        warnings.sort();
        Ok(TextTemplate {
            parts,
            warnings: warnings
                .into_iter()
                .map(|(line, message)| format!("line {line}: {message}"))
                .collect(),
        })
    }

    /// The references to fetch, in template order, repeats included.
    pub fn references(&self) -> Vec<Reference> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::Secret { reference, .. } => Some(reference.clone()),
                Part::Literal(_) => None,
            })
            .collect()
    }

    /// Text that looks like a reference but is copied as written.
    pub fn warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }

    /// The template with each placeholder replaced by its value from
    /// `secrets`. Inserted values are never scanned for placeholders.
    pub fn render(
        &self,
        secrets: &BTreeMap<Reference, Zeroizing<String>>,
    ) -> Result<Zeroizing<String>> {
        let value = |reference: &Reference| {
            secrets
                .get(reference)
                .with_context(|| format!("no value fetched for {reference}"))
        };
        // Enough for the worst case, where every byte becomes `\uXXXX`: growing
        // the string would leave copies of secrets behind in freed memory.
        let mut capacity = 0;
        for part in &self.parts {
            capacity += match part {
                Part::Literal(text) => text.len(),
                Part::Secret { reference, .. } => value(reference)?.len() * 6 + 2,
            };
        }
        let mut out = Zeroizing::new(String::with_capacity(capacity));
        for part in &self.parts {
            match part {
                Part::Literal(text) => out.push_str(text),
                Part::Secret {
                    reference,
                    filter: Filter::Json,
                    ..
                } => push_json(&mut out, value(reference)?),
                Part::Secret {
                    reference,
                    filter: Filter::Plain,
                    line,
                } => {
                    let value = value(reference)?;
                    if !is_plain(value) {
                        bail!(
                            "line {line}: the value of {reference} is empty or has characters \
                             that may need escaping. Use `| json` in the placeholder, without \
                             quotes around it, to insert it as a quoted string"
                        );
                    }
                    out.push_str(value);
                }
            }
        }
        Ok(out)
    }
}

/// What may surround a reference or a filter inside a placeholder.
const BLANK: [char; 2] = [' ', '\t'];

/// The 1-based line that byte `offset` of `text` is on.
fn line_number(text: &str, offset: usize) -> usize {
    text[..offset].matches('\n').count() + 1
}

/// Add `text[range]` as a literal, warning about anything in it that looks
/// like a reference to a known store.
fn push_literal(
    text: &str,
    range: std::ops::Range<usize>,
    schemes: &Schemes,
    parts: &mut Vec<Part>,
    warnings: &mut Vec<(usize, String)>,
) {
    let literal = &text[range.clone()];
    for (offset, _) in literal.match_indices("://") {
        // The whole word before `://`, so that `bypass://` isn't `pass://`.
        let word = literal[..offset]
            .rsplit(|c: char| !(c.is_alphanumeric() || "+-._".contains(c)))
            .next()
            .unwrap_or_default()
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        if schemes.declared.contains(&word) || schemes.undeclared.contains(&word) {
            warnings.push((
                line_number(text, range.start + offset),
                format!(
                    "a {word}:// reference is copied as written: a placeholder needs it in \
                     lowercase, directly inside delimiters"
                ),
            ));
        }
    }
    if !literal.is_empty() {
        parts.push(Part::Literal(literal.to_string()));
    }
}

/// Whether `value` can be inserted as is, inside quotes or not, in any format.
fn is_plain(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./+=".contains(c))
}

/// Append `value` as a double-quoted string that JSON, TOML and YAML all read
/// back unchanged. Characters outside YAML's printable set are escaped; other
/// non-ASCII ones aren't, since TOML rejects surrogate pairs.
fn push_json(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{feff}'
            | '\u{fffe}'
            | '\u{ffff}' => {
                write!(out, "\\u{:04x}", u32::from(c)).expect("writing to a string");
            }
            _ => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schemes() -> Schemes {
        Schemes {
            declared: ["pass".to_string()].into(),
            undeclared: ["lp".to_string()].into(),
        }
    }

    fn parse(text: &str) -> Result<TextTemplate> {
        TextTemplate::parse(text, &Delimiters::default(), &schemes())
    }

    fn parse_with(open: &str, close: &str, text: &str) -> Result<TextTemplate> {
        let delimiters = Delimiters::new(vec![open.into(), close.into()])?;
        TextTemplate::parse(text, &delimiters, &schemes())
    }

    /// Render with every reference resolving to `value`.
    fn render(template: &TextTemplate, value: &str) -> Result<String> {
        let secrets = template
            .references()
            .into_iter()
            .map(|reference| (reference, Zeroizing::new(value.to_string())))
            .collect();
        template.render(&secrets).map(|out| out.to_string())
    }

    fn paths(template: &TextTemplate) -> Vec<String> {
        template.references().into_iter().map(|r| r.path).collect()
    }

    #[test]
    fn placeholders_are_replaced_and_the_rest_is_kept() {
        let t = parse(
            "a='{{pass://V/i/f}}' b={{ pass://My Vault/i/f 1 | json }}\r\n\
             c={{pass://V/i/f|json}}}\r\n{{{pass://V/i/f}}}",
        )
        .unwrap();
        assert_eq!(paths(&t), ["V/i/f", "My Vault/i/f 1", "V/i/f", "V/i/f"]);
        assert_eq!(render(&t, "x").unwrap(), "a='x' b=\"x\"\r\nc=\"x\"}\r\n{x}");
        assert!(t.warnings().is_empty());
    }

    #[test]
    fn foreign_text_is_kept() {
        for text in [
            "",
            "{{ .Values.x }} ${{ github.sha }} {{ unclosed\n}} {{",
            "{{ https://example.com }} é{{é}}\n",
            "\u{feff}no newline",
        ] {
            let t = parse(text).unwrap();
            assert_eq!(render(&t, "x").unwrap(), text);
            assert!(t.warnings().is_empty(), "{text}: {:?}", t.warnings());
        }
        // Foreign text doesn't hide a placeholder after it.
        let t = parse("{{ unclosed {{pass://V/i/f}}").unwrap();
        assert_eq!(render(&t, "x").unwrap(), "{{ unclosed x");
    }

    #[test]
    fn bad_placeholders_are_errors_with_line_numbers() {
        for (text, expected) in [
            ("{{pass://V/i/f", "isn't closed"),
            ("{{pass://V/i/f\n}}", "isn't closed"),
            ("{{pass://V/i/f} {{ .x }}", "isn't closed"),
            ("{{pass://V/i/f | base64}}", "unknown filter"),
            ("{{pass://V/i/f | json | json}}", "unknown filter"),
            ("{{pass://V/a|b/f}}", "unknown filter"),
            ("{{pass://V/i/f |}}", "unknown filter"),
            ("{{pass://}}", "malformed"),
            ("{{pass://V//f}}", "malformed"),
            (
                r#"{"o":{"s":"{{pass://V/i/f}","n":"x"}}"#,
                "isn't closed properly",
            ),
            ("{a: {b: {{pass://V/i/f}, c: d}}", "isn't closed properly"),
            ("{{pass://V/../f}}", "malformed"),
            ("{{pass://V/-f}}", "malformed"),
            ("{{lp://github/password}}", "doesn't declare"),
        ] {
            let err = parse(&format!("ok\n{text}")).err().expect(text);
            let err = format!("{err:#}");
            assert!(err.starts_with("line 2: "), "{text}: {err}");
            assert!(err.contains(expected), "{text}: {err}");
        }
    }

    #[test]
    fn suspicious_text_is_kept_with_a_warning() {
        for (text, expected) in [
            ("a = \"pass://V/i/f\"", "a pass:// reference"),
            ("a = lp://V/i/f", "a lp:// reference"),
            ("{{ \"pass://V/i/f\" }}", "a pass:// reference"),
            ("{{Pass://V/i/f}}", "a pass:// reference"),
            ("{{ nats://h }}", "a nats:// placeholder"),
        ] {
            let t = parse(&format!("ok\n{text}")).unwrap();
            assert_eq!(render(&t, "x").unwrap(), format!("ok\n{text}"));
            let warnings = t.warnings();
            assert_eq!(warnings.len(), 1, "{text}: {warnings:?}");
            assert!(
                warnings[0].starts_with(&format!("line 2: {expected}")),
                "{warnings:?}"
            );
        }
        for text in ["nats://h", "bypass://x", "https://x"] {
            assert!(parse(text).unwrap().warnings().is_empty(), "{text}");
        }
    }

    #[test]
    fn delimiters_are_matched_whole() {
        let t = parse_with("<<", "...", "<<pass://V/my.item/f.1...!").unwrap();
        assert_eq!(paths(&t), ["V/my.item/f.1"]);
        assert_eq!(render(&t, "x").unwrap(), "x!");

        let t = parse_with("<!--", "-->", "<!-- pass://My-V/i/f -->{{pass://V/i/f}}").unwrap();
        assert_eq!(paths(&t), ["My-V/i/f"]);
        assert_eq!(render(&t, "x").unwrap(), "x{{pass://V/i/f}}");
    }

    #[test]
    fn delimiter_rules() {
        let new =
            |strings: &[&str]| Delimiters::new(strings.iter().map(|s| s.to_string()).collect());
        for good in [
            ["<%", "%>"],
            ["<", ">"],
            ["...", "--"],
            ["«", "»"],
            ["__", "@"],
        ] {
            assert!(new(&good).is_ok(), "{good:?}");
        }
        for bad in [
            &["{{"][..],
            &["{{", "}}", "}}"],
            &["", "}}"],
            &["%%", "%%"],
            &["{ {", "}}"],
            &["{{", "}\n"],
            &["a{", "}"],
            &["{1", "}"],
            &["\"", "}"],
            &["{", "'"],
            &["|", "}"],
            &["{", ":"],
            &["{", "/"],
            &["{", "-"],
            &["_", "}"],
            &["{", "."],
        ] {
            assert!(new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn unfiltered_values_must_be_safe_anywhere() {
        let t = parse("{{pass://V/i/f}}").unwrap();
        assert_eq!(render(&t, "aZ0-_./+=").unwrap(), "aZ0-_./+=");
        for value in ["", "s3cret x", "s3cret\"", "s3cret\n", "s3cret}", "s3creté"] {
            let err = format!("{:#}", render(&t, value).unwrap_err());
            assert!(
                err.contains("pass://V/i/f") && err.contains("| json"),
                "{err}"
            );
            assert!(!err.contains("s3cret"), "{err}");
        }
    }

    #[test]
    fn json_values_round_trip() {
        let t = parse("{{pass://V/i/f | json}}").unwrap();
        // Every character up to U+00FF, and the special ones beyond.
        let all: String = ('\0'..='\u{ff}')
            .chain("\u{2028}\u{2029}\u{feff}\u{fffe}\u{ffff}😀/".chars())
            .collect();
        for value in [
            "",
            "a\"b\\c\\",
            "l1\nl2\r\n",
            "\u{7f}",
            "😀",
            "{{pass://V/i/f}}",
            &all,
        ] {
            let out = render(&t, value).unwrap();
            let json: String = serde_json::from_str(&out).unwrap();
            assert_eq!(json, value);
            let toml: toml::Table = toml::from_str(&format!("v = {out}")).unwrap();
            assert_eq!(toml["v"].as_str(), Some(value));
            assert!(
                !out.chars().any(|c| c.is_control()
                    || ['\u{2028}', '\u{2029}', '\u{feff}', '\u{fffe}', '\u{ffff}'].contains(&c)),
                "{out:?}"
            );
        }
        assert_eq!(render(&t, "a/é😀\u{7f}").unwrap(), "\"a/é😀\\u007f\"");
    }

    #[test]
    fn rendering_never_reallocates() {
        let t = parse("x{{pass://V/i/f | json}}y").unwrap();
        let value = "\u{1}".repeat(1000);
        let secrets = [(t.references().remove(0), Zeroizing::new(value))].into();
        let out = t.render(&secrets).unwrap();
        assert_eq!(out.len(), 6004);
        assert_eq!(out.capacity(), 6004);
    }

    #[test]
    fn missing_secret_is_an_error() {
        let t = parse("{{pass://V/i/f}}").unwrap();
        assert!(t.render(&BTreeMap::new()).is_err());
    }
}
