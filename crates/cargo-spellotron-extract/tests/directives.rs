//! Ignore directives, which are read from raw source so that they work in every language.

use cargo_spellotron_extract::Suppressions;

/// The byte offset of `needle` in `source`.
fn at(source: &str, needle: &str) -> usize {
    source.find(needle).expect("the needle is in the source")
}

#[test]
fn a_source_with_no_directive_suppresses_nothing() {
    let suppressions = Suppressions::scan("// an ordinary comment\n");

    assert!(suppressions.is_empty());
    assert!(!suppressions.suppresses(3, "ordinary"));
}

#[test]
fn a_marker_that_prefixes_a_longer_token_is_not_a_directive() {
    let source = "// teh typo spellotron:ignoreable\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.is_empty());
    assert!(!suppressions.suppresses(at(source, "teh"), "teh"));
}

#[test]
fn a_bare_directive_covers_its_own_line() {
    let source = "// teh typo spellotron:ignore\n// teh typo\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "teh"), "teh"));
    assert!(!suppressions.suppresses(at(source, "teh typo\n"), "teh"));
}

#[test]
fn a_directive_does_not_reach_the_line_before_it() {
    let source = "// teh typo\n// spellotron:ignore\n";
    let suppressions = Suppressions::scan(source);

    assert!(!suppressions.suppresses(at(source, "teh"), "teh"));
}

#[test]
fn a_next_line_directive_covers_the_following_line_and_not_its_own() {
    let source = "// spellotron:ignore-next-line\n// teh typo\n// teh typo again\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "teh"), "teh"));
    assert!(!suppressions.suppresses(at(source, "teh typo again"), "teh"));
}

#[test]
fn a_next_line_directive_on_the_last_line_covers_nothing_and_does_not_panic() {
    let suppressions = Suppressions::scan("// spellotron:ignore-next-line");

    assert!(!suppressions.suppresses(999, "teh"));
}

#[test]
fn a_region_covers_the_lines_between_its_ends() {
    let source = "// teh one\n// spellotron:ignore-start\n// teh two\n// spellotron:ignore-end\n// teh three\n";
    let suppressions = Suppressions::scan(source);

    assert!(!suppressions.suppresses(at(source, "teh one"), "teh"));
    assert!(suppressions.suppresses(at(source, "teh two"), "teh"));
    assert!(!suppressions.suppresses(at(source, "teh three"), "teh"));
}

#[test]
fn an_unclosed_region_runs_to_the_end_of_the_file() {
    // The other reading — an unclosed region covers nothing — makes a missing `-end` silently
    // do the opposite of what was asked.
    let source = "// spellotron:ignore-start\n// teh one\n// teh two\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "teh one"), "teh"));
    assert!(suppressions.suppresses(at(source, "teh two"), "teh"));
}

#[test]
fn an_end_with_no_start_is_ignored_rather_than_covering_the_file() {
    let source = "// spellotron:ignore-end\n// teh typo\n";
    let suppressions = Suppressions::scan(source);

    assert!(!suppressions.suppresses(at(source, "teh typo"), "teh"));
}

#[test]
fn a_file_directive_covers_everything_including_what_came_before_it() {
    let source = "// teh one\n// spellotron:ignore-file\n// teh two\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "teh one"), "teh"));
    assert!(suppressions.suppresses(at(source, "teh two"), "teh"));
}

#[test]
fn a_directive_naming_words_leaves_the_others_alone() {
    let source = "// The Xyzzy protocol handles teh handshake. spellotron:ignore Xyzzy\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "Xyzzy"), "Xyzzy"));
    assert!(!suppressions.suppresses(at(source, "teh"), "teh"));
}

#[test]
fn a_directive_names_words_on_its_own_line_too() {
    // The words are written in the directive itself, so a directive that did not cover its own
    // line would report the very word it was written to excuse.
    let source = "// spellotron:ignore-next-line Xyzzy\n// Xyzzy\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "Xyzzy\n"), "Xyzzy"));
    assert!(suppressions.suppresses(source.rfind("Xyzzy").unwrap_or_default(), "Xyzzy"));
}

#[test]
fn a_trailing_comment_terminator_is_not_one_of_the_words() {
    let source = "/* teh Xyzzy spellotron:ignore Xyzzy */\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "Xyzzy"), "Xyzzy"));
    assert!(!suppressions.suppresses(at(source, "teh"), "teh"));
}

#[test]
fn a_terminator_made_only_of_word_characters_is_not_one_of_the_words() {
    // `-` is legitimate inside a word, so `-->` survives trimming and has to be rejected for
    // having no letter in it. Otherwise an HTML directive names `--` and covers nothing.
    let source = "<!-- the teh typo spellotron:ignore -->\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "teh"), "teh"));
}

