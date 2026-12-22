//! Translation helper: `cargo xtask i18n <status|report|check|missing|merge|add>`.
//!
//! The UI text lives in `crates/*/locales/*.yml` (rust-i18n, `_version: 2`): under each key, one
//! line per language. Adding a language by hand means editing the same files key by key, so this
//! works on flat files instead:
//!
//! ```text
//! cargo xtask i18n status                      keys per language, per locale file
//! cargo xtask i18n report                      per language: texts from Files, translated, missing
//! cargo xtask i18n check                       the checks below over every language, and the
//!                                              places that list the languages
//! cargo xtask i18n missing <lang> [--out F] [--with zh-TW]
//!                                              the keys that lack <lang>, one per line:
//!                                              key TAB English [TAB --with text]
//! cargo xtask i18n merge <lang> <file>         insert the translations (key TAB text) under
//!                                              each key, after its last language line
//! cargo xtask i18n add <code> --native <name> --system <names> --keys <in-word|after-text>
//!                      --plural <one-other|single> [--files <dir>] ...
//!                                              a new language: its entry in crates/lang, the
//!                                              texts taken from another project's translations
//!                                              (`resw.rs`), and the file of the rest to translate
//!                                              (`add.rs`)
//! ```
//!
//! Newlines inside a text are written as `⏎` in the flat files. Merging keeps the files'
//! comments and key order, leaves other keys alone, replaces a language line that already
//! exists, and writes nothing unless every text passes the checks (`checks.rs`): the same
//! `%{variables}` as the English text, no empty text, the same line breaks, access keys that are
//! one character. `check` makes them over every text there is; a test of this file does too, so a
//! text that comes in some other way can't get past it either.
//!
//! Which texts another project's translations gave is in `tools/xtask/i18n/from_files.tsv`
//! (`lang<TAB>key`); every other text of a language is its translator's. `report` counts them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail, ensure};

use checks::{Rules, problems, warnings};

mod add {
//! `cargo xtask i18n add <code> ...`: the first step of a new language.
//!
//! It writes the language's entry in `crates/lang/src/lib.rs` (and its line in `.typos.toml`),
//! fills what another project's translations (`--files <dir>`, see `resw.rs`) give word for word,
//! and writes the file of the texts that are left, with the rules and a glossary at its top, for
//! a translator. `merge` takes the translated file in.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use arke_lang::{AccessKeys, Plural};

use super::checks::{Rules, problems};
use super::resw::Source;
use super::{Origin, check_lang, english_texts, merge_with, missing_text, report_for};

/// The line of `crates/lang/src/lib.rs` the entries are written above.
const MARKER: &str = "    // xtask i18n add inserts a new language above this line.";

/// What opens the list of languages in `.typos.toml`'s rule that skips their lines.
const TYPOS_LIST: &str = "(?m)^  (";

const USAGE: &str = "usage: cargo xtask i18n add <code> --native <name> --system <names> \
    --keys <in-word|after-text> --plural <one-other|single> [--script <words>] \
    [--text-locale <tag>[:bare]] [--readme] [--files <dir> [--files-folder <name>]] \
    [--with <language>] [--out <file>]";

/// The fields of an entry of `arke_lang::LANGS`.
struct NewLang {
    code: String,
    native: String,
    system: Vec<String>,
    scripts: Vec<String>,
    keys: AccessKeys,
    plural: Plural,
    /// The tag, and whether a bare language counts as the same.
    text_locale: Option<(String, bool)>,
    readme: bool,
}

/// What `add` takes besides the entry.
#[derive(Default)]
struct Options {
    files: Option<PathBuf>,
    files_folder: Option<String>,
    with: Option<String>,
    out: Option<PathBuf>,
}

fn names(list: &str) -> Vec<String> {
    list.split(',')
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

fn parse_args(args: &[String]) -> Result<(NewLang, Options)> {
    let code = args.first().ok_or_else(|| anyhow!(USAGE))?.clone();
    let mut new = NewLang {
        code,
        native: String::new(),
        system: Vec::new(),
        scripts: Vec::new(),
        keys: AccessKeys::InWord,
        plural: Plural::OneOther,
        text_locale: None,
        readme: false,
    };
    let (mut keys, mut plural) = (None, None);
    let mut options = Options::default();
    let mut rest = args[1..].iter();
    while let Some(flag) = rest.next() {
        if flag == "--readme" {
            new.readme = true;
            continue;
        }
        let value = rest
            .next()
            .ok_or_else(|| anyhow!("{flag} needs a value\n{USAGE}"))?;
        match flag.as_str() {
            "--native" => new.native.clone_from(value),
            "--system" => new.system = names(value),
            "--script" => new.scripts = names(value),
            "--keys" => keys = Some(value.as_str()),
            "--plural" => plural = Some(value.as_str()),
            "--text-locale" => {
                let (tag, bare) = value
                    .strip_suffix(":bare")
                    .map_or((value.as_str(), false), |tag| (tag, true));
                new.text_locale = Some((tag.to_owned(), bare));
            }
            "--files" => options.files = Some(PathBuf::from(value)),
            "--files-folder" => options.files_folder = Some(value.clone()),
            "--with" => options.with = Some(value.clone()),
            "--out" => options.out = Some(PathBuf::from(value)),
            _ => bail!("unknown option {flag}\n{USAGE}"),
        }
    }
    new.keys = match keys {
        Some("in-word") => AccessKeys::InWord,
        Some("after-text") => AccessKeys::AfterText,
        _ => bail!("--keys is in-word (a letter of the words) or after-text, as (C)"),
    };
    new.plural = match plural {
        Some("one-other") => Plural::OneOther,
        Some("single") => Plural::Single,
        _ => bail!("--plural is one-other (a text for one, one for the rest) or single"),
    };
    Ok((new, options))
}

/// That the entry can be written: a new code, a name and system locales nothing else has.
fn validate(new: &NewLang) -> Result<()> {
    check_lang(&new.code)?;
    ensure!(
        arke_lang::find(&new.code).is_none(),
        "{} is a language already (crates/lang/src/lib.rs)",
        new.code
    );
    ensure!(
        !new.native.trim().is_empty() && !new.native.contains('\n'),
        "--native is what the language is called in its own words"
    );
    if let Some(same) = arke_lang::LANGS.iter().find(|l| l.native == new.native) {
        bail!("{} is the name of {} already", new.native, same.code);
    }
    ensure!(
        !new.system.is_empty(),
        "--system names the system locales that stand for it (`vi`, or `zh-hk,zh-mo`)"
    );
    for name in new.system.iter().chain(&new.scripts) {
        ensure!(
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "`{name}` is a system locale in lower case, such as `vi` or `zh-hk`"
        );
    }
    for name in &new.system {
        if let Some(other) = arke_lang::for_system(name) {
            bail!(
                "the system locale `{name}` stands for {} already",
                other.code
            );
        }
    }
    if let Some((tag, _)) = &new.text_locale {
        ensure!(!tag.is_empty(), "--text-locale is a tag such as ja-JP");
    }
    Ok(())
}

/// A list of names as Rust source: `&["a", "b"]`.
fn list(names: &[String]) -> String {
    if names.is_empty() {
        return "&[]".to_owned();
    }
    let quoted: Vec<String> = names.iter().map(|name| format!("{name:?}")).collect();
    format!("&[{}]", quoted.join(", "))
}

/// The entry as `crates/lang/src/lib.rs` writes it.
fn entry(new: &NewLang) -> String {
    let keys = match new.keys {
        AccessKeys::InWord => "AccessKeys::InWord",
        AccessKeys::AfterText => "AccessKeys::AfterText",
    };
    let plural = match new.plural {
        Plural::OneOther => "Plural::OneOther",
        Plural::Single => "Plural::Single",
    };
    let text_locale = match &new.text_locale {
        None => "None".to_owned(),
        Some((tag, bare)) => format!(
            "Some(TextLocale {{\n            tag: {tag:?},\n            bare_counts: {bare},\n        }})"
        ),
    };
    format!(
        "    Lang {{\n        code: {:?},\n        native: {:?},\n        system: {},\n        \
         system_scripts: {},\n        keys: {keys},\n        plural: {plural},\n        \
         text_locale: {text_locale},\n        readme: {},\n    }},\n",
        new.code,
        new.native,
        list(&new.system),
        list(&new.scripts),
        new.readme
    )
}

/// `lib` with the entry of `new` above the marker line.
fn insert_entry(lib: &str, new: &NewLang) -> Result<String> {
    ensure!(
        lib.matches(MARKER).count() == 1,
        "crates/lang/src/lib.rs should have the line `{}` once, where the entries are added",
        MARKER.trim()
    );
    let eol = if lib.contains("\r\n") { "\r\n" } else { "\n" };
    let entry = entry(new).replace('\n', eol);
    Ok(lib.replacen(MARKER, &format!("{entry}{MARKER}"), 1))
}

/// `.typos.toml` with `code` in the rule that skips the lines of the locale files' languages.
fn patch_typos(typos: &str, code: &str) -> Result<String> {
    let start = typos
        .find(TYPOS_LIST)
        .ok_or_else(|| anyhow!(".typos.toml has no rule that skips the locale files' lines"))?
        + TYPOS_LIST.len();
    let end = start
        + typos[start..]
            .find("): ")
            .ok_or_else(|| anyhow!(".typos.toml's rule for the locale files is not a list"))?;
    if typos[start..end].split('|').any(|listed| listed == code) {
        return Ok(typos.to_owned());
    }
    Ok(format!("{}|{code}{}", &typos[..end], &typos[end..]))
}

/// What the file to translate starts with: the rules, and the glossary.
fn preface(new: &NewLang, glossary: &[(String, String)]) -> String {
    let access = match new.keys {
        AccessKeys::InWord => {
            "the letter of its row's own word that picks it, underlined in the menu; \
             two rows of a menu can't share one; - when none is left (the app's access_tests \
             check it)"
        }
        AccessKeys::AfterText => {
            "a Latin letter, written after the text as (C): the English row's own is fine; \
             - for none"
        }
    };
    let plural = match new.plural {
        Plural::OneOther => {
            "`..._one` is the text for exactly one, `..._other` for every other number (0 too)"
        }
        Plural::Single => {
            "one form for every number: the same text under `..._one` and `..._other`, with \
             %{count} in both"
        }
    };
    let mut out = format!(
        "# Translating Arke into {} ({}).\n#\n# The rules\n\
         # - One line per text: key<TAB>text. What comes after the text is ignored; the English \
         text is there to read.\n\
         # - Keep the key as it is. Keep every %{{name}}, and add none. %USERPROFILE% (no braces) \
         stays too.\n\
         # - ⏎ is a line break: as many as the English text has, in the same places.\n\
         # - No full stop where the English text has none: most texts are labels. Keep … and the \
         shortcuts (Ctrl+F) as they are.\n\
         # - No text is left empty.\n\
         # - access.*: one character, {access}.\n\
         # - Counted texts: {plural}.\n\
         # - Arke, file extensions and the names of programs are not translated.\n\
         # `cargo xtask i18n merge {} <this file>` checks all of it and writes nothing if a text \
         fails.\n",
        new.native, new.code, new.code
    );
    if !glossary.is_empty() {
        out.push_str(
            "#\n# Terms of Arke's English texts and the same term in the translation of Files \
             (files-community/Files, MIT). Use the same word where it fits.\n",
        );
        for (term, said) in glossary {
            let _ = writeln!(out, "#   {term}  =>  {said}");
        }
    }
    out.push_str("#\n");
    out
}

/// Runs `cargo xtask i18n add`: what it did, for the person who ran it.
pub(super) fn run(root: &Path, args: &[String]) -> Result<String> {
    let (new, options) = parse_args(args)?;
    validate(&new)?;
    let lib_path = root.join("crates/lang/src/lib.rs");
    let typos_path = root.join(".typos.toml");
    let read =
        |path: &Path| std::fs::read_to_string(path).with_context(|| path.display().to_string());
    // Everything that can fail before the first file is written.
    let lib = insert_entry(&read(&lib_path)?, &new)?;
    let typos = patch_typos(&read(&typos_path)?, &new.code)?;
    let source = options
        .files
        .as_deref()
        .map(|dir| Source::load(dir, &new.code, options.files_folder.as_deref()))
        .transpose()?;
    let ours = english_texts(root)?;
    let english = |key: &str| {
        ours.iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, en)| en.as_str())
    };

