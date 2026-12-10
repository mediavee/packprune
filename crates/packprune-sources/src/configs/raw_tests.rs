//! The text scan names at least every usage the parsed file names, quietly, within bounded time and memory.

use std::collections::HashSet;
use std::fs;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use packprune_graph::{Usage, UsageKind};
use packprune_pack::{ResourceId, RunCx};

use crate::tests::format;

type Key = (UsageKind, String, Option<ResourceId>);

/// What a usage roots. A placeholder's report names text that is no id, which roots no loadable file.
fn keys(usages: &[Usage]) -> HashSet<Key> {
    usages
        .iter()
        .filter(|u| u.reason.as_deref() != Some("unresolvable: placeholder"))
        .map(|u| (u.kind, u.id.0.to_string(), u.atlas))
        .collect()
}

fn assert_superset(what: &str, parsed: &[Usage], text: &[Usage], cx: &RunCx) {
    let kept = keys(text);
    let lost: Vec<_> = keys(parsed)
        .into_iter()
        .filter(|k| !kept.contains(k))
        .collect();
    assert!(
        lost.is_empty(),
        "{what}: lost {lost:?}\nkept:\n{}",
        format(text, cx)
    );
    assert!(
        text.iter().all(|u| u.quiet),
        "{what}: a text usage is not quiet"
    );
}

#[test]
fn the_text_scan_keeps_every_usage_of_the_config_fixtures() {
    let fixtures =
        Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/sources/configs");
    let mut cases = 0;
    for case in fs::read_dir(&fixtures).unwrap() {
        let input = Utf8PathBuf::from_path_buf(case.unwrap().path())
            .unwrap()
            .join("input");
        if !input.is_dir() {
            continue;
        }
        let cx = RunCx::default();
        let parsed = super::open(&input, &cx).unwrap().collect().unwrap();
        let text = super::text_usages(&input, &cx).unwrap();
        assert_superset(input.as_str(), &parsed, &text, &cx);
        cases += 1;
    }
    assert!(cases >= 8, "{cases} fixtures");
}

/// Writes `valid` as `name`, then breaks it: the text scan of the broken file keeps what the valid one names, and
/// says once that it read the file as text.
fn assert_text_scan_keeps(name: &str, valid: &str) {
    let temp = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(temp.path()).unwrap();
    let file = root.join(name);
    let cx = RunCx::default();
    fs::write(&file, valid).unwrap();
    let (parsed, notes) = crate::notes(super::open(&file, &cx).unwrap().collect().unwrap());
    assert!(notes.is_empty(), "{name} must parse: {notes:?}");
    assert!(!parsed.is_empty(), "{name} names nothing");
    let breaker = match file.extension() {
        Some("json") => "{}\n",
        Some("properties") => "\nbad=\\u12XX\n",
        _ => "\nbroken: [unclosed\n",
    };
    fs::write(&file, format!("{valid}{breaker}")).unwrap();
    let (text, notes) = crate::notes(super::open(&file, &cx).unwrap().collect().unwrap());
    assert_eq!(notes.len(), 1, "{name}: {notes:?}");
    assert!(
        notes[0].starts_with(&format!("{name}: not a readable config (")),
        "{}",
        notes[0]
    );
    assert_superset(name, &parsed, &text, &cx);
}

#[test]
fn a_broken_file_keeps_what_its_parsed_keys_name() {
    assert_text_scan_keeps(
        "data.json",
        "{\"font\": \"fx:hud\", \"menu\": {\"item_model\": \"nexo:sword\"}}\n",
    );
    assert_text_scan_keeps(
        "menu.yml",
        "icon:\n  item_model: mynamespace:item/sword\n  title: '<font:fx:hud>Shop'\nsound: \"fx:click\"\n",
    );
    assert_text_scan_keeps(
        "menu.properties",
        "sound=fx:click\nmenu.item_model=nexo:sword\n",
    );
}

/// `java.util.Properties.store()` escapes every `:` of a value.
#[test]
fn properties_escaped_colons() {
    assert_text_scan_keeps(
        "menu.properties",
        "font=fx\\:hud\nmenu.item_model=nexo\\:sword\na\\:b=fx\\:pair\n",
    );
}

#[test]
fn properties_line_continuations() {
    assert_text_scan_keeps(
        "menu.properties",
        "long.sound=viki:\\\n   continued\nfont=fx\\\r\n\t:joined\n",
    );
}

#[test]
fn properties_colon_separator_and_default_namespace() {
    assert_text_scan_keeps(
        "menu.properties",
        "font:custom_hud\nmenu.item_model:item/sword\n",
    );
}

#[test]
fn properties_unquoted_json_component() {
    assert_text_scan_keeps(
        "menu.properties",
        "msg={\"sprite\":\"fx:ui/heart\",\"atlas\":\"minecraft:gui\"}\nother=[{\"text\":\"a\",\"font\":\"fx:f\"}]\n",
    );
}

/// A `"` or `'` that opens no string on its line hides nothing after it.
#[test]
fn unbalanced_quotes() {
    assert_text_scan_keeps(
        "menu.yml",
        "inline: {name: 5\" sword, font: fx:hud}\nlines: {title: \"line 1\n  line 2\", font: fx:second}\nera: {when: x '90s, font: fx:third}\nquoted: {title: 'a\n  b', font: fx:fourth}\n",
    );
}