#[test]
fn the_directive_text_itself_is_never_checked() {
    // The marker contains words, and a directive that named one would otherwise report its own
    // marker as a misspelling.
    let source = "// spellotron:ignore Xyzzy\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "spellotron"), "spellotron"));
}

#[test]
fn words_may_be_separated_by_commas() {
    // The offsets have to be to the left of the marker: everything to its right belongs to the
    // directive and is unconditionally suppressed.
    let source = "// Xyzzy Plugh Frotz spellotron:ignore Xyzzy, Plugh\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "Xyzzy"), "Xyzzy"));
    assert!(suppressions.suppresses(at(source, "Plugh"), "Plugh"));
    assert!(!suppressions.suppresses(at(source, "Frotz"), "Frotz"));
}

#[test]
fn a_longer_scope_wins_over_one_that_is_its_prefix() {
    // `-next-line` must be tried before `-line`, or every next-line directive silently becomes
    // a this-line directive whose words are `line`.
    let source = "// spellotron:ignore-next-line\n// teh typo\n";

    assert!(Suppressions::scan(source).suppresses(at(source, "teh"), "teh"));
}

#[test]
fn a_line_naming_both_ends_of_a_region_opens_nothing() {
    // Documentation of the directives writes `-start` and `-end` in one sentence. Reading only
    // the first marker on a line would open a region there that swallowed the rest of the file
    // — which is exactly what this crate's own documentation did.
    let source = "// spellotron:ignore-start and spellotron:ignore-end together\n// teh typo\n";
    let suppressions = Suppressions::scan(source);

    assert!(!suppressions.suppresses(at(source, "teh"), "teh"));
}

#[test]
fn a_second_marker_is_not_read_as_a_word_of_the_first() {
    let source = "// Xyzzy spellotron:ignore Xyzzy spellotron:ignore-end\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "Xyzzy"), "Xyzzy"));
    assert!(!suppressions.suppresses(at(source, "Xyzzy"), "Plugh"));
}

#[test]
fn a_directive_written_in_any_language_is_found() {
    // The scan is over raw text, so a language whose comment marker the tables have never seen
    // still gets directives. That is the property that makes this worth doing.
    for source in [
        "# spellotron:ignore\n",
        "-- spellotron:ignore\n",
        "<!-- spellotron:ignore -->\n",
        "% spellotron:ignore\n",
        "REM spellotron:ignore\n",
    ] {
        assert!(!Suppressions::scan(source).is_empty(), "{source:?}");
    }
}

#[test]
fn a_word_named_in_lowercase_covers_it_in_any_casing() {
    let source = "// Xyzzy and XYZZY and xyzzy  spellotron:ignore xyzzy\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "Xyzzy"), "Xyzzy"));
    assert!(suppressions.suppresses(at(source, "XYZZY"), "XYZZY"));
    assert!(suppressions.suppresses(at(source, "xyzzy"), "xyzzy"));
}

#[test]
fn a_word_named_in_lowercase_uses_unicode_default_case_folding() {
    let source = "// STRASSE  spellotron:ignore straße\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "STRASSE"), "STRASSE"));
}

#[test]
fn directive_folding_handles_unicode_expansions_and_equivalent_sigmas() {
    for (written, named) in [("FFI", "ﬃ"), ("Σ", "ς")] {
        let source = format!("// {written}  spellotron:ignore {named}\n");
        let suppressions = Suppressions::scan(&source);

        assert!(suppressions.suppresses(at(&source, written), written));
    }
}

#[test]
fn a_word_named_with_a_capital_is_covered_exactly() {
    let source = "// macos and MacOS  spellotron:ignore-next-line MacOS\n// macos and MacOS\n";
    let suppressions = Suppressions::scan(source);
    let second = source.rfind("macos").expect("the second line names it");

    assert!(suppressions.suppresses(second, "MacOS"));
    assert!(!suppressions.suppresses(second, "macos"));
}

#[test]
fn a_named_word_does_not_cover_a_different_one() {
    let source = "// teh Xyzzy  spellotron:ignore-next-line xyzzy\n// teh Xyzzy\n";
    let suppressions = Suppressions::scan(source);

    assert!(!suppressions.suppresses(source.rfind("teh").expect("the second line has it"), "teh"));
}

#[test]
fn a_region_naming_words_leaves_the_others_alone_throughout() {
    let source = "// spellotron:ignore-start Xyzzy\n// teh Xyzzy\n// spellotron:ignore-end\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "Xyzzy\n// teh"), "Xyzzy"));
    assert!(!suppressions.suppresses(at(source, "teh"), "teh"));
}

#[test]
fn a_file_directive_naming_words_leaves_the_others_alone() {
    let source = "// teh Xyzzy\n// spellotron:ignore-file Xyzzy\n";
    let suppressions = Suppressions::scan(source);

    assert!(suppressions.suppresses(at(source, "Xyzzy"), "Xyzzy"));
    assert!(!suppressions.suppresses(at(source, "teh"), "teh"));
}