    std::fs::write(&lib_path, lib).with_context(|| lib_path.display().to_string())?;
    std::fs::write(&typos_path, typos).with_context(|| typos_path.display().to_string())?;
    let mut said = format!(
        "{} is in crates/lang/src/lib.rs and .typos.toml\n",
        new.code
    );

    let rules = Rules {
        plural: new.plural,
        keys: new.keys,
    };
    let mut glossary = Vec::new();
    if let Some(source) = &source {
        let pairs = ours.iter().map(|(key, en)| (key.as_str(), en.as_str()));
        let (found, several) = source.matching(pairs);
        // Their text has to pass what a translator's does.
        let mut taken = BTreeMap::new();
        let mut failed = 0;
        for (key, text) in found {
            if problems(&key, rules, english(&key), &text).is_empty() {
                taken.insert(key, text);
            } else {
                failed += 1;
            }
        }
        let merged = merge_with(root, &new.code, rules, &taken, Origin::Files)?;
        let _ = writeln!(
            said,
            "{} texts taken from Files; left out: {several} they translate in several ways, \
             {failed} that fail the checks",
            merged.written
        );
        glossary = source.glossary(ours.iter().map(|(_, en)| en.as_str()));
    }

    let text = missing_text(
        root,
        &new.code,
        options.with.as_deref(),
        &preface(&new, &glossary),
    )?;
    let out = options
        .out
        .unwrap_or_else(|| root.join(format!("target/i18n-{}.tsv", new.code)));
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    }
    std::fs::write(&out, &text).with_context(|| out.display().to_string())?;
    let left = text.lines().filter(|l| !l.starts_with('#')).count();
    let _ = writeln!(
        said,
        "{left} texts to translate -> {}\nthen: cargo xtask i18n merge {} {}",
        out.display(),
        new.code,
        out.display()
    );
    said.push_str(&report_for(root, &new.code)?);
    Ok(said)
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a failing test should stop right there")]
mod tests {
    use super::super::resw::write_test_resw;
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn reads_the_options_and_asks_for_the_ones_the_compiler_would() {
        let (new, options) = parse_args(&args(&[
            "xx",
            "--native",
            "Xxish",
            "--system",
            "xx,xy",
            "--keys",
            "after-text",
            "--plural",
            "single",
            "--text-locale",
            "xx-XX:bare",
            "--readme",
            "--files",
            "d",
            "--out",
            "o",
        ]))
        .unwrap();
        assert_eq!((new.code.as_str(), new.native.as_str()), ("xx", "Xxish"));
        assert_eq!(new.system, ["xx", "xy"]);
        assert_eq!(new.keys, AccessKeys::AfterText);
        assert_eq!(new.plural, Plural::Single);
        assert_eq!(new.text_locale, Some(("xx-XX".to_owned(), true)));
        assert!(new.readme);
        assert_eq!(options.files, Some(PathBuf::from("d")));
        assert_eq!(options.out, Some(PathBuf::from("o")));
        // No access key style or plural forms: nothing is guessed.
        let no_keys = parse_args(&args(&["xx", "--native", "X", "--plural", "single"]));
        assert!(no_keys.is_err());
        let no_plural = parse_args(&args(&["xx", "--native", "X", "--keys", "in-word"]));
        assert!(no_plural.is_err());
        assert!(parse_args(&args(&["xx", "--bogus", "1"])).is_err());
    }

    #[test]
    fn refuses_a_language_that_is_there_or_whose_names_are_taken() {
        let base = [
            "--native", "Xxish", "--keys", "in-word", "--plural", "single",
        ];
        let with = |code: &str, system: &str, native: &str| {
            let mut list = vec![code, "--system", system];
            list.extend(base);
            list[4] = native;
            let (new, _) = parse_args(&args(&list)).unwrap();
            validate(&new)
        };
        assert!(with("xx", "xx", "Xxish").is_ok());
        assert!(with("zh-CN", "xx", "Xxish").is_err(), "a language of the list");
        assert!(with("en", "xx", "Xxish").is_err());
        assert!(with("xx", "zh", "Xxish").is_err(), "Chinese's locale");
        assert!(with("xx", "xx", "English").is_err(), "English's name");
        assert!(with("xx", "XX", "Xxish").is_err(), "upper case");
        assert!(with("xx", "", "Xxish").is_err());
    }

    #[test]
    fn writes_an_entry_the_list_can_read() {
        let (new, _) = parse_args(&args(&[
            "xx",
            "--native",
            "Xxish",
            "--system",
            "xx",
            "--keys",
            "after-text",
            "--plural",
            "single",
            "--text-locale",
            "xx-XX",
        ]))
        .unwrap();
        let lib = format!("pub const LANGS: &[Lang] = &[\n{MARKER}\n];\n");
        let after = insert_entry(&lib, &new).unwrap();
        let want = "    Lang {
        code: \"xx\",
        native: \"Xxish\",
        system: &[\"xx\"],
        system_scripts: &[],
        keys: AccessKeys::AfterText,
        plural: Plural::Single,
        text_locale: Some(TextLocale {
            tag: \"xx-XX\",
            bare_counts: false,
        }),
        readme: false,
    },
";
        let expected = format!("pub const LANGS: &[Lang] = &[\n{want}{MARKER}\n];\n");
        assert_eq!(after, expected);
        assert!(insert_entry("no marker", &new).is_err());
    }

    #[test]
    fn puts_the_language_in_the_typos_rule_once() {
        let toml = "[default]\nextend-ignore-re = [\"(?m)^  (ja|de|th): .*$\"]\n";
        let once = patch_typos(toml, "vi").unwrap();
        assert!(once.contains("(ja|de|th|vi): .*$"), "{once}");
        assert_eq!(patch_typos(&once, "vi").unwrap(), once);
        assert!(patch_typos("nothing", "vi").is_err());
    }

    /// The whole of it on made-up files: the entry, the line in `.typos.toml`, what is taken from
    /// their translations, and the file left for the translator.
    #[test]
    fn adds_a_language_fills_what_it_can_and_leaves_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("crates/lang/src")).unwrap();
        std::fs::create_dir_all(root.join("crates/x/locales")).unwrap();
        std::fs::write(
            root.join("crates/lang/src/lib.rs"),
            format!("pub const LANGS: &[Lang] = &[\n{MARKER}\n];\n"),
        )
        .unwrap();
        std::fs::write(
            root.join(".typos.toml"),
            "extend-ignore-re = [\"(?m)^  (ja|de): .*$\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/x/locales/x.yml"),
            "_version: 2\na.one:\n  en: One\n  zh-TW: 一\na.two:\n  en: \"Hi %{name}\"\n  zh-TW: 你好\n\
             a.three:\n  en: Three\n  zh-TW: 三\n",
        )
        .unwrap();
        let files = root.join("theirs");
        write_test_resw(
            &files.join("en-US"),
            &[("A", "One"), ("B", "Hi {0}"), ("C", "Three")],
        );
        // Theirs for "Three" drops nothing, but one of ours has a variable theirs lacks.
        write_test_resw(
            &files.join("xx-XX"),
            &[("A", "Eins"), ("B", "Hallo {0}"), ("C", "Drei")],
        );
        let out = root.join("todo.tsv");
        let said = run(
            root,
            &args(&[
                "xx",
                "--native",
                "Xxish",
                "--system",
                "xx",
                "--keys",
                "in-word",
                "--plural",
                "one-other",
                "--files",
                files.to_str().unwrap(),
                "--out",
                out.to_str().unwrap(),
                "--with",
                "zh-TW",
            ]),
        )
        .unwrap();
        let lib = std::fs::read_to_string(root.join("crates/lang/src/lib.rs")).unwrap();
        assert!(lib.contains("code: \"xx\"") && lib.contains(MARKER));
        let typos = std::fs::read_to_string(root.join(".typos.toml")).unwrap();
        assert!(typos.contains("(ja|de|xx): .*$"));
        let yml = std::fs::read_to_string(root.join("crates/x/locales/x.yml")).unwrap();
        assert!(yml.contains("  zh-TW: 一\n  xx: Eins\n"), "{yml}");
        assert!(yml.contains("  zh-TW: 三\n  xx: Drei\n"), "{yml}");
        assert!(
            !yml.contains("Hallo"),
            "their {{0}} is not our %{{name}}: {yml}"
        );
        let todo = std::fs::read_to_string(&out).unwrap();
        let rows: Vec<&str> = todo.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(rows, ["a.two\tHi %{name}\t你好"], "{todo}");
        assert!(
            todo.starts_with("# Translating Arke into Xxish (xx)."),
            "{todo}"
        );
        assert!(said.contains("2 texts taken from Files"), "{said}");
        assert!(said.contains("1 texts to translate"), "{said}");
        let sources =
            std::fs::read_to_string(root.join("tools/xtask/i18n/from_files.tsv")).unwrap();
        assert_eq!(sources, "xx\ta.one\nxx\ta.three\n");
    }
}

}

