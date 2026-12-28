//! Translations, provided by GNU gettext.
//!
//! Wrap every string shown to the user in `gettext`, or `ngettext` when it
//! depends on a count. `format!` needs a literal, so messages with values in
//! them go through `gettext_f` / `ngettext_f` with `{named}` placeholders,
//! which translators can reorder. Keep each message a whole sentence: joining
//! translated fragments doesn't work in most languages.
//!
//! Files using these functions must be listed in `po/POTFILES.in`.

use gettextrs::LocaleCategory;
pub use gettextrs::{gettext, ngettext, pgettext};

use crate::logger::Logger;

const DOMAIN: &str = "gity";

/// Select the user's locale and load the matching translations. GTK looks up
/// strings from `.ui` files in the same default text domain.
///
/// # Safety
/// `setlocale` is not thread-safe, so call this before any thread is started.
pub unsafe fn init() {
    if unsafe { gettextrs::setlocale(LocaleCategory::LcAll, "") }.is_none() {
        Logger::error("The configured locale is not installed; using English");
    }
    let result = gettextrs::bindtextdomain(DOMAIN, env!("GITY_LOCALEDIR"))
        .and_then(|_| gettextrs::bind_textdomain_codeset(DOMAIN, "UTF-8"))
        .and_then(|_| gettextrs::textdomain(DOMAIN));
    if let Err(e) = result {
        Logger::error(&format!("Failed to set up translations: {e}"));
    }
}

/// Translate `msgid`, then fill in its `{named}` placeholders.
pub fn gettext_f(msgid: &str, args: &[(&str, &str)]) -> String {
    fill(&gettext(msgid), args)
}

/// Like `gettext_f`, with a context that tells apart identical English strings.
pub fn pgettext_f(context: &str, msgid: &str, args: &[(&str, &str)]) -> String {
    fill(&pgettext(context, msgid), args)
}

/// Translate a message that depends on a count, using the plural form the
/// language needs for `n`, then fill in its `{named}` placeholders.
pub fn ngettext_f(singular: &str, plural: &str, n: usize, args: &[(&str, &str)]) -> String {
    fill(&ngettext(singular, plural, plural_count(n)), args)
}

/// gettext takes a 32-bit count. Plural rules only look at the last digits
/// (and whether the number is small), so larger counts keep those.
fn plural_count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or_else(|_| (n % 1_000_000) as u32 + 1_000_000)
}

/// Replace each `{name}` in `template` with its value. Values are inserted
/// as they are, so one containing braces (e.g. `stash@{0}`) is left alone.
/// Unknown placeholders, such as a translator's typo, stay visible.
fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let arg = args.iter().find_map(|(name, value)| {
            let after = rest[1..].strip_prefix(name)?.strip_prefix('}')?;
            Some((*value, after))
        });
        match arg {
            Some((value, after)) => {
                out.push_str(value);
                rest = after;
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn fill_replaces_placeholders_in_any_order() {
        let args = [("name", "main"), ("count", "3")];
        assert_eq!(fill("{name}: {count}", &args), "main: 3");
        assert_eq!(fill("{count} – {name}!", &args), "3 – main!");
    }

    #[test]
    fn fill_does_not_expand_placeholders_inside_values() {
        let args = [("name", "{other}"), ("other", "stash@{0}")];
        assert_eq!(fill("{name} {other}", &args), "{other} stash@{0}");
    }

    #[test]
    fn fill_keeps_unknown_placeholders() {
        assert_eq!(fill("{nmae} {", &[("name", "x")]), "{nmae} {");
    }

    #[test]
    fn plural_count_keeps_last_digits_of_huge_counts() {
        assert_eq!(plural_count(1), 1);
        assert_eq!(plural_count(5_000_000_021), 1_000_021);
    }

    /// A file missing from POTFILES.in silently never gets translated.
    #[test]
    fn potfiles_lists_every_translated_source_file() {
        fn visit(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, files);
                } else {
                    files.push(path);
                }
            }
        }

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let potfiles = std::fs::read_to_string(root.join("po/POTFILES.in")).unwrap();
        let mut files = Vec::new();
        visit(&root.join("src"), &mut files);
        for path in files {
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let translated = name != "src/i18n.rs"
                && (text.contains("gettext(")
                    || text.contains("gettext_f(")
                    || text.contains("translatable=\"yes\""));
            assert!(
                !translated || potfiles.lines().any(|line| line == name),
                "{name} is missing from po/POTFILES.in"
            );
        }
    }
}