#[test]
fn string_escapes() {
    assert_text_scan_keeps(
        "menu.yml",
        "font: \"fx:hud\\n\"\nmsg: \"{\\n  \\\"sprite\\\": \\\"fx:heart\\\"\\n}\"\nother: {font: \"fx\\u003aunicode\"}\ntab: {font: \"\\tfx:tabbed\"}\nx: {font: \"fx\\x3ahex\"}\n",
    );
    assert_text_scan_keeps(
        "data.json",
        "{\"font\": \"fx\\u003ajson\", \"msg\": \"{\\\"sprite\\\":\\\"fx:j\\\",\\\"atlas\\\":\\\"minecraft:gui\\\"}\"}\n",
    );
}

#[test]
fn multi_line_json_components_in_block_scalars() {
    assert_text_scan_keeps(
        "menu.yml",
        "msg: |\n  {\n    \"text\": \"\",\n    \"color\": \"gold\",\n    \"bold\": true,\n    \"sprite\": \"fx:block_sprite\",\n    \"italic\": false,\n    \"atlas\": \"minecraft:gui\"\n  }\nfolded: >\n  [{\"sprite\":\n  \"fx:folded\"}]\n",
    );
}

#[test]
fn minimessage_sprites() {
    assert_text_scan_keeps(
        "menu.yml",
        "a: '<sprite:\"minecraft:gui\":item/x> <SPRITE:fx:y> <sprite:minecraft:items:z>'\nb: '<font:fx:f>x</font> <font:\"fx:g\">'\n",
    );
}

/// A file past the YAML size limit, minified or one entry a line, with every word repeated: it is read once, each
/// usage once.
#[test]
fn a_large_broken_file_is_scanned_in_bounded_time_and_usages() {
    let temp = tempfile::tempdir().unwrap();
    let file = Utf8Path::from_path(temp.path()).unwrap().join("data.json");
    let entry = "{\"name\":\"player\",\"balance\":12,\"font\":\"fx:hud\",\"sprite\":\"fx:ui/heart\",\"atlas\":\"minecraft:gui\"},";
    for separator in ["", "\n"] {
        let mut text = String::from("[");
        while text.len() <= 3_300_000 {
            text.push_str(entry);
            text.push_str(separator);
        }
        fs::write(&file, &text).unwrap();
        let cx = RunCx::default();
        let started = Instant::now();
        let (usages, notes) = crate::notes(super::open(&file, &cx).unwrap().collect().unwrap());
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(30),
            "{separator:?}: {elapsed:?}"
        );
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(usages.len() < 200, "{separator:?}: {} usages", usages.len());
    }
}

#[test]
fn a_line_of_angle_brackets_is_scanned_in_linear_time() {
    let temp = tempfile::tempdir().unwrap();
    let file = Utf8Path::from_path(temp.path()).unwrap().join("lines.yml");
    fs::write(
        &file,
        format!("msg: \"{}<font:fx:end>\n: [", "<".repeat(50_000)),
    )
    .unwrap();
    let cx = RunCx::default();
    let started = Instant::now();
    let (usages, notes) = crate::notes(super::open(&file, &cx).unwrap().collect().unwrap());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(usages.len() < 50, "{} usages", usages.len());
    assert!(
        usages
            .iter()
            .any(|u| u.kind == UsageKind::Font && &*u.id.0 == "fx:end")
    );
}

/// A broken file with at most `MAX_VALUES` distinct words is read as text; one more refuses it, as before text
/// scans.
#[test]
fn a_broken_file_past_the_word_limit_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let file = Utf8Path::from_path(temp.path()).unwrap().join("data.yml");
    let cx = RunCx::default();
    for (words, readable) in [
        (super::raw::MAX_VALUES, true),
        (super::raw::MAX_VALUES + 1, false),
    ] {
        let text: Vec<String> = (0..words).map(|i| format!("w{i}")).collect();
        fs::write(&file, format!("[ {}", text.join(" "))).unwrap();
        let collected = super::open(&file, &cx).unwrap().collect();
        if readable {
            let (_, notes) = crate::notes(collected.unwrap());
            assert_eq!(notes.len(), 1, "{words}: {notes:?}");
        } else {
            let Err(crate::SourceError::Refused(at, why)) = collected else {
                panic!("{words} words read");
            };
            assert_eq!(at, file.as_str());
            assert!(
                why.starts_with("not a readable config: not valid YAML"),
                "{why}"
            );
            assert!(
                why.ends_with(&format!(
                    "more than {words_limit} distinct words to read it as text",
                    words_limit = super::raw::MAX_VALUES
                )),
                "{why}"
            );
        }
    }
}

/// Only a note's exact shape is taken out: a usage a source read keeps its location.
#[test]
fn notes_take_out_only_notes() {
    let note = crate::note("a note".into());
    let mut read = note.clone();
    read.location = "keep.yml:3".into();
    let (usages, notes) = crate::notes(vec![note, read]);
    assert_eq!(notes, ["a note"]);
    assert_eq!(usages.len(), 1);
}