mod checks {
//! What is wrong with a translation: the checks `merge` makes before it writes anything, and
//! `cargo xtask i18n check` (and the test over every language) makes over the locale files.
//!
//! A text is checked against the English one of its key:
//!
//! - it isn't empty (unless the English text is blank too: `confirm.gap`);
//! - it has the same `%{variables}`, no fewer and no more. The one exception is on purpose: a
//!   language without plural forms (`arke_lang::Plural::Single`) says `%{count}` in its `_one`
//!   text, where the English one writes "1 file";
//! - it has the same number of line breaks;
//! - an access key (`access.*`) is one character: a letter or digit, or `-` for none, and for a
//!   language that writes the key after the text, as `(C)`, a Latin one.
//!
//! That the key is a letter of the row's own words, and that no two rows of a menu share one, is
//! checked with the menus' table, which is in the app: `explorer::menu::access::access_tests`.

use arke_lang::{AccessKeys, Lang, Plural};

use super::placeholders;

/// What a language's entry in `arke_lang` says about how its texts are written. A copy of those
/// fields: a language `add` is just writing is not in the list yet.
#[derive(Clone, Copy, Debug)]
pub(super) struct Rules {
    pub(super) plural: Plural,
    pub(super) keys: AccessKeys,
}

impl From<&Lang> for Rules {
    fn from(lang: &Lang) -> Self {
        Self {
            plural: lang.plural,
            keys: lang.keys,
        }
    }
}

/// What is wrong with `text`, the text of `key` in a language written by `rules`, whose English
/// text is `en`; nothing when it is fine.
pub(super) fn problems(key: &str, rules: Rules, en: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    if text.trim().is_empty() && !en.trim().is_empty() {
        found.push("is empty".to_owned());
    }
    let want = placeholders(en);
    let have = placeholders(text);
    // `%{count}` in the `_one` text of a language that has one form for every number.
    // (`_trash` is the Linux wording of a key: `confirm.no_bin_others_one_trash`.)
    let one_form =
        (key.ends_with("_one") || key.ends_with("_one_trash")) && rules.plural == Plural::Single;
    for name in want.difference(&have) {
        found.push(format!("lacks {name}"));
    }
    for name in have.difference(&want) {
        if !(one_form && *name == "%{count}") {
            found.push(format!("has {name}, which the English text doesn't"));
        }
    }
    let (breaks, want_breaks) = (text.matches('\n').count(), en.matches('\n').count());
    if breaks != want_breaks {
        found.push(format!(
            "has {breaks} line breaks, the English text has {want_breaks}"
        ));
    }
    if key.starts_with("access.") {
        found.extend(access_problem(rules, text));
    }
    found
}

/// What is wrong with `text` as an access key of a language written by `rules`.
fn access_problem(rules: Rules, text: &str) -> Option<String> {
    let mut chars = text.chars();
    let (Some(key), None) = (chars.next(), chars.next()) else {
        return Some(format!(
            "is {text:?}: an access key is one character, or - for none"
        ));
    };
    if key == '-' {
        return None;
    }
    if rules.keys == AccessKeys::AfterText && !key.is_ascii_alphanumeric() {
        return Some(format!(
            "is {key:?}: written after the text as ({key}), it has to be a Latin letter"
        ));
    }
    (!key.is_alphanumeric()).then(|| format!("is {key:?}, not a letter or digit (or - for none)"))
}

/// What a translator may want to look at in `text` but isn't wrong: a full stop that the English
/// text doesn't have.
pub(super) fn warnings(en: &str, text: &str) -> Vec<String> {
    let stop = |s: &str| s.trim_end().ends_with(['.', '。']);
    if stop(text) && !stop(en) {
        vec!["ends with a full stop, the English text doesn't".to_owned()]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a failing test should stop right there")]
mod tests {
    use super::*;

    /// A language whose menus underline a letter of the words and that counts in two forms, as
    /// German does: the Western rules, tested without shipping the language.
    const WITH_WORDS: Lang = Lang {
        code: "xx",
        native: "Xxish",
        system: &["xx"],
        system_scripts: &[],
        keys: AccessKeys::InWord,
        plural: Plural::OneOther,
        text_locale: None,
        readme: false,
    };

    /// A language that writes its access keys after the text and has one form for every number, as
    /// Chinese does.
    const AFTER_THE_TEXT: Lang = Lang {
        code: "xy",
        native: "Xyish",
        system: &["xy"],
        system_scripts: &[],
        keys: AccessKeys::AfterText,
        plural: Plural::Single,
        text_locale: None,
        readme: false,
    };

    fn lang(code: &str) -> Rules {
        match code {
            "de" | "ru" => Rules::from(&WITH_WORDS),
            _ => Rules::from(&AFTER_THE_TEXT),
        }
    }

    #[test]
    fn a_text_has_the_variables_and_line_breaks_of_the_english_one() {
        let de = lang("de");
        assert!(problems("a.b", de, "Hi %{name}", "Hallo %{name}").is_empty());
        let lacks = problems("a.b", de, "Hi %{name}", "Hallo");
        assert_eq!(lacks, ["lacks %{name}"]);
        let stray = problems("a.b", de, "Hi", "Hallo %{who}");
        assert_eq!(stray, ["has %{who}, which the English text doesn't"]);
        let breaks = problems("a.b", de, "One\nTwo", "Eins Zwei");
        assert_eq!(breaks, ["has 0 line breaks, the English text has 1"]);
        // %USERPROFILE% has no braces and is not a variable.
        assert!(problems("a.b", de, "Type %USERPROFILE%", "Tippe %USERPROFILE%").is_empty());
    }

    #[test]
    fn a_text_is_not_empty_unless_the_english_one_is_blank() {
        let de = lang("de");
        assert_eq!(problems("a.b", de, "Open", " "), ["is empty"]);
        assert!(problems("confirm.gap", de, " ", "").is_empty());
    }

    /// A language with one form for every number says `%{count}` in the `_one` text, where the
    /// English one says "1 file"; one with two forms may not.
    #[test]
    fn count_in_a_one_text_is_for_the_languages_without_plural_forms() {
        let (ja, de) = (lang("ja"), lang("de"));
        assert!(problems("x.done_one", ja, "1 file", "%{count} 個").is_empty());
        let other = problems("x.done_other", ja, "%{count} files", "個");
        assert_eq!(other, ["lacks %{count}"]);
        let two_forms = problems("x.done_one", de, "1 Datei", "%{count} Datei");
        assert_eq!(two_forms.len(), 1);
    }

    #[test]
    fn an_access_key_is_one_letter_or_a_dash() {
        let (de, ja) = (lang("de"), lang("ja"));
        assert!(problems("access.copy", de, "C", "K").is_empty());
        assert!(problems("access.copy", de, "C", "-").is_empty());
        assert!(problems("access.copy", lang("ru"), "C", "К").is_empty());
        assert_eq!(problems("access.copy", de, "C", "Ko").len(), 1);
        assert_eq!(problems("access.copy", de, "C", "").len(), 2);
        assert_eq!(problems("access.copy", de, "C", "(").len(), 1);
        // After the text it is a Latin letter, as `(C)` is typed on any keyboard.
        assert!(problems("access.copy", ja, "C", "C").is_empty());
        assert_eq!(problems("access.copy", ja, "C", "コ").len(), 1);
    }

    #[test]
    fn a_full_stop_the_english_text_lacks_is_a_warning() {
        assert_eq!(warnings("Open", "Öffnen.").len(), 1);
        assert_eq!(warnings("Open", "開く。").len(), 1);
        assert!(warnings("Done.", "Fertig.").is_empty());
        assert!(warnings("Open", "Öffnen").is_empty());
        assert!(warnings("Done.", "Fertig").is_empty());
    }
}

}

mod places {
//! The places that list Arke's languages and can't be made from the list in `arke_lang`, each
//! checked against it. A new language that one of them lacks is reported by name, here and in
//! `cargo xtask i18n check`, instead of being found by a user.
//!
//! - **The README.** A language with `readme: true` has a README: the first one has `README.md`
//!   (this build's is in Simplified Chinese), a further language `README.<code>.md`, and with more
//!   than one every README's language line links to all of them, its own in bold. The README is a
//!   document someone writes, not a text the tool can make.
//! - **`.typos.toml`.** The rule that stops the spell checker from reading the locale files'
//!   lines lists every language but English (which it should check). `cargo xtask i18n add`
//!   writes the line.
//! - **The changelogs.** Release notes are written in `arke_notes::LANGS` only: English and the
//!   two Chinese ones, a decision of its own that a new UI language doesn't change. They have to
//!   be languages of the list.
//! - **The Windows Explorer menu words, the access letters of each menu row** are texts, not
//!   places: they are in `locales/menus.yml` and checked with the menus' table by the app's
//!   `access_tests`.

use std::path::Path;

use anyhow::{Context as _, Result};
use arke_lang::LANGS;

/// Languages the `.typos.toml` rule leaves out, and why: English is the one it should check.
const NOT_IN_TYPOS: [&str; 1] = ["en"];

fn read(root: &Path, name: &str) -> Result<String> {
    std::fs::read_to_string(root.join(name)).with_context(|| name.to_owned())
}

/// What is wrong in the places that list the languages, none when they agree with the list.
pub(super) fn problems(root: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    readmes(root, &mut found);
    typos(root, &mut found)?;
    changelogs(&mut found);
    Ok(found)
}

/// The README of a language: the first language that has one owns `README.md`.
fn readme_name(code: &str) -> String {
    if LANGS.iter().find(|lang| lang.readme).is_some_and(|l| l.code == code) {
        "README.md".to_owned()
    } else {
        format!("README.{code}.md")
    }
}

/// A language's link in the READMEs' language line, and its own, in bold.
fn link(code: &str, native: &str) -> String {
    format!("<a href=\"{}\">{native}</a>", readme_name(code))
}

fn bold(native: &str) -> String {
    format!("<b>{native}</b>")
}

fn readmes(root: &Path, found: &mut Vec<String>) {
    let with_readme: Vec<_> = LANGS.iter().filter(|lang| lang.readme).collect();
    for lang in LANGS {
        let name = readme_name(lang.code);
        let there = root.join(&name).is_file();
        let code = lang.code;
        if lang.readme && !there {
            found.push(format!(
                "{name}: {code} has `readme: true`, but the file isn't there"
            ));
        } else if !lang.readme && there {
            found.push(format!(
                "{name}: it is there, but {code} has `readme: false`"
            ));
        }
    }
    // A build with one README has no other language to link to: no language line to check.
    if with_readme.len() < 2 {
        return;
    }
    for lang in &with_readme {
        let name = readme_name(lang.code);
        let Ok(text) = read(root, &name) else {
            continue;
        };
        // The line of links to the READMEs: the others `<p align="center">` are the logo and
        // the badges.
        let is_line =
            |l: &&str| l.starts_with("<p align=\"center\">") && l.contains("href=\"README");
        let Some(line) = text.lines().find(is_line) else {
            found.push(format!("{name}: no line of links to the READMEs"));
            continue;
        };
        for other in &with_readme {
            let want = if other.code == lang.code {
                bold(other.native)
            } else {
                link(other.code, other.native)
            };
            if !line.contains(&want) {
                found.push(format!("{name}: the language line lacks {want}"));
            }
        }
        let shown = line.matches(" · ").count() + 1;
        if shown != with_readme.len() {
            found.push(format!(
                "{name}: the language line has {shown} languages, the list has {}",
                with_readme.len()
            ));
        }
    }
}

fn typos(root: &Path, found: &mut Vec<String>) -> Result<()> {
    let text = read(root, ".typos.toml")?;
    let start = "(?m)^  (";
    let Some(from) = text.find(start).map(|at| at + start.len()) else {
        found.push(".typos.toml: no rule that skips the locale files' language lines".to_owned());
        return Ok(());
    };
    let list = text[from..].split("): ").next().unwrap_or_default();
    let listed: Vec<&str> = list.split('|').collect();
    for lang in LANGS {
        let skipped = !NOT_IN_TYPOS.contains(&lang.code);
        if skipped != listed.contains(&lang.code) {
            found.push(format!(
                ".typos.toml: {} {} in the rule that skips the locale files' lines",
                lang.code,
                if skipped { "should be" } else { "shouldn't be" }
            ));
        }
    }
    for name in listed {
        if arke_lang::find(name).is_none() {
            found.push(format!(".typos.toml: {name} is not a language of the list"));
        }
    }
    Ok(())
}

fn changelogs(found: &mut Vec<String>) {
    for code in arke_notes::LANGS {
        if arke_lang::find(code).is_none() {
            found.push(format!(
                "arke_notes::LANGS: {code} is not a language of the list"
            ));
        }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a failing test should stop right there")]
mod tests {
    use super::*;

    /// A tree with just the files this reads, in the shape the repository has them.
    fn tree(readme_line: &str, typos: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        for lang in LANGS.iter().filter(|lang| lang.readme) {
            let own = readme_line.replace(&link(lang.code, lang.native), &bold(lang.native));
            write(&readme_name(lang.code), &own);
        }
        write(".typos.toml", typos);
        dir
    }

    fn line() -> String {
        let links: Vec<String> = LANGS
            .iter()
            .filter(|lang| lang.readme)
            .map(|lang| link(lang.code, lang.native))
            .collect();
        format!("<p align=\"center\">{}</p>", links.join(" · "))
    }

    fn typos_rule() -> String {
        let listed: Vec<&str> = LANGS
            .iter()
            .map(|lang| lang.code)
            .filter(|code| !NOT_IN_TYPOS.contains(code))
            .collect();
        format!(
            "extend-ignore-re = [\"(?m)^  ({}): .*$\"]\n",
            listed.join("|")
        )
    }

    #[test]
    fn a_tree_that_follows_the_list_has_no_problems() {
        let dir = tree(&line(), &typos_rule());
        assert_eq!(problems(dir.path()).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn names_the_place_that_lacks_a_language() {
        let typos = typos_rule().replace("zh-CN", "");
        let dir = tree(&line(), &typos);
        let found = problems(dir.path()).unwrap();
        let has = |start: &str| found.iter().any(|p| p.contains(start));
        assert!(has(".typos.toml: zh-CN should be"), "{found:?}");
        // A README for a language that says it has none.
        if let Some(none) = LANGS.iter().find(|lang| !lang.readme) {
            std::fs::write(dir.path().join(readme_name(none.code)), "x").unwrap();
            let found = problems(dir.path()).unwrap();
            assert!(
                found.iter().any(|p| p.contains("`readme: false`")),
                "{found:?}"
            );
        }
    }
}

}

mod resw {
//! Another project's translations, read from `.resw` files in a folder on this disk.
//!
//! Files (files-community/Files, MIT) keeps its texts as `Strings/<language>/Resources.resw`.
//! Nothing is downloaded: `--files <dir>` names a folder where a checkout of those files already
//! is, `<dir>/en-US/Resources.resw` for their English and `<dir>/<language folder>/Resources.resw`
//! for the language being added. Only where Arke's English text is, word for word, their English
//! text is their translation taken: the same words in the same program, not a guess at what ours
//! should be. The rest becomes the glossary at the top of the file to translate.
//!
//! Their license is in `THIRD_PARTY_NOTICES.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};

/// Most terms a glossary lists.
const GLOSSARY_MAX: usize = 150;

/// Fewest of Arke's English texts a term has to be in to be worth a line of the glossary.
const GLOSSARY_MIN_TEXTS: usize = 3;

/// The texts of a `.resw` file, by name.
type Texts = BTreeMap<String, String>;

/// Their English and their texts in one language.
pub(super) struct Source {
    en: Texts,
    other: Texts,
}

/// The texts of `.resw` file `xml`, by name: the `<value>` of each `<data name="...">`.
pub(super) fn parse(xml: &str) -> Result<Texts> {
    let xml = xml.replace("\r\n", "\n");
    let mut texts = Texts::new();
    let mut rest = xml.as_str();
    while let Some(at) = rest.find("<data") {
        let after = &rest[at + "<data".len()..];
        // `<data` and then a space: not `<database>`.
        if !after.starts_with(char::is_whitespace) {
            rest = after;
            continue;
        }
        let tag_end = after
            .find('>')
            .ok_or_else(|| anyhow!("a <data> tag is never closed"))?;
        let (tag, body) = (&after[..tag_end], &after[tag_end + 1..]);
        if tag.trim_end().ends_with('/') {
            rest = body;
            continue;
        }
        let close = body
            .find("</data>")
            .ok_or_else(|| anyhow!("a <data> element is never closed"))?;
        let name = attribute(tag, "name");
        let value = element(&body[..close], "value");
        rest = &body[close + "</data>".len()..];
        if let (Some(name), Some(value)) = (name, value) {
            texts.insert(name, value);
        }
    }
    Ok(texts)
}

/// The value of attribute `name` in the text of a start tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(at) = tag[from..].find(name) {
        let start = from + at;
        let after = tag[start + name.len()..].trim_start();
        if tag[..start].ends_with(char::is_whitespace)
            && let Some(value) = after.strip_prefix('=')
        {
            let value = value.trim_start();
            let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
            let inner = &value[1..];
            return Some(unescape(&inner[..inner.find(quote)?]));
        }
        from = start + name.len();
    }
    None
}

/// The text of the first element `name` in `body`; `None` for an empty one (`<value />`).
fn element(body: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let inner = &body[body.find(&open)? + open.len()..];
    let inner = &inner[..inner.find(&format!("</{name}>"))?];
    let cdata = inner
        .strip_prefix("<![CDATA[")
        .and_then(|text| text.strip_suffix("]]>"));
    Some(cdata.map_or_else(|| unescape(inner), str::to_owned))
}

/// `text` with XML's character references (`&amp;`, `&#10;`, `&#x1F;`) read.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let read = after
            .find(';')
            .and_then(|end| reference(&after[..end]).map(|c| (c, end)));
        if let Some((c, end)) = read {
            out.push(c);
            rest = &after[end + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// The character a reference (the part between `&` and `;`) stands for.
fn reference(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

/// The subfolders of `dir`, by name.
fn folders(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| dir.display().to_string())? {
        let entry = entry?;
        if entry.path().is_dir() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// The folder of `dir` that holds the texts of language `code`: `named` when it is given, else
/// the one called as the code, else the only one that starts with its language (`vi` for
/// `vi-VN`).
fn language_folder(dir: &Path, code: &str, named: Option<&str>) -> Result<PathBuf> {
    if let Some(name) = named {
        let path = dir.join(name);
        if path.is_dir() {
            return Ok(path);
        }
        bail!("{} has no folder {name}", dir.display());
    }
    let all = folders(dir)?;
    if let Some(name) = all.iter().find(|name| name.eq_ignore_ascii_case(code)) {
        return Ok(dir.join(name));
    }
    let primary = code.split('-').next().unwrap_or(code).to_ascii_lowercase();
    let prefix = format!("{primary}-");
    let near: Vec<&str> = all
        .iter()
        .map(String::as_str)
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            lower == primary || lower.starts_with(&prefix)
        })
        .collect();
    match near.as_slice() {
        [name] => Ok(dir.join(name)),
        [] => bail!(
            "{} has no folder for {code}: pass the folder's name with --files-folder (it has {})",
            dir.display(),
            all.join(", ")
        ),
        many => bail!(
            "{} has several folders for {code} ({}): pass the one with --files-folder",
            dir.display(),
            many.join(", ")
        ),
    }
}

/// The `.resw` file in `folder`: `Resources.resw`, or the only one there is.
fn resw_in(folder: &Path) -> Result<PathBuf> {
    let standard = folder.join("Resources.resw");
    if standard.is_file() {
        return Ok(standard);
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).with_context(|| folder.display().to_string())? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("resw"))
        {
            found.push(path);
        }
    }
    let [only] = found.as_slice() else {
        bail!("{} has no Resources.resw", folder.display());
    };
    Ok(only.clone())
}

fn read(folder: &Path) -> Result<Texts> {
    let file = resw_in(folder)?;
    let xml = std::fs::read_to_string(&file).with_context(|| file.display().to_string())?;
    parse(&xml).with_context(|| file.display().to_string())
}

impl Source {
    /// The texts under `dir`: their English (`en-US`) and the language `code`, whose folder is
    /// `named` or found by its name.
    pub(super) fn load(dir: &Path, code: &str, named: Option<&str>) -> Result<Self> {
        let en = language_folder(dir, "en-US", None).context("their English texts")?;
        let other = language_folder(dir, code, named)?;
        Ok(Self {
            en: read(&en)?,
            other: read(&other)?,
        })
    }

    /// Their translations by their English text: each English text with every different
    /// translation it has (an English word can be two strings of theirs).
    fn by_english(&self) -> BTreeMap<&str, Vec<&str>> {
        let mut by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (name, english) in &self.en {
            let Some(text) = self.other.get(name).filter(|text| !text.trim().is_empty()) else {
                continue;
            };
            let known = by.entry(english.as_str()).or_default();
            if !known.contains(&text.as_str()) {
                known.push(text);
            }
        }
        by
    }

    /// Their translation of each of `ours` (key and English text) whose English text is theirs
    /// word for word and has one translation. Also how many were left out for having several.
    pub(super) fn matching<'a>(
        &self,
        ours: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (BTreeMap<String, String>, usize) {
        let by = self.by_english();
        let mut found = BTreeMap::new();
        let mut several = 0;
        for (key, english) in ours {
            match by.get(english).map(Vec::as_slice) {
                Some([only]) => {
                    found.insert(key.to_owned(), (*only).to_owned());
                }
                Some([_, _, ..]) => several += 1,
                _ => {}
            }
        }
        (found, several)
    }

    /// Their terms that Arke's English texts use, with their translation: for the translator of
    /// the rest to say the same word for the same thing. A term is a short English text of theirs
    /// (a word or three) that is, as a whole word, in at least a few of `ours`; the most used
    /// come first.
    pub(super) fn glossary<'a>(
        &self,
        ours: impl IntoIterator<Item = &'a str>,
    ) -> Vec<(String, String)> {
        let lowered: Vec<String> = ours.into_iter().map(str::to_lowercase).collect();
        let mut terms: Vec<(usize, String, String)> = Vec::new();
        let mut seen = BTreeSet::new();
        for (english, translations) in self.by_english() {
            let term = english.trim().trim_end_matches(['…', ':', '.']).trim();
            let usable = (3..=30).contains(&term.chars().count())
                && term.split_whitespace().count() <= 3
                && term.chars().any(char::is_alphabetic)
                && !term.contains(['%', '{', '\n']);
            if !usable || !seen.insert(term.to_lowercase()) {
                continue;
            }
            let needle = term.to_lowercase();
            let uses = lowered
                .iter()
                .filter(|text| has_word(text, &needle))
                .count();
            if uses >= GLOSSARY_MIN_TEXTS {
                let said: Vec<&str> = translations
                    .iter()
                    .map(|t| t.trim().trim_end_matches(['…', ':', '.']).trim())
                    .take(2)
                    .collect();
                terms.push((uses, term.to_owned(), said.join(" / ")));
            }
        }
        terms.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        terms.truncate(GLOSSARY_MAX);
        terms
            .into_iter()
            .map(|(_, term, said)| (term, said))
            .collect()
    }
}

/// Whether `needle` is in `hay` as a whole word or phrase: not inside a longer word.
fn has_word(hay: &str, needle: &str) -> bool {
    hay.match_indices(needle).any(|(at, _)| {
        let before = hay[..at].chars().next_back();
        let after = hay[at + needle.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// A `.resw` file of `texts`, as theirs are written (for tests).
#[cfg(test)]
pub(super) fn write_test_resw(folder: &Path, texts: &[(&str, &str)]) {
    use std::fmt::Write as _;
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<root>\n");
    for (name, value) in texts {
        let _ = writeln!(xml, "<data name=\"{name}\"><value>{value}</value></data>");
    }
    xml.push_str("</root>\n");
    std::fs::create_dir_all(folder).unwrap_or_default();
    std::fs::write(folder.join("Resources.resw"), xml).unwrap_or_default();
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a failing test should stop right there")]
mod tests {
    use super::*;

    #[test]
    fn reads_names_values_and_character_references() {
        let xml = "<?xml version=\"1.0\"?>\r\n<root>\r\n\
            <resheader name=\"version\"><value>2.0</value></resheader>\r\n\
            <data name=\"Open\" xml:space=\"preserve\">\r\n  <value>Open &amp; run</value>\r\n\
              <comment>c</comment>\r\n</data>\r\n\
            <data name='Two' ><value>a&#10;b &#x41; &quot;q&quot;</value></data>\r\n\
            <data name=\"Cdata\"><value><![CDATA[x < y]]></value></data>\r\n\
            <data name=\"Empty\"><value /></data>\r\n\
            <database name=\"No\"><value>no</value></database>\r\n\
            </root>";
        let texts = parse(xml).unwrap();
        assert_eq!(texts["Open"], "Open & run");
        assert_eq!(texts["Two"], "a\nb A \"q\"");
        assert_eq!(texts["Cdata"], "x < y");
        assert!(!texts.contains_key("Empty") && !texts.contains_key("No"));
        assert!(!texts.contains_key("version"));
        assert!(parse("<data name=\"x\"><value>a</value>").is_err());
    }

    fn folder(root: &Path, name: &str, texts: &[(&str, &str)]) {
        write_test_resw(&root.join(name), texts);
    }

    /// Only an English text that is theirs word for word takes their translation: not one that
    /// differs by a letter, one they translate two ways, or an empty one.
    #[test]
    fn takes_their_translation_only_where_the_english_text_is_the_same() {
        let dir = tempfile::tempdir().unwrap();
        folder(
            dir.path(),
            "en-US",
            &[
                ("A", "Open"),
                ("B", "Rename"),
                ("C", "Copy"),
                ("D", "Copy"),
                ("E", "Delete"),
            ],
        );
        folder(
            dir.path(),
            "xx-XX",
            &[
                ("A", "Mở"),
                ("B", "Đổi tên"),
                ("C", "Sao chép"),
                ("D", "Chép"),
                ("E", " "),
            ],
        );
        let source = Source::load(dir.path(), "xx", None).unwrap();
        let ours = [
            ("k.open", "Open"),
            ("k.open_with", "Open with"),
            ("k.rename", "Rename"),
            ("k.copy", "Copy"),
            ("k.delete", "Delete"),
            ("k.lower", "open"),
        ];
        let (found, several) = source.matching(ours);
        assert_eq!(found["k.open"], "Mở");
        assert_eq!(found["k.rename"], "Đổi tên");
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(several, 1, "Copy is two texts of theirs");
    }

    #[test]
    fn finds_the_folder_of_a_language_or_asks() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["en-US", "vi-VN", "zh-Hans", "zh-Hant", "pt-BR"] {
            folder(dir.path(), name, &[("A", "x")]);
        }
        let find = |code: &str, named: Option<&str>| language_folder(dir.path(), code, named);
        assert!(find("vi", None).unwrap().ends_with("vi-VN"));
        assert!(find("pt-BR", None).unwrap().ends_with("pt-BR"));
        assert!(find("PT-br", None).unwrap().ends_with("pt-BR"));
        assert!(find("zh-CN", Some("zh-Hans")).unwrap().ends_with("zh-Hans"));
        let two = find("zh-CN", None).unwrap_err().to_string();
        assert!(two.contains("zh-Hans, zh-Hant"), "{two}");
        let none = find("th", None).unwrap_err().to_string();
        assert!(none.contains("--files-folder"), "{none}");
        assert!(find("th", Some("th-TH")).is_err());
    }

    #[test]
    fn the_glossary_lists_their_terms_that_our_texts_use() {
        let dir = tempfile::tempdir().unwrap();
        folder(
            dir.path(),
            "en-US",
            &[
                ("A", "Folder"),
                ("B", "Open..."),
                ("C", "Zebra"),
                ("D", "Pin"),
                ("E", "Name"),
            ],
        );
        folder(
            dir.path(),
            "xx-XX",
            &[
                ("A", "Thư mục"),
                ("B", "Mở..."),
                ("C", "Ngựa vằn"),
                ("D", "Ghim"),
                ("E", "Tên"),
            ],
        );
        let source = Source::load(dir.path(), "xx", None).unwrap();
        let ours = [
            "New folder",
            "Folder options",
            "Open the folder",
            "Open",
            "Open in a tab",
            "Open with",
            "Pinned",
            "File name",
        ];
        let glossary = source.glossary(ours);
        // "Open" (four texts) and "Folder" (three): not "Zebra" (none), "Pin" (inside "Pinned" is
        // not a word) or "Name" (one).
        let open = ("Open".to_owned(), "Mở".to_owned());
        let folder = ("Folder".to_owned(), "Thư mục".to_owned());
        assert_eq!(glossary, [open, folder]);
    }
}

}


/// The texts that came from another project's translations, as `lang<TAB>key` lines.
const SOURCES: &str = "tools/xtask/i18n/from_files.tsv";

/// Stands for a newline in the flat files.
const NEWLINE: char = '⏎';

/// Who wrote the texts `merge_with` takes in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// A person: what a translated file holds.
    Translator,
    /// Another project's translation of the same English text (`resw.rs`).
    Files,
}

/// What `merge_with` did.
struct Merged {
    /// How many texts it wrote.
    written: usize,
    /// What isn't wrong but is worth a look.
    warnings: Vec<String>,
}

/// One key of a locale file.
#[derive(Debug)]
struct Entry {
    key: String,
    /// `(language, decoded text)` in file order.
    langs: Vec<(String, String)>,
    /// Index into the file's lines of each of `langs`' lines (comments or blank lines may sit
    /// between them).
    at: Vec<usize>,
    /// Index into the file's lines of the first line after this key's language lines.
    end: usize,
}

impl Entry {
    fn text(&self, lang: &str) -> Option<&str> {
        self.langs
            .iter()
            .find(|(l, _)| l == lang)
            .map(|(_, t)| t.as_str())
    }
}

/// Parses a locale file's lines into its keys. Anything that isn't a comment, blank line,
/// `_version`, key or `  lang: value` line is an error, so the editor can't silently skip text.
fn parse(lines: &[&str]) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with('#')
            || line.starts_with("_version")
            || line.trim().is_empty()
        {
            continue;
        }
        if let Some(rest) = line.strip_prefix("  ") {
            let entry = entries
                .last_mut()
                .ok_or_else(|| anyhow!("line {}: text before any key", i + 1))?;
            let (lang, value) = rest
                .split_once(':')
                .ok_or_else(|| anyhow!("line {}: expected `lang: text`", i + 1))?;
            ensure!(
                !lang.is_empty() && !lang.contains(' '),
                "line {}: bad language",
                i + 1
            );
            entry.langs.push((
                lang.to_owned(),
                decode(value.trim_start()).with_context(|| format!("line {}", i + 1))?,
            ));
            entry.at.push(i);
            entry.end = i + 1;
        } else if let Some(key) = line.strip_suffix(':') {
            entries.push(Entry {
                key: key.to_owned(),
                langs: Vec::new(),
                at: Vec::new(),
                end: i + 1,
            });
        } else {
            bail!("line {}: unexpected `{line}`", i + 1);
        }
    }
    Ok(entries)
}

/// The text of a YAML scalar: plain, `"double"` (with `\\ \" \n \t \uXXXX`) or `'single'`.
fn decode(value: &str) -> Result<String> {
    if let Some(inner) = value.strip_prefix('\'') {
        let inner = inner
            .strip_suffix('\'')
            .ok_or_else(|| anyhow!("unterminated quote"))?;
        return Ok(inner.replace("''", "'"));
    }
    let Some(inner) = value.strip_prefix('"') else {
        return Ok(value.to_owned());
    };
    let inner = inner
        .strip_suffix('"')
        .ok_or_else(|| anyhow!("unterminated quote"))?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(c @ ('\\' | '"' | '/')) => out.push(c),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                let c = u32::from_str_radix(&hex, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or_else(|| anyhow!("bad \\u escape"))?;
                out.push(c);
            }
            other => bail!("unsupported escape \\{}", other.unwrap_or(' ')),
        }
    }
    Ok(out)
}

/// Text a YAML parser may read as a number or date: `0x1F`, `0o17`, `1_000`, `1e3`, `10:30`,
/// `2026-11-12`. Anything starting with a digit made only of such characters.
fn number_like(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit())
        && text.chars().all(|c| {
            c.is_ascii_hexdigit()
                || matches!(
                    c,
                    'x' | 'X' | 'o' | 'O' | 't' | 'T' | '_' | '.' | '+' | '-' | ':'
                )
        })
}

/// A YAML scalar for `text`: plain when that reads back as the same string, double-quoted
/// otherwise.
fn encode(text: &str) -> String {
    const WORDS: [&str; 10] = [
        "y", "n", "yes", "no", "on", "off", "true", "false", "null", "~",
    ];
    let first = text.chars().next();
    let plain = first.is_some_and(char::is_alphanumeric)
        && !text.ends_with(' ')
        && !text.ends_with(':')
        && !text.contains(": ")
        && !text.contains(" #")
        && !text.contains(['"', '\'', '\\', '\n', '\t'])
        && !WORDS.contains(&text.to_ascii_lowercase().as_str())
        && text.parse::<f64>().is_err()
        && !number_like(text);
    if plain {
        return text.to_owned();
    }
    let mut out = String::from('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The `%{name}` placeholders of a text.
fn placeholders(text: &str) -> BTreeSet<&str> {
    let mut found = BTreeSet::new();
    let mut rest = text;
    while let Some(start) = rest.find("%{") {
        let Some(len) = rest[start..].find('}') else {
            break;
        };
        found.insert(&rest[start..=start + len]);
        rest = &rest[start + len + 1..];
    }
    found
}

/// The locale files under `crates/*/locales/`, sorted.
fn locale_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for krate in std::fs::read_dir(root.join("crates")).context("crates/")? {
        let dir = krate?.path().join("locales");
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in read {
            let path = file?.path();
            if path.extension().is_some_and(|e| e == "yml") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn read_lines(path: &Path) -> Result<(String, String)> {
    let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    Ok((text, eol.to_owned()))
}

fn flat(text: &str) -> String {
    text.replace('\n', &NEWLINE.to_string())
}

fn unflat(text: &str) -> String {
    text.replace(NEWLINE, "\n")
}

/// That `lang` can be a language of the locale files: a code, and not the English they start from.
fn check_lang(lang: &str) -> Result<()> {
    ensure!(
        !lang.is_empty()
            && lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && lang != arke_lang::FALLBACK,
        "`{lang}` is not a language to add (use a code like vi or pt-BR)"
    );
    Ok(())
}

/// How the texts of `lang`, a language of `crates/lang`, are written.
fn listed(lang: &str) -> Result<Rules> {
    check_lang(lang)?;
    arke_lang::find(lang).map(Rules::from).ok_or_else(|| {
        anyhow!(
            "`{lang}` is not in crates/lang/src/lib.rs yet: `cargo xtask i18n add {lang} ...` \
             adds it"
        )
    })
}

/// Every key of the locale files, with its texts.
fn all_entries(root: &Path) -> Result<Vec<Entry>> {
    let mut all = Vec::new();
    for path in locale_files(root)? {
        let (text, _) = read_lines(&path)?;
        all.extend(parse(&text.lines().collect::<Vec<_>>())?);
    }
    Ok(all)
}

/// Every key and its English text.
fn english_texts(root: &Path) -> Result<Vec<(String, String)>> {
    let mut texts = Vec::new();
    for entry in all_entries(root)? {
        let en = entry
            .text(arke_lang::FALLBACK)
            .ok_or_else(|| anyhow!("{} has no English text", entry.key))?
            .to_owned();
        texts.push((entry.key, en));
    }
    Ok(texts)
}

/// `(lang, key)` of each text that came from another project's translations.
fn read_sources(root: &Path) -> Result<BTreeSet<(String, String)>> {
    let path = root.join(SOURCES);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(BTreeSet::new());
    };
    text.lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|line| {
            let (lang, key) = line
                .split_once('\t')
                .ok_or_else(|| anyhow!("{}: expected `lang<TAB>key`: {line}", path.display()))?;
            Ok((lang.to_owned(), key.to_owned()))
        })
        .collect()
}

/// Records where the `keys` of `lang` came from: from another project's translations
/// ([`Origin::Files`]), or from a translator, which takes them off the list.
fn record_sources<'a>(
    root: &Path,
    lang: &str,
    keys: impl IntoIterator<Item = &'a str>,
    origin: Origin,
) -> Result<()> {
    let mut sources = read_sources(root)?;
    let mut changed = false;
    for key in keys {
        let entry = (lang.to_owned(), key.to_owned());
        changed |= match origin {
            Origin::Files => sources.insert(entry),
            Origin::Translator => sources.remove(&entry),
        };
    }
    if !changed {
        return Ok(());
    }
    let path = root.join(SOURCES);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    }
    let mut text = String::new();
    for (lang, key) in &sources {
        let _ = writeln!(text, "{lang}\t{key}");
    }
    std::fs::write(&path, text).with_context(|| path.display().to_string())
}

/// How many texts a language has, and whose they are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Count {
    /// From another project's translations, and not changed since.
    from_files: usize,
    /// A translator's.
    translated: usize,
    /// None yet.
    missing: usize,
}

/// The count for `lang`, among `entries`.
fn count(entries: &[Entry], sources: &BTreeSet<(String, String)>, lang: &str) -> Count {
    let mut count = Count::default();
    for entry in entries
        .iter()
        .filter(|e| e.text(arke_lang::FALLBACK).is_some())
    {
        if entry.text(lang).is_none() {
            count.missing += 1;
        } else if sources.contains(&(lang.to_owned(), entry.key.clone())) {
            count.from_files += 1;
        } else {
            count.translated += 1;
        }
    }
    count
}

/// The table of what `rows` count.
fn format_counts(rows: &[(String, Count)]) -> String {
    let mut out = String::from("language  from Files  translated  missing\n");
    for (lang, count) in rows {
        let _ = writeln!(
            out,
            "{lang:<8}  {:>10}  {:>10}  {:>7}",
            count.from_files, count.translated, count.missing
        );
    }
    out
}

/// What `report` prints: every language but English.
fn report(root: &Path) -> Result<String> {
    let entries = all_entries(root)?;
    let sources = read_sources(root)?;
    let rows: Vec<(String, Count)> = arke_lang::codes()
        .filter(|code| *code != arke_lang::FALLBACK)
        .map(|code| (code.to_owned(), count(&entries, &sources, code)))
        .collect();
    Ok(format_counts(&rows))
}

/// The same for one language.
fn report_for(root: &Path, lang: &str) -> Result<String> {
    let entries = all_entries(root)?;
    let counts = count(&entries, &read_sources(root)?, lang);
    Ok(format_counts(&[(lang.to_owned(), counts)]))
}

/// Everything wrong in the locale files and the places that list the languages, by name.
fn check_all(root: &Path) -> Result<Vec<String>> {
    let mut found = check_texts(root)?;
    found.extend(places::problems(root)?);
    Ok(found)
}

/// What is wrong with the texts: each against the English one, which languages have none, and
/// which texts are said to be from Files and aren't there.
fn check_texts(root: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let entries = all_entries(root)?;
    let mut has_text = BTreeSet::new();
    for entry in &entries {
        let Some(en) = entry.text(arke_lang::FALLBACK) else {
            found.push(format!("{} has no English text", entry.key));
            continue;
        };
        for (lang, text) in entry.langs.iter().filter(|(l, _)| l != arke_lang::FALLBACK) {
            let Some(known) = arke_lang::find(lang) else {
                found.push(format!(
                    "{}: has a text in {lang}, which is not in crates/lang/src/lib.rs",
                    entry.key
                ));
                continue;
            };
            has_text.insert((lang.as_str(), entry.key.as_str()));
            let key = &entry.key;
            for problem in problems(key, Rules::from(known), en, text) {
                found.push(format!(
                    "{lang} {key}: {problem}\n  en: {en}\n  {lang}: {text}"
                ));
            }
        }
    }
    for code in arke_lang::codes().filter(|code| *code != arke_lang::FALLBACK) {
        if !has_text.iter().any(|(lang, _)| *lang == code) {
            found.push(format!(
                "{code} is in crates/lang/src/lib.rs, but has no text yet"
            ));
        }
    }
    for (lang, key) in read_sources(root)? {
        if !has_text.contains(&(lang.as_str(), key.as_str())) {
            found.push(format!(
                "{SOURCES}: {lang} {key} has no text to be from Files"
            ));
        }
    }
    Ok(found)
}

/// Per locale file, how many keys each language has.
fn status(root: &Path) -> Result<()> {
    for path in locale_files(root)? {
        let (text, _) = read_lines(&path)?;
        let entries = parse(&text.lines().collect::<Vec<_>>())?;
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (lang, _) in entries.iter().flat_map(|e| &e.langs) {
            *counts.entry(lang).or_default() += 1;
        }
        let name = path.file_name().map_or_default(|n| n.to_string_lossy());
        let langs: Vec<String> = counts.iter().map(|(l, n)| format!("{l} {n}")).collect();
        println!("{name}: {} keys; {}", entries.len(), langs.join(", "));
    }
    Ok(())
}

/// The flat file of keys without `lang`: `key TAB English [TAB context]`.
fn missing(root: &Path, lang: &str, context: Option<&str>) -> Result<String> {
    missing_text(root, lang, context, "")
}

/// [`missing`], with `preface` (comment lines) before the first line.
fn missing_text(root: &Path, lang: &str, context: Option<&str>, preface: &str) -> Result<String> {
    check_lang(lang)?;
    let mut out = String::from(preface);
    let _ = writeln!(
        out,
        "# key<TAB>English{}. Translate into {lang}; `{NEWLINE}` is a newline.",
        context.map_or_default(|c| format!("<TAB>{c}"))
    );
    for path in locale_files(root)? {
        let (text, _) = read_lines(&path)?;
        for entry in parse(&text.lines().collect::<Vec<_>>())? {
            if entry.text(lang).is_some() {
                continue;
            }
            let en = entry
                .text("en")
                .ok_or_else(|| anyhow!("{} has no English text", entry.key))?;
            let _ = write!(out, "{}\t{}", entry.key, flat(en));
            if let Some(c) = context {
                let _ = write!(out, "\t{}", flat(entry.text(c).unwrap_or_default()));
            }
            out.push('\n');
        }
    }
    Ok(out)
}

/// Inserts `translations` (key to text) as `lang` lines in the locale files. Returns how many
/// were written. The tests merge a language that may not be in `crates/lang` yet, with the rules
/// `add` gives one before it is: those of a Western language.
#[cfg(test)]
fn merge(root: &Path, lang: &str, translations: &BTreeMap<String, String>) -> Result<usize> {
    let merged = merge_with(
        root,
        lang,
        Rules::from(&TEST_LANG),
        translations,
        Origin::Translator,
    )?;
    Ok(merged.written)
}

/// A language the tests write texts in without shipping it.
#[cfg(test)]
const TEST_LANG: arke_lang::Lang = arke_lang::Lang {
    code: "xx",
    native: "Xxish",
    system: &["xx"],
    system_scripts: &[],
    keys: arke_lang::AccessKeys::InWord,
    plural: arke_lang::Plural::OneOther,
    text_locale: None,
    readme: false,
};

/// Inserts `translations` (key to text) as `lang` lines in the locale files, for a language
/// written by `rules` (`add` has them before the language is in the list) and texts of `origin`.
/// Every text is checked first (`checks.rs`): if one fails,
/// nothing is written, and the error says what is wrong with each.
fn merge_with(
    root: &Path,
    lang: &str,
    rules: Rules,
    translations: &BTreeMap<String, String>,
    origin: Origin,
) -> Result<Merged> {
    check_lang(lang)?;
    let mut left: BTreeSet<&str> = translations.keys().map(String::as_str).collect();
    let mut written: Vec<&str> = Vec::new();
    let mut bad = Vec::new();
    let mut warned = Vec::new();
    let mut files = Vec::new();
    for path in locale_files(root)? {
        let (text, eol) = read_lines(&path)?;
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let entries = parse(&text.lines().collect::<Vec<_>>())?;
        // Back to front, so earlier line numbers stay valid while lines are inserted.
        let mut changed = false;
        for entry in entries.iter().rev() {
            let Some((key, new)) = translations.get_key_value(&entry.key) else {
                continue;
            };
            left.remove(key.as_str());
            let en = entry.text("en").unwrap_or_default();
            let wrong = problems(key, rules, en, new);
            if !wrong.is_empty() {
                let wrong = wrong.join("; ");
                bad.push(format!("{key}: {wrong}\n  en: {en}\n  {lang}: {new}"));
                continue;
            }
            for warning in warnings(en, new) {
                warned.push(format!("{key}: {warning}\n  en: {en}\n  {lang}: {new}"));
            }
            let line = format!("  {lang}: {}", encode(new));
            // Replace this language's line when it is there, else add after the last one.
            let existing = entry.langs.iter().position(|(l, _)| l == lang);
            if let Some(at) = existing.and_then(|n| entry.at.get(n)) {
                lines[*at] = line;
            } else {
                lines.insert(entry.end, line);
            }
            written.push(key.as_str());
            changed = true;
        }
        if changed {
            files.push((path, lines, eol));
        }
    }
    ensure!(
        bad.is_empty(),
        "{} texts fail the checks; nothing was written:\n{}",
        bad.len(),
        bad.join("\n")
    );
    ensure!(
        left.is_empty(),
        "keys not found in any locale file: {}",
        left.into_iter().collect::<Vec<_>>().join(", ")
    );
    for (path, lines, eol) in files {
        let mut out = lines.join(&eol);
        out.push_str(&eol);
        std::fs::write(&path, out).with_context(|| path.display().to_string())?;
    }
    record_sources(root, lang, written.iter().copied(), origin)?;
    warned.reverse();
    Ok(Merged {
        written: written.len(),
        warnings: warned,
    })
}

/// Reads `key TAB text` lines. Blank lines and `#` comments are skipped; extra columns after the
/// text are ignored, so a file from `missing` can be filled in place.
fn read_translations(text: &str) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split('\t');
        let (Some(key), Some(value)) = (cols.next(), cols.next()) else {
            bail!("line {}: expected `key<TAB>text`", i + 1);
        };
        ensure!(
            map.insert(key.to_owned(), unflat(value)).is_none(),
            "line {}: {key} appears twice",
            i + 1
        );
    }
    Ok(map)
}

/// `cargo xtask i18n ...`
pub(crate) fn run(root: &Path, args: &[String]) -> Result<()> {
    const USAGE: &str = "usage: cargo xtask i18n status | report | check | missing <lang> [--out <file>] [--with <lang>] | merge <lang> <file> | add <code> ... (see tools/xtask/src/i18n.rs)";
    match args.first().map(String::as_str) {
        Some("status") => status(root),
        Some("report") => {
            print!("{}", report(root)?);
            Ok(())
        }
        Some("check") => {
            let found = check_all(root)?;
            for problem in &found {
                println!("{problem}");
            }
            // What this can't see: whether a menu row's letter is in its words, and whether two
            // rows of a menu share one. That is the menus' table, in the app.
            println!(
                "also run the app's tests of the access keys: cargo nextest run -p arke-app \
                 access_tests"
            );
            ensure!(found.is_empty(), "{} problems", found.len());
            Ok(())
        }
        Some("add") => {
            print!("{}", add::run(root, &args[1..])?);
            Ok(())
        }
        Some("missing") => {
            let lang = args.get(1).ok_or_else(|| anyhow!(USAGE))?;
            let mut out = None;
            let mut context = None;
            let mut rest = args[2..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or_else(|| anyhow!(USAGE))?;
                match flag.as_str() {
                    "--out" => out = Some(value),
                    "--with" => context = Some(value.as_str()),
                    _ => bail!(USAGE),
                }
            }
            let text = missing(root, lang, context)?;
            match out {
                Some(file) => {
                    std::fs::write(file, &text).with_context(|| file.clone())?;
                    println!("{} keys to translate -> {file}", text.lines().count() - 1);
                }
                None => print!("{text}"),
            }
            Ok(())
        }
        Some("merge") => {
            let (Some(lang), Some(file)) = (args.get(1), args.get(2)) else {
                bail!(USAGE);
            };
            let text = std::fs::read_to_string(file).with_context(|| file.clone())?;
            let translations = read_translations(&text)?;
            let merged = merge_with(root, lang, listed(lang)?, &translations, Origin::Translator)?;
            println!("{} {lang} lines written", merged.written);
            for warning in &merged.warnings {
                println!("worth a look, {warning}");
            }
            print!("{}", report_for(root, lang)?);
            Ok(())
        }
        _ => bail!(USAGE),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a failing test should stop right there")]
mod tests {
    use super::*;

    const FILE: &str = "_version: 2

# a comment
a.one:
  en: One
  zh-TW: 一

# another
a.two:
  en: \"Hi %{name}\\n\"
  zh-TW: '你好 %{name}'
  zh-CN: 你好 %{name}
";

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("arke-xtask-i18n-{name}"));
        let dir = root.join("crates/x/locales");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.yml"), FILE).unwrap();
        root
    }

    #[test]
    fn reads_plain_and_quoted_scalars() {
        assert_eq!(decode("plain: x").unwrap(), "plain: x");
        assert_eq!(decode(r#""a\"b\\c\n""#).unwrap(), "a\"b\\c\n");
        assert_eq!(decode("'it''s'").unwrap(), "it's");
        assert!(decode("\"open").is_err());
    }

    #[test]
    fn writes_scalars_that_read_back_the_same() {
        for text in [
            "Open",
            "Nein",
            "No",
            "10",
            "a: b",
            "%{n} files",
            "C:\\x",
            "say \"hi\"",
            "a\nb",
            "ok #1",
            "Dossier :",
            "0x1F",
            "1_000",
            "0o17",
            "1e3",
            "10:30",
            "2026-11-12",
            ".inf",
            ".NaN",
            "+1",
            "True",
            "Off",
            "NULL",
            "~",
            "Y",
        ] {
            assert_eq!(decode(&encode(text)).unwrap(), text, "{text}");
        }
        assert_eq!(encode("Open"), "Open");
        assert_eq!(encode("No"), "\"No\"");
        for text in [
            "0x1F", "1_000", "0o17", ".inf", "true", "yes", "off", "null", "~",
        ] {
            assert!(encode(text).starts_with('"'), "{text} is quoted");
        }
        assert_eq!(encode("3 files"), "3 files");
        assert_eq!(encode("%{n} files"), "\"%{n} files\"");
    }

    #[test]
    fn finds_placeholders() {
        let found = placeholders("%{a} of %{b}, %USERPROFILE%, %{a}");
        assert_eq!(found, BTreeSet::from(["%{a}", "%{b}"]));
    }

    #[test]
    fn lists_missing_keys_and_merges_them_in_place() {
        let root = temp_root("merge");
        let flat_file = missing(&root, "ja", Some("zh-TW")).unwrap();
        assert!(flat_file.contains("a.one\tOne\t一\n"));
        assert!(flat_file.contains("a.two\tHi %{name}⏎\t你好 %{name}\n"));
        let translations = read_translations("a.one\t一つ\na.two\t%{name} さん⏎\n").unwrap();
        assert_eq!(merge(&root, "ja", &translations).unwrap(), 2);
        let after = std::fs::read_to_string(root.join("crates/x/locales/x.yml")).unwrap();
        assert!(after.contains("  zh-TW: 一\n  ja: 一つ\n\n# another"));
        assert!(after.contains("  zh-CN: 你好 %{name}\n  ja: \"%{name} さん\\n\"\n"));
        assert_eq!(missing(&root, "ja", None).unwrap().lines().count(), 1);
        // A second merge replaces the line instead of adding another.
        let again = read_translations("a.one\t壱\n").unwrap();
        merge(&root, "ja", &again).unwrap();
        let after = std::fs::read_to_string(root.join("crates/x/locales/x.yml")).unwrap();
        assert!(after.contains("  ja: 壱\n") && !after.contains("一つ"));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A comment between a key's language lines doesn't make a replacement hit the wrong line.
    #[test]
    fn replaces_the_right_line_when_a_comment_sits_between_languages() {
        let root = std::env::temp_dir().join("arke-xtask-i18n-gap");
        let dir = root.join("crates/x/locales");
        std::fs::create_dir_all(&dir).unwrap();
        let file = "_version: 2
a.one:
  en: One
  # note
  zh-TW: 一

  ja: 古い
  zh-CN: 一
";
        std::fs::write(dir.join("x.yml"), file).unwrap();
        let translations = read_translations(
            "a.one	新しい
",
        )
        .unwrap();
        merge(&root, "ja", &translations).unwrap();
        let after = std::fs::read_to_string(dir.join("x.yml")).unwrap();
        assert_eq!(
            after,
            "_version: 2
a.one:
  en: One
  # note
  zh-TW: 一

  ja: 新しい
  zh-CN: 一
"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_changed_placeholders_and_unknown_keys() {
        let root = temp_root("refuse");
        let bad = read_translations("a.two\tHallo\n").unwrap();
        assert!(merge(&root, "de", &bad).is_err());
        let unknown = read_translations("nope\tx\n").unwrap();
        assert!(merge(&root, "de", &unknown).is_err());
        assert!(missing(&root, "en", None).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// One text that fails the checks keeps the whole file from being merged, and the error says
    /// what is wrong with each.
    #[test]
    fn writes_nothing_when_one_text_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("crates/x/locales/x.yml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, FILE).unwrap();
        let all = read_translations("a.one\t\na.two\tHallo\n").unwrap();
        let err = merge(dir.path(), "de", &all).unwrap_err().to_string();
        assert!(err.contains("a.one: is empty"), "{err}");
        assert!(err.contains("a.two: lacks %{name}"), "{err}");
        assert!(err.contains("has 0 line breaks"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), FILE);
        let good = read_translations("a.one\tEins\na.two\tHallo %{name}⏎\n").unwrap();
        assert_eq!(merge(dir.path(), "de", &good).unwrap(), 2);
    }

    /// A text taken from another project's translations is counted as that until a translator
    /// writes it again.
    #[test]
    fn counts_the_texts_by_who_wrote_them() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("crates/x/locales/x.yml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, FILE).unwrap();
        let rules = listed("zh-CN").unwrap();
        let theirs = read_translations("a.one\t一つ\n").unwrap();
        let merged = merge_with(dir.path(), "ja", rules, &theirs, Origin::Files).unwrap();
        assert_eq!(merged.written, 1);
        let count_of = |lang: &str| {
            let entries = all_entries(dir.path()).unwrap();
            count(&entries, &read_sources(dir.path()).unwrap(), lang)
        };
        let want = Count {
            from_files: 1,
            translated: 0,
            missing: 1,
        };
        assert_eq!(count_of("ja"), want);
        let sources = std::fs::read_to_string(dir.path().join(SOURCES)).unwrap();
        assert_eq!(sources, "ja\ta.one\n");
        // zh-TW has both; nothing of it is from Files.
        let tw = Count {
            from_files: 0,
            translated: 2,
            missing: 0,
        };
        assert_eq!(count_of("zh-TW"), tw);
        let written = read_translations("a.one\t壱\n").unwrap();
        merge(dir.path(), "ja", &written).unwrap();
        let now = Count {
            from_files: 0,
            translated: 1,
            missing: 1,
        };
        assert_eq!(count_of("ja"), now);
        let table = format_counts(&[("ja".to_owned(), now)]);
        let row: Vec<&str> = table.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(row, ["ja", "0", "1", "1"]);
    }

    /// What `merge` refuses is also found in a file written some other way.
    #[test]
    fn check_finds_what_merge_would_refuse_and_what_is_listed_but_missing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("crates/x/locales/x.yml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let yml = "_version: 2
a.one:
  en: One
  ja: \"\"
  xx: Eins
a.two:
  en: \"Hi %{name}\"
  ja: Hallo
";
        std::fs::write(&file, yml).unwrap();
        let found = check_texts(dir.path()).unwrap().join("\n");
        assert!(found.contains("ja a.one: is empty"), "{found}");
        assert!(found.contains("ja a.two: lacks %{name}"), "{found}");
        assert!(found.contains("a.one: has a text in xx"), "{found}");
        // A language of the list that has no text at all.
        let none = "zh-CN is in crates/lang/src/lib.rs, but has no text yet";
        assert!(found.contains(none), "{found}");
    }

    /// The real files: every text of every language passes the checks, every language of the
    /// list has texts, and the places that list the languages agree with the list. A language
    /// added with a text the checks refuse, or without a line in one of those places, fails here
    /// with its name.
    #[test]
    fn every_language_passes_the_checks() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap();
        let found = check_all(root).unwrap();
        assert!(
            found.is_empty(),
            "{} problems:\n{}",
            found.len(),
            found.join("\n")
        );
        // The report has a row for every language of the list but English, under its header.
        let table = report(root).unwrap();
        assert_eq!(table.lines().count(), arke_lang::LANGS.len());
    }

    /// The changelogs have their own three languages: a UI language doesn't need release notes
    /// in it. Each of them is a language of the list.
    #[test]
    fn the_changelogs_languages_are_languages_of_the_list() {
        assert_eq!(arke_notes::LANGS, ["en", "zh-CN"]);
        for code in arke_notes::LANGS {
            assert!(arke_lang::find(code).is_some(), "{code}");
        }
    }
}
